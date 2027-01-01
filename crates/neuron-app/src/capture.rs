// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Press-to-bind capture glue — the GUI side of the project's strongest UX rule: the user PRESSES
//! the control they want; we NEVER hardcode a button. (Memory: "DONT HARD CODE IT TO FUCKING
//! THUMB 2".)
//!
//! `neuron::capture` is the headless primitive (baseline-then-detect-newly-pressed VK, ESC cancels,
//! friendly `vk_name`). It is a blocking poll loop, so this module runs it on a worker thread and
//! posts the captured result back to the UI thread via `invoke_from_event_loop`.
//!
//! Threading: `invoke_from_event_loop`'s closure must be `Send`, but the per-bind handler closures
//! (defined in `glue.rs`) capture `&AppWindow` and are NOT `Send`. So the worker posts only the
//! plain result (a VK / a `CapturedControl`) across the boundary, and the handler — stashed in a
//! UI-thread-local — runs on the UI thread where `!Send` is fine. A shared `AtomicBool` lets the UI
//! cancel an in-flight capture.
//!
//! Capture only READS input state (`GetAsyncKeyState` / Raw-Input decode) — it never synthesizes
//! input, so it is NOT gated by the input-arm gate and is always safe (even with the live loop off).

use crate::ui::{AppWindow, State};
use slint::ComponentHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The handler run on the UI thread when a HID control capture completes (None = cancelled).
type CtlHandler = Box<dyn Fn(&AppWindow, Option<CapturedControl>)>;
/// The handler for a chord-aware capture: `(app, vk, held-modifier-names, friendly-name)`.
type ChordHandler = Box<dyn Fn(&AppWindow, i32, &[&str], &str)>;
/// The handler for a finished key-sequence recording (`None` = nothing recorded).
type SeqHandler = Box<dyn Fn(&AppWindow, Option<String>)>;

thread_local! {
    /// The currently-active capture's cancel flag (a new capture supersedes the prior one).
    static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
    /// Capture GENERATION token: each begin() bumps it, and a worker's posted finish_* carries the
    /// generation it was started under. A superseded worker's late completion (it only notices the
    /// stop flag on its next poll) must NOT tear down the prompt/handler of the capture that
    /// replaced it — the guard makes stale completions inert.
    static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The pending control-capture handler.
    static CTL_HANDLER: std::cell::RefCell<Option<CtlHandler>> = const { std::cell::RefCell::new(None) };
    /// The pending chord-capture handler.
    static CHORD_HANDLER: std::cell::RefCell<Option<ChordHandler>> = const { std::cell::RefCell::new(None) };
    /// The pending sequence-recorder handler.
    static SEQ_HANDLER: std::cell::RefCell<Option<SeqHandler>> = const { std::cell::RefCell::new(None) };
    /// The weak window handle the worker posts back into (UI-thread-local so it isn't sent).
    static CAP_WINDOW: std::cell::RefCell<Option<slint::Weak<AppWindow>>> = const { std::cell::RefCell::new(None) };
}

/// A captured HID control: the semantic `(page, usage, pid)` of the device control the user pressed.
#[derive(Clone, Copy, Debug)]
pub struct CapturedControl {
    pub page: u16,
    pub usage: u16,
    pub pid: Option<neuron::registry::CanonicalPid>,
}

/// Process-global "a press-to-bind capture is in flight" — read by the live key DISPATCHER (which
/// runs on its own thread) so a key pressed in order to BIND it isn't ALSO dispatched as whatever
/// it's currently bound to. Set by every `begin*`, cleared on cancel and on the (non-stale) finish.
pub static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// A capture finished with NO window to deliver it to (the `slint::Weak` no longer upgrades).
///
/// The latch still has to come down. [`CAPTURE_ACTIVE`] is read by the live DISPATCHER on its own
/// thread to suppress dispatch while a key is being bound; every `finish_*` used to bail here
/// BEFORE clearing it, so a capture that outlived its window left the flag stuck true and the
/// dispatcher swallowing every input edge — binds dead process-wide with no visible cause and no
/// way back but a restart. The handler cells are dropped too: they hold a closure over the dead
/// window and can never run.
/// Whether the pointer is currently hovering the capture overlay's Cancel button.
static CANCEL_HOVERED: AtomicBool = AtomicBool::new(false);

pub fn set_cancel_hovered(hovered: bool) {
    CANCEL_HOVERED.store(hovered, Ordering::Relaxed);
}

fn end_capture_without_window() {
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    CANCEL_HOVERED.store(false, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    crate::buttonfw::capture_ended();
    RECORDING.store(0, Ordering::Relaxed);
    // the stop flag belongs to the worker that just finished — drop it with everything else so no
    // stale cell survives into the next capture.
    CANCEL.with(|c| *c.borrow_mut() = None);
    CHORD_HANDLER.with(|h| *h.borrow_mut() = None);
    CTL_HANDLER.with(|h| *h.borrow_mut() = None);
    SEQ_HANDLER.with(|h| *h.borrow_mut() = None);
    CAP_WINDOW.with(|c| *c.borrow_mut() = None);
}

/// Cancel any in-flight press-to-bind capture (the dialog closed / a new capture started).
pub fn cancel() {
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    CANCEL_HOVERED.store(false, Ordering::Relaxed);
    RECORDING.store(0, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    crate::buttonfw::capture_ended();
    // Bump generation and drop ALL pending handlers (ctl, chord, seq) so an already-posted
    // `invoke_from_event_loop` completion from a cancelled worker can never fire on the UI thread.
    GENERATION.with(|g| g.set(g.get().wrapping_add(1)));
    CHORD_HANDLER.with(|h| *h.borrow_mut() = None);
    CTL_HANDLER.with(|h| *h.borrow_mut() = None);
    SEQ_HANDLER.with(|h| *h.borrow_mut() = None);
    CAP_WINDOW.with(|c| {
        if let Some(app) = c.borrow().as_ref().and_then(slint::Weak::upgrade) {
            let st = app.global::<State>();
            st.set_capture_active(false);
            st.set_capture_prompt("".into());
            st.set_capture_allows_left_click(false);
        }
    });
    CANCEL.with(|c| {
        if let Some(flag) = c.borrow().as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
        *c.borrow_mut() = None;
    });
}

/// Begin a CHORD-aware press-to-bind capture: the handler also receives the
/// modifier names held at the instant of the press (`["ctrl","shift"]`, press order ctrl→shift→
/// alt→win), read in the WORKER at capture time — by the time a UI-thread handler ran, the user
/// would already have let go. A pressed modifier captures as itself, never as its own chord.
pub fn begin_chord(app: &AppWindow, on_done: impl Fn(&AppWindow, i32, &[&str], &str) + 'static) {
    cancel();
    let gen = GENERATION.with(|g| {
        let v = g.get() + 1;
        g.set(v);
        v
    });
    let stop = Arc::new(AtomicBool::new(false));
    CANCEL.with(|c| *c.borrow_mut() = Some(stop.clone()));
    CHORD_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(on_done)));
    CAP_WINDOW.with(|c| *c.borrow_mut() = Some(app.as_weak()));

    let st = app.global::<State>();
    st.set_capture_active(true);
    CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
    neuron::intercept::set_paused(true);
    st.set_capture_prompt("press the key / button / chord you want — ESC to cancel".into());

    // Same "done clears the latch on every path" contract as `begin` above.
    crate::worker::spawn_notify(
        "neuron-chord-capture",
        move || {
            let vk = neuron::capture::capture_keypress_until(&stop);
            match vk {
                Some(v) => (v, held_modifiers(v), neuron::capture::vk_name(v)),
                None => (0, Vec::new(), "cancelled".to_string()),
            }
        },
        move |result| {
            let (code, mods, name) =
                result.unwrap_or_else(|| (0, Vec::new(), "cancelled".to_string()));
            let _ = slint::invoke_from_event_loop(move || finish_chord(gen, code, mods, name));
        },
    );
}

/// The modifier names held *right now*, excluding `pressed` itself (so a captured Ctrl press is
/// "ctrl", not "ctrl+ctrl"). Side-agnostic — chords serialize with the generic names.
#[cfg(windows)]
fn held_modifiers(pressed: i32) -> Vec<&'static str> {
    use neuron::capture::key_down;
    let mut mods = Vec::new();
    for (vks, name) in [
        (&[0x11, 0xA2, 0xA3][..], "ctrl"),
        (&[0x10, 0xA0, 0xA1][..], "shift"),
        (&[0x12, 0xA4, 0xA5][..], "alt"),
        (&[0x5B, 0x5C][..], "win"),
    ] {
        if vks.contains(&pressed) {
            continue;
        }
        if vks.iter().any(|&vk| key_down(vk)) {
            mods.push(name);
        }
    }
    mods
}

#[cfg(not(windows))]
fn held_modifiers(_pressed: i32) -> Vec<&'static str> {
    Vec::new()
}

fn finish_chord(gen: u64, code: i32, mods: Vec<&'static str>, name: String) {
    if GENERATION.with(std::cell::Cell::get) != gen {
        return;
    }
    let weak = CAP_WINDOW.with(|c| c.borrow().clone());
    let Some(app) = weak.and_then(|w| w.upgrade()) else {
        end_capture_without_window();
        return;
    };
    let st = app.global::<State>();
    st.set_capture_active(false);
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    st.set_capture_prompt("".into());
    let handler = CHORD_HANDLER.with(|h| h.borrow_mut().take());
    if let Some(h) = handler {
        h(&app, code, &mods, &name);
    }
}

/// Begin a HID **control** capture (knob / mute / media / mic-tap — the controls `controls::listen`
/// decodes). `on_done(app, Some/None)` runs on the UI thread. The press-to-bind path for
/// `Trigger::Input` rules (distinct from VK capture, which is for the cast/sniper buttons).
pub fn begin_control(
    app: &AppWindow,
    on_done: impl Fn(&AppWindow, Option<CapturedControl>) + 'static,
) {
    begin_control_with(app, false, on_done);
}

/// Like [`begin_control`], optionally allowing Left Click (`0x09/0x01`) on a pointer stream when
/// binding onto the HyperShift layer.
pub fn begin_control_with(
    app: &AppWindow,
    allow_pointer_left: bool,
    on_done: impl Fn(&AppWindow, Option<CapturedControl>) + 'static,
) {
    cancel();
    let gen = GENERATION.with(|g| {
        let v = g.get() + 1;
        g.set(v);
        v
    });
    let stop = Arc::new(AtomicBool::new(false));
    CANCEL.with(|c| *c.borrow_mut() = Some(stop.clone()));
    CTL_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(on_done)));
    CAP_WINDOW.with(|c| *c.borrow_mut() = Some(app.as_weak()));

    let st = app.global::<State>();
    CANCEL_HOVERED.store(false, Ordering::Relaxed);
    st.set_capture_allows_left_click(allow_pointer_left);
    st.set_capture_active(true);
    CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
    neuron::intercept::set_paused(true);
    crate::buttonfw::capture_started();
    st.set_capture_prompt(
        if allow_pointer_left {
            "click or press the control (Left Click allowed on HyperShift) — ESC to cancel"
        } else {
            "press the control: a key, a mouse or pad button, a stick direction, a knob — ESC to cancel"
        }
        .into(),
    );

    // Same "done clears the latch on every path" contract as `begin` above.
    crate::worker::spawn_notify(
        "neuron-control-capture",
        move || {
            let captured = capture_control_until(&stop, allow_pointer_left);
            captured.map(|c| (c.page, c.usage, c.pid))
        },
        move |pkt| {
            let _ = slint::invoke_from_event_loop(move || finish_ctl(gen, pkt.flatten()));
        },
    );
}

/// Run the stashed control handler on the UI thread (stale generations are inert; see `finish_vk`).
fn finish_ctl(gen: u64, pkt: Option<(u16, u16, Option<neuron::registry::CanonicalPid>)>) {
    if GENERATION.with(std::cell::Cell::get) != gen {
        return;
    }
    CANCEL_HOVERED.store(false, Ordering::Relaxed);
    let handler = CTL_HANDLER.with(|h| h.borrow_mut().take());
    if handler.is_none() && pkt.is_some() {
        return;
    }
    let weak = CAP_WINDOW.with(|c| c.borrow().clone());
    let Some(app) = weak.and_then(|w| w.upgrade()) else {
        end_capture_without_window();
        return;
    };
    let st = app.global::<State>();
    st.set_capture_allows_left_click(false);
    st.set_capture_active(false);
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    crate::buttonfw::capture_ended();
    st.set_capture_prompt("".into());
    let captured = pkt.map(|(page, usage, pid)| CapturedControl { page, usage, pid });
    if let Some(h) = handler {
        h(&app, captured);
    }
}

/// Thin UI wrapper around [`neuron::capture::ControlCaptureSelector`].
#[cfg(windows)]
struct ControlCaptureState(neuron::capture::ControlCaptureSelector);

#[cfg(windows)]
impl Default for ControlCaptureState {
    fn default() -> Self {
        Self::with_left_click(false)
    }
}

#[cfg(windows)]
impl ControlCaptureState {
    fn with_left_click(allow_pointer_left: bool) -> Self {
        Self(neuron::capture::ControlCaptureSelector::new(
            neuron::capture::CaptureOptions {
                allow_pointer_left,
                only_pid: None,
            },
            std::time::Instant::now(),
        ))
    }

    fn observe(&mut self, ev: &neuron::controls::ControlEvent) -> Option<CapturedControl> {
        self.observe_at(
            ev,
            std::time::Instant::now(),
            CANCEL_HOVERED.load(Ordering::Relaxed),
        )
    }

    fn observe_at(
        &mut self,
        ev: &neuron::controls::ControlEvent,
        now: std::time::Instant,
        suppress_pointer_left: bool,
    ) -> Option<CapturedControl> {
        self.0
            .observe(ev, now, suppress_pointer_left)
            .map(|c| CapturedControl { page: c.page, usage: c.usage, pid: c.pid })
    }

    fn settled(&self) -> Option<CapturedControl> {
        self.0
            .settled(std::time::Instant::now())
            .map(|c| CapturedControl { page: c.page, usage: c.usage, pid: c.pid })
    }
}

/// Listen for the first HID control press (or ESC/stop/timeout). Returns its semantic identity.
///
/// ROOT OWNERSHIP RULE: when the resident pump is alive, capture passively subscribes to its
/// decoded held-state seam. It does NOT create another Raw-Input window. Windows permits only one
/// target window per process and usage pair; the old transient listener stole those registrations,
/// then left the live dispatcher deaf after a rebind. A standalone listener remains only as the
/// honest fallback when no resident pump exists.
#[cfg(windows)]
fn capture_control_until(stop: &AtomicBool, allow_pointer_left: bool) -> Option<CapturedControl> {
    if neuron::controls::held_registry_live() {
        capture_control_from_resident(stop, allow_pointer_left)
    } else {
        capture_control_standalone(stop, allow_pointer_left)
    }
}

#[cfg(windows)]
fn capture_control_from_resident(stop: &AtomicBool, allow_pointer_left: bool) -> Option<CapturedControl> {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    let observer = neuron::controls::observe_controls();
    let started = Instant::now();
    let mut state = ControlCaptureState::with_left_click(allow_pointer_left);
    while started.elapsed() < Duration::from_secs(30) && !stop.load(Ordering::Relaxed) {
        if neuron::capture::key_down(neuron::capture::VK_ESCAPE) {
            return None;
        }
        match observer.recv_timeout(Duration::from_millis(5)) {
            Ok(ev) => {
                if let Some(control) = state.observe(&ev) {
                    return Some(control);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
        if let Some(control) = state.settled() {
            return Some(control);
        }
    }
    None
}

/// CLI/headless fallback for the rare case where the GUI resident pump is not alive. With no
/// resident owner there is nothing to steal, so a temporary Raw-Input listener is correct here.
#[cfg(windows)]
fn capture_control_standalone(stop: &AtomicBool, allow_pointer_left: bool) -> Option<CapturedControl> {
    use std::cell::{Cell, RefCell};

    let found: Cell<Option<CapturedControl>> = Cell::new(None);
    let state = RefCell::new(ControlCaptureState::with_left_click(allow_pointer_left));
    neuron::controls::listen_until(
        Some(30),
        stop,
        true,
        |ev| {
            if let Some(control) = state.borrow_mut().observe(ev) {
                found.set(Some(control));
                stop.store(true, Ordering::Relaxed);
            }
        },
        || {
            if let Some(control) = state.borrow().settled() {
                found.set(Some(control));
                stop.store(true, Ordering::Relaxed);
            }
            std::time::Duration::from_millis(5)
        },
    );
    found.get()
}

#[cfg(not(windows))]
fn capture_control_until(_stop: &AtomicBool, _allow_pointer_left: bool) -> Option<CapturedControl> {
    None
}

// ── the SEQUENCE RECORDER ──────────────────────────────────────────────────────────────────────
// Records your real keys with your real timing and writes the sequence GRAMMAR (`w:180 ~90 a`) —
// the macro stays readable text you can trim and retime by hand, never a black box. Keyboard only
// (the mouse keeps working the UI, and clicking STOP must not record itself). ESC or STOP ends
// the take; whatever was played stays.

/// The capture generation of the sequence recording that is running, 0 when none (drives the
/// REC/STOP toggle). Tagged so a finished older take can't clear a newer one.
static RECORDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// True while the key-sequence recorder is rolling.
pub fn recording() -> bool {
    RECORDING.load(Ordering::Relaxed) != 0
}

/// Toggle-off for an in-flight recording: the worker notices and posts the take.
pub fn stop_recording() {
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    CANCEL.with(|c| {
        if let Some(flag) = c.borrow().as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
        *c.borrow_mut() = None;
    });
}

/// Begin recording a key sequence. `on_done(app, Some(grammar))` runs on the UI thread when the
/// take ends (ESC / [`stop_recording`]); `None` if nothing was played.
pub fn begin_keyseq(app: &AppWindow, on_done: impl Fn(&AppWindow, Option<String>) + 'static) {
    cancel();
    let gen = GENERATION.with(|g| {
        let v = g.get() + 1;
        g.set(v);
        v
    });
    let stop = Arc::new(AtomicBool::new(false));
    CANCEL.with(|c| *c.borrow_mut() = Some(stop.clone()));
    SEQ_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(on_done)));
    CAP_WINDOW.with(|c| *c.borrow_mut() = Some(app.as_weak()));
    RECORDING.store(gen, Ordering::Relaxed);

    let st = app.global::<State>();
    st.set_capture_active(true);
    CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
    neuron::intercept::set_paused(true);
    st.set_capture_prompt(
        "RECORDING — play the keys with your real timing · STOP or ESC ends the take".into(),
    );

    // RECORDING (set above) must clear even if the worker never runs or panics mid-take, or the
    // REC/STOP toggle would wedge in "recording" forever.
    crate::worker::spawn_notify(
        "neuron-seq-recorder",
        move || record_keyseq_until(&stop),
        move |grammar| {
            let _ = RECORDING.compare_exchange(gen, 0, Ordering::Relaxed, Ordering::Relaxed);
            let _ = slint::invoke_from_event_loop(move || finish_seq(gen, grammar.flatten()));
        },
    );
}

fn finish_seq(gen: u64, grammar: Option<String>) {
    if GENERATION.with(std::cell::Cell::get) != gen {
        return;
    }
    let weak = CAP_WINDOW.with(|c| c.borrow().clone());
    let Some(app) = weak.and_then(|w| w.upgrade()) else {
        end_capture_without_window();
        return;
    };
    let st = app.global::<State>();
    st.set_capture_active(false);
    CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
    neuron::intercept::set_paused(false);
    st.set_capture_prompt("".into());
    let handler = SEQ_HANDLER.with(|h| h.borrow_mut().take());
    if let Some(h) = handler {
        h(&app, grammar);
    }
}

/// The recording loop: poll keyboard edges, time holds and gaps, render the grammar. Holds under
/// 150 ms read as taps and gaps under 120 ms as "as fast as you can" — the grammar stays clean for
/// normal playing and exact where your timing was deliberate (rounded to 10 ms).
#[cfg(windows)]
fn record_keyseq_until(stop: &AtomicBool) -> Option<String> {
    use neuron::capture::{is_mouse_vk, key_down, VK_ESCAPE};
    use std::time::Instant;
    const HOLD_MIN_MS: u128 = 150;
    const GAP_MIN_MS: u128 = 120;
    let t0 = Instant::now();
    let mut down_at: [Option<Instant>; 256] = [None; 256];
    let mut base = [false; 256];
    for (vk, b) in base.iter_mut().enumerate() {
        *b = key_down(vk as i32);
    }
    // (press-time, vk, hold-ms) — assembled into tokens in press order at the end.
    let mut takes: Vec<(u128, i32, u128)> = Vec::new();
    loop {
        let done = key_down(VK_ESCAPE) || stop.load(Ordering::Relaxed);
        for vk in 1..256 {
            if vk == VK_ESCAPE || is_mouse_vk(vk) {
                continue;
            }
            let now = key_down(vk);
            match (down_at[vk as usize], now) {
                (None, true) if !base[vk as usize] => down_at[vk as usize] = Some(Instant::now()),
                (Some(t), false) => {
                    takes.push((
                        t.duration_since(t0).as_millis(),
                        vk,
                        t.elapsed().as_millis(),
                    ));
                    down_at[vk as usize] = None;
                }
                _ => {}
            }
            if !now {
                base[vk as usize] = false;
            }
        }
        if done {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    // still-held keys at STOP count with their hold so far (the user is mid-gesture, keep it).
    for (vk, t) in down_at.iter().enumerate() {
        if let Some(t) = t {
            takes.push((
                t.duration_since(t0).as_millis(),
                vk as i32,
                t.elapsed().as_millis(),
            ));
        }
    }
    if takes.is_empty() {
        return None;
    }
    takes.sort_by_key(|(at, _, _)| *at);
    // CHORD FOLD: a held modifier whose span covers another key's press is part of THAT key
    // ("ctrl+s"), not a step of its own — sequential playback of "ctrl:300 s" would never chord.
    // A modifier pressed and released alone stays an honest key step.
    fn mod_name(vk: i32) -> Option<&'static str> {
        match vk {
            0x11 | 0xA2 | 0xA3 => Some("ctrl"),
            0x10 | 0xA0 | 0xA1 => Some("shift"),
            0x12 | 0xA4 | 0xA5 => Some("alt"),
            0x5B | 0x5C => Some("win"),
            _ => None,
        }
    }
    let mut folded: Vec<bool> = vec![false; takes.len()];
    let mut names: Vec<String> = takes
        .iter()
        .map(|(_, vk, _)| neuron::action::key_param_for_vk(*vk as u16))
        .collect();
    for i in 0..takes.len() {
        let (at, vk, hold) = takes[i];
        let Some(m) = mod_name(vk) else { continue };
        let mut wrapped = false;
        for j in 0..takes.len() {
            if i != j && mod_name(takes[j].1).is_none() && (at..=at + hold).contains(&takes[j].0) {
                names[j] = format!("{m}+{}", names[j]);
                wrapped = true;
            }
        }
        folded[i] = wrapped;
    }
    let mut out: Vec<String> = Vec::new();
    let mut prev_end: Option<u128> = None;
    for (i, (at, _, hold)) in takes.iter().enumerate() {
        if folded[i] {
            continue;
        }
        if let Some(end) = prev_end {
            let gap = at.saturating_sub(end);
            if gap >= GAP_MIN_MS {
                out.push(format!("~{}", (gap / 10) * 10));
            }
        }
        out.push(if *hold >= HOLD_MIN_MS {
            format!("{}:{}", names[i], (hold / 10) * 10)
        } else {
            names[i].clone()
        });
        prev_end = Some(at + hold);
    }
    if out.is_empty() {
        return None;
    }
    Some(out.join(" "))
}

#[cfg(not(windows))]
fn record_keyseq_until(_stop: &AtomicBool) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests manipulate the same process-global capture and intercept latches.
    // Run their critical sections serially so one test cannot clear another's gate.
    static CAPTURE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(windows)]
    #[test]
    fn resident_capture_keeps_the_device_identity_for_an_ordinary_key() {
        let mut state = ControlCaptureState::default();
        let control = state
            .observe(&neuron::controls::ControlEvent {
                pid: Some(neuron::registry::CanonicalPid::of(0x00a7)),
                    stream: neuron::controls::Stream::RawInput,
                hits: vec![(0x07, 0x1E)],
                raw: Vec::new(),
            })
            .expect("ordinary keyboard edge captures immediately");
        assert_eq!((control.page, control.usage, control.pid), (0x07, 0x1E, Some(neuron::registry::CanonicalPid::of(0x00A7))));
    }

    /// The resident observer fans out EVERY control edge in the process (the pump is a global
    /// bus); what keeps bind-capture sane is this state machine's own filtering. Left mouse is
    /// the load-bearing exclusion — it operates the capture dialog itself, so if it ever slipped
    /// through, clicking "record" would instantly bind Mouse 1 and the dialog could never be
    /// used again. Side buttons stay bindable.
    #[cfg(windows)]
    #[test]
    fn resident_capture_ignores_left_mouse_but_takes_side_buttons() {
        let mut state = ControlCaptureState::default();
        assert!(
            state
                .observe(&neuron::controls::ControlEvent {
                    pid: Some(neuron::registry::CanonicalPid::of(0x00a7)),
                    stream: neuron::controls::Stream::Pointer,
                    hits: vec![(0x09, 1)],
                    raw: Vec::new(),
                })
                .is_none(),
            "left mouse operates the dialog — never capturable"
        );
        let control = state
            .observe(&neuron::controls::ControlEvent {
                pid: Some(neuron::registry::CanonicalPid::of(0x00a7)),
                    stream: neuron::controls::Stream::RawInput,
                hits: vec![(0x09, 4)],
                raw: Vec::new(),
            })
            .expect("a side button is a bindable control");
        assert_eq!((control.page, control.usage, control.pid), (0x09, 4, Some(neuron::registry::CanonicalPid::of(0x00A7))));
    }

    #[cfg(windows)]
    proptest::proptest! {
        /// Any interleaving of devices and snapshots: what capture takes was just pressed on the
        /// device that reported it, and is never the pointer's left button.
        #[test]
        fn capture_only_takes_a_fresh_press_and_never_the_pointers_left_button(
            events in proptest::collection::vec(
                (0u16..3, 0usize..5, proptest::collection::vec((0u16..3, 0u16..4), 0..4)),
                1..40,
            ),
        ) {
            use neuron::controls::Stream;
            let streams = [Stream::Pointer, Stream::Keyboard, Stream::Pad(1), Stream::Collection(7), Stream::Deferred(0)];
            let pages = [0x09u16, 0x07, neuron::analog::AXIS_POS_PAGE];
            let mut state = ControlCaptureState::default();
            let mut last: std::collections::HashMap<(Option<neuron::registry::CanonicalPid>, Stream), Vec<(u16, u16)>> = std::collections::HashMap::default();
            for (dev, stream, hits) in events {
                let pid = Some(neuron::registry::CanonicalPid::of(0x100 + dev));
                let hits: Vec<(u16, u16)> = hits.into_iter().map(|(p, u)| (pages[usize::from(p)], u + 1)).collect();
                let ev = neuron::controls::ControlEvent { pid, stream: streams[stream], hits: hits.clone(), raw: Vec::new() };
                let before = last.insert((pid, streams[stream]), hits.clone()).unwrap_or_default();
                if let Some(c) = state.observe(&ev) {
                    proptest::prop_assert!(!(c.page == 0x09 && c.usage == 1 && streams[stream] == Stream::Pointer));
                    if c.page != neuron::controls::RAZER_MACRO_PAGE {
                        proptest::prop_assert!(hits.contains(&(c.page, c.usage)) && !before.contains(&(c.page, c.usage)), "{c:?} from {hits:?} after {before:?}");
                        proptest::prop_assert_eq!(c.pid, pid);
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_dongles_streams_keep_separate_baselines_and_held_left_hides_nothing() {
        use neuron::controls::{ControlEvent, Stream};
        let pid = Some(neuron::registry::CanonicalPid::of(0x00b9));
        let ev = |stream, hits: Vec<(u16, u16)>| ControlEvent { pid, stream, hits, raw: Vec::new() };
        let mut state = ControlCaptureState::default();
        state.observe(&ev(Stream::Pointer, vec![(0x09, 4)]));
        assert!(state.observe(&ev(Stream::Keyboard, Vec::new())).is_none());
        let c = state.observe(&ev(Stream::Pointer, vec![(0x09, 4), (0x09, 5)])).expect("a fresh press");
        assert_eq!((c.page, c.usage), (0x09, 5), "the keyboard collection's report doesn't reset the pointer's baseline");

        let mut state = ControlCaptureState::default();
        state.observe(&ev(Stream::Pointer, Vec::new()));
        let c = state.observe(&ev(Stream::Pointer, vec![(0x09, 1), (0x09, 4)])).expect("side button under a held left");
        assert_eq!((c.page, c.usage), (0x09, 4));
    }

    #[cfg(windows)]
    #[test]
    fn resident_capture_takes_the_fresh_button_over_a_held_stick_and_a_pads_button_one() {
        let pad = Some(neuron::registry::CanonicalPid::of(0x543a));
        let mut state = ControlCaptureState::default();
        let ev = |hits: Vec<(u16, u16)>| neuron::controls::ControlEvent {
            pid: pad,
            stream: neuron::controls::Stream::RawInput,
            hits,
            raw: vec![0x01, 0x02],
        };
        let stick = (neuron::analog::AXIS_POS_PAGE, 0x0130);
        let c = state.observe(&ev(vec![(0x09, 1), stick])).expect("a pad's Button 1 is bindable");
        assert_eq!((c.page, c.usage), (0x09, 1), "the button, not the stick already past its threshold");
        let mut state = ControlCaptureState::default();
        state.observe(&ev(vec![stick]));
        let c = state.observe(&ev(vec![(0x09, 3), stick])).expect("a fresh press");
        assert_eq!((c.page, c.usage), (0x09, 3), "the held stick isn't what was just pressed");
    }

    #[cfg(windows)]
    #[test]
    fn resident_capture_prefers_the_naga_keyboard_twin() {
        let mut state = ControlCaptureState::default();
        assert!(
            state
                .observe(&neuron::controls::ControlEvent {
                    // The receiver's deferred-button stream, reporting the MOUSE's own identity.
                    // It used to arrive as bucket pid 0xF0A7 that the capture path had to strip
                    // back to 0x00A7 before it could recognise the twin; the stream is its own
                    // field now, so the two events already agree on the device.
                    pid: Some(neuron::registry::CanonicalPid::of(0x00a7)),
                    stream: neuron::controls::Stream::Deferred(0),
                    hits: vec![(neuron::controls::RAZER_MACRO_PAGE, 0x20)],
                    raw: Vec::new(),
                })
                .is_none(),
            "receiver echo waits for its fixed-key twin"
        );
        let control = state
            .observe(&neuron::controls::ControlEvent {
                pid: Some(neuron::registry::CanonicalPid::of(0x00a7)),
                    stream: neuron::controls::Stream::RawInput,
                hits: vec![(0x07, 0x1E)],
                raw: Vec::new(),
            })
            .expect("same-device keyboard twin wins");
        assert_eq!((control.page, control.usage, control.pid), (0x07, 0x1E, Some(neuron::registry::CanonicalPid::of(0x00A7))));
    }

    #[cfg(windows)]
    #[test]
    fn resident_capture_commits_a_lone_macro_key_after_settle() {
        let t0 = std::time::Instant::now();
        let mut state = ControlCaptureState::default();
        assert!(state.observe_at(&neuron::controls::ControlEvent {
            pid: Some(neuron::registry::CanonicalPid::of(0x0221)),
            stream: neuron::controls::Stream::Deferred(0),
            hits: vec![(neuron::controls::RAZER_MACRO_PAGE, 0x22)],
            raw: Vec::new(),
        }, t0, false).is_none());
        assert!(state.0.settled(t0 + std::time::Duration::from_millis(40)).is_none());
        let control = state
            .0
            .settled(t0 + neuron::capture::CONTROL_TWIN_SETTLE)
            .expect("expired candidate commits");
        assert_eq!(
            (control.page, control.usage, control.pid),
            (neuron::controls::RAZER_MACRO_PAGE, 0x22, Some(neuron::registry::CanonicalPid::of(0x0221)))
        );
    }

    /// Every capture flow shares one process-global latch, [`CAPTURE_ACTIVE`], which the live
    /// dispatcher reads to suppress dispatch while a control is being bound. If a capture ever
    /// ends WITHOUT lowering it, the dispatcher swallows every input edge from then on: no binds
    /// fire, nothing on screen says why, and only a restart clears it. That is the most severe
    /// failure this module can produce, and until now the file had no tests at all.
    ///
    /// The dead-window path is the one that can reach it: the worker completes after the window
    /// is gone (close-to-tray hides rather than drops the handle, so this needs a genuinely
    /// dropped window — process teardown, or any future path that releases it), the `Weak` fails
    /// to upgrade, and each `finish_*` returned early. Every one of the four now routes through
    /// `end_capture_without_window`, which is what this pins.
    #[test]
    fn a_capture_that_outlives_its_window_never_leaves_the_dispatcher_gated() {
        let _guard = CAPTURE_TEST_LOCK.lock().expect("capture test lock");
        // Simulate the state a live capture leaves behind, then the dead-window completion.
        CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
        neuron::intercept::set_paused(true);
        RECORDING.store(1, Ordering::Relaxed);
        CAP_WINDOW.with(|c| *c.borrow_mut() = None); // a Weak that cannot upgrade

        end_capture_without_window();

        assert!(
            !CAPTURE_ACTIVE.load(Ordering::Relaxed),
            "the dispatcher gate MUST come down — a stuck latch kills every binding process-wide"
        );
        assert!(
            !recording(),
            "the REC/STOP toggle must not wedge in 'recording' either"
        );
        assert!(
            !neuron::intercept::paused(),
            "the interceptor pause must release too — a leaked pause silently kills every \
             device remap AND the cast-trigger swallow until the next capture completes"
        );
        CHORD_HANDLER.with(|h| assert!(h.borrow().is_none(), "handler cells hold closures over the dead window"));
        CTL_HANDLER.with(|h| assert!(h.borrow().is_none()));
        SEQ_HANDLER.with(|h| assert!(h.borrow().is_none()));
    }

    /// `cancel` is the ESC / dialog-closed path. It must lower the latch and ARM the stop flag,
    /// but it deliberately does NOT bump the generation: the in-flight worker still owns its
    /// generation and delivers a `(0, "cancelled")` completion, which the handler interprets as
    /// "no bind was made". Pinning that here so a future "tidy up" doesn't turn a cancel into a
    /// silent bind of VK 0.
    #[test]
    fn cancel_lowers_the_gate_and_arms_the_stop_flag() {
        let _guard = CAPTURE_TEST_LOCK.lock().expect("capture test lock");
        let stop = Arc::new(AtomicBool::new(false));
        CANCEL.with(|c| *c.borrow_mut() = Some(stop.clone()));
        CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
        neuron::intercept::set_paused(true);

        cancel();

        assert!(!CAPTURE_ACTIVE.load(Ordering::Relaxed), "cancel lowers the dispatcher gate");
        assert!(!neuron::intercept::paused(), "cancel releases the interceptor pause");
        assert!(stop.load(Ordering::Relaxed), "the capture worker is told to stop");
        CANCEL.with(|c| assert!(c.borrow().is_none(), "the stop cell is cleared for the next capture"));
    }

    /// A STALE completion (its capture was superseded by a newer one, so the generation moved) is
    /// inert: it must not lower a gate the NEW capture raised, and must not consume the new
    /// capture's handler. This is the supersession contract every `finish_*` opens with, and it is
    /// what keeps "click bind, change your mind, click bind again" from eating the second bind.
    #[test]
    fn a_stale_completion_cannot_disturb_the_capture_that_replaced_it() {
        let _guard = CAPTURE_TEST_LOCK.lock().expect("capture test lock");
        let stale_gen = GENERATION.with(|g| {
            let v = g.get() + 1;
            g.set(v);
            v
        });
        // the NEWER capture bumps the generation and raises the gate
        GENERATION.with(|g| g.set(g.get() + 1));
        CAPTURE_ACTIVE.store(true, Ordering::Relaxed);
        neuron::intercept::set_paused(true);
        CAP_WINDOW.with(|c| *c.borrow_mut() = None);

        // the older worker lands late — with no window, so it would otherwise take the
        // dead-window path and clear everything the new capture just set up.
        finish_ctl(stale_gen, None);

        assert!(
            CAPTURE_ACTIVE.load(Ordering::Relaxed),
            "a superseded completion must not lower the live capture's gate"
        );
        CAPTURE_ACTIVE.store(false, Ordering::Relaxed); // leave the global clean for other tests
        neuron::intercept::set_paused(false);
    }

    #[cfg(windows)]
    #[test]
    fn pointer_left_click_captures_only_after_grace_when_enabled() {
        use neuron::controls::{ControlEvent, Stream};
        let t0 = std::time::Instant::now();
        let pid = Some(neuron::registry::CanonicalPid::of(0x00b9));
        let click = ControlEvent {
            pid,
            stream: Stream::Pointer,
            hits: vec![(0x09, 1)],
            raw: Vec::new(),
        };
        let mut base = ControlCaptureState::with_left_click(false);
        assert!(base.observe_at(&click, t0, false).is_none());

        let mut hyper = ControlCaptureState(neuron::capture::ControlCaptureSelector::new(
            neuron::capture::CaptureOptions { allow_pointer_left: true, only_pid: None },
            t0,
        ));
        assert!(hyper.observe_at(&click, t0, false).is_none(), "opening click during grace is ignored");
        let _ = hyper.observe_at(&ControlEvent { pid, stream: Stream::Pointer, hits: Vec::new(), raw: Vec::new() }, t0 + std::time::Duration::from_millis(10), false);
        let past_grace = t0 + neuron::capture::LEFT_CLICK_GRACE;
        assert!(hyper.observe_at(&click, past_grace, true).is_none(), "hovering cancel suppresses left click");
        let _ = hyper.observe_at(&ControlEvent { pid, stream: Stream::Pointer, hits: Vec::new(), raw: Vec::new() }, past_grace + std::time::Duration::from_millis(5), false);
        let got = hyper.observe_at(&click, past_grace + std::time::Duration::from_millis(10), false).expect("pointer Left Click captures after grace on HyperShift");
        assert_eq!((got.page, got.usage, got.pid), (0x09, 1, pid));
    }

    #[test]
    fn cancel_drops_ctl_handler_so_late_finish_ctl_cannot_bind() {
        let _guard = CAPTURE_TEST_LOCK.lock().expect("capture test lock");
        let called = Arc::new(AtomicBool::new(false));
        let flag = called.clone();
        let gen = GENERATION.with(|g| {
            let v = g.get() + 1;
            g.set(v);
            v
        });
        CTL_HANDLER.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |_, _| flag.store(true, Ordering::SeqCst)));
        });
        cancel();
        finish_ctl(gen, Some((0x09, 1, None)));
        assert!(!called.load(Ordering::SeqCst), "cancelled session must reject late finish_ctl");
    }

    #[test]
    fn cancel_bumps_generation_and_clears_chord_and_seq_handlers() {
        // Serialize with the other cancel/gate tests: `cancel()` clears the process-global
        // CAPTURE_ACTIVE latch, so an unlocked run could lower a gate a locked test just raised.
        let _guard = CAPTURE_TEST_LOCK.lock().expect("capture test lock");
        let before = GENERATION.with(std::cell::Cell::get);
        CHORD_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(|_, _, _, _| {})));
        SEQ_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(|_, _| {})));
        cancel();
        let after = GENERATION.with(std::cell::Cell::get);
        assert_ne!(before, after, "cancel() must bump GENERATION to invalidate in-flight completions");
        assert!(CHORD_HANDLER.with(|h| h.borrow().is_none()), "cancel() must drop CHORD_HANDLER");
        assert!(SEQ_HANDLER.with(|h| h.borrow().is_none()), "cancel() must drop SEQ_HANDLER");
    }
}
