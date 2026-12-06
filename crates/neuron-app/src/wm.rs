// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! WINDOW QUICK-ACTIONS — bindable primitives that move, hide, raise and remember windows.
//!
//! These are the prebuilt verbs the spine offers for living in a desk full of windows: summon a
//! window to your hand, banish what's in your way, pin a reference on top, tether a warpstone you
//! snap back to. All host-side Win32 (no overlay surface), so they fire from any trigger — key,
//! wedge, glyph, app rule — the same as every other [`Action`].
//!
//! Honesty: focus changes go through teleport's `force_foreground` (the topmost-flip + input
//! handoff Windows requires; the last-resort synthesis is arm-gated). Minimise/topmost are pure
//! window-manager calls that work cross-process without focus rights. Nothing here writes to a
//! device.
//!
//! ## Shape — portable verbs over a compile-checked per-OS primitive SEAM
//! The whole file used to be `#![cfg(windows)]`, which welded the verbs (and their safety gates) to
//! Windows and stopped their callers compiling off-Windows. The verbs, the enums, the summon CYCLE
//! map, the tether `stones`, every pick-resolution and PREVIEW path, and — load-bearing — every
//! SAFETY GATE (kill's safe-mode suppression, self-guard, and critical-process denylist; banish's
//! fallbacks; the pin/tether preview honesty) now live in this PORTABLE layer, byte-for-byte
//! unchanged, and call a small set of OS window PRIMITIVES (`focused`, `under_cursor`, `minimize`,
//! `terminate`, …) through the [`WmOs`] trait. Two backends implement it: [`imp::Win`] is the real
//! Win32, [`stub::Null`] is an honest no-op (`None`/empty/`Err`). The verbs reach the live one via
//! [`os()`] — `imp::Win` on Windows, `stub::Null` elsewhere — both zero-sized, so `impl WmOs` is a
//! zero-cost dispatch. The window handle stays an opaque `isize`: the portable logic never inspects
//! it, only routes it back through the trait.
//!
//! Why a TRAIT and not two free-fn modules + a `use … as os` alias: the stub's no-op bodies need no
//! platform APIs, so it is **always compiled** (NOT cfg-gated). On Windows the compiler therefore
//! type-checks `impl WmOs for Null` against the SAME trait the verbs call — any drift between what a
//! verb needs and what a backend provides breaks the build on EVERY target, instead of silently
//! passing on Windows and only surfacing the first time someone builds off-Windows. The seam is now
//! parity-enforced by the type system, not by hand.
//!
//! Scope honesty: the verbs are seam-ready and the stub is compile-checked on every build, but the
//! APP is still Windows-only — the verbs' Win32 backend leans on sibling modules (`glance.rs`,
//! `teleport.rs`) that are themselves `#[cfg(windows)]` and not yet seam-extracted. Off-Windows the
//! verbs all run and honestly report "no window"; a full cross-platform app awaits those siblings.

//! WINDOW QUICK-ACTIONS — bindable primitives that move, hide, raise and remember windows.
//!
//! These are the prebuilt verbs the spine offers for living in a desk full of windows: summon a
//! window to your hand, banish what's in your way, pin a reference on top, tether a warpstone you
//! snap back to. All host-side, no overlay surface, so they fire from any trigger — key, wedge,
//! glyph, app rule — the same as every other [`Action`].
//!
//! ## Shape — portable verbs over a compile-checked per-OS primitive SEAM
//! The whole file used to be `#![cfg(windows)]`, which welded the verbs (and their safety gates) to
//! Windows and stopped their callers compiling off-Windows. The verbs, the enums, the summon CYCLE
//! map, the tether `stones`, every pick-resolution and PREVIEW path, and — load-bearing — every
//! SAFETY GATE (kill's safe-mode suppression, self-guard, and critical-process denylist; banish's
//! fallbacks; the pin/tether preview honesty) live in this PORTABLE layer, and call a small set of OS
//! window PRIMITIVES (`focused`, `under_cursor`, `minimize`, `terminate`, …) through the [`WmOs`]
//! trait. Three backends implement it: [`imp::Win`] is the real Win32, [`imp::Linux`] is the real
//! Linux desktop seam, and [`stub::Null`] is an honest no-op. The verbs reach the live one through
//! [`os()`] — all zero-sized, so `impl WmOs` is a zero-cost dispatch. The window handle stays an
//! opaque `isize`: the portable logic never inspects it, only routes it back through the trait.
//!
//! Why a TRAIT and not two free-fn modules + a `use … as os` alias: a backend's bodies need not touch
//! any platform API to compile-check, so the no-op is **always compiled** (NOT cfg-gated) and the
//! compiler type-checks all three against the SAME signatures the verbs call. Drift between what a
//! verb needs and what a backend provides breaks the build on EVERY target, instead of silently
//! passing on Windows and surfacing the first time someone builds off-Windows. Parity is
//! type-enforced, not maintained by hand.
//!
//! ## Why the acts return `Result`
//!
//! A Linux desktop can REFUSE, and it refuses for reasons worth reading: sway has no minimise,
//! Hyprland's `pin` is not always-on-top, X11 has no client-side "put this window here". So the acts
//! return `Result` and the error lands in the status line verbatim. On Windows the calls cannot fail
//! in a way the user could act on, so that backend returns `Ok` — its failures are already reported by
//! its own status path. A verb that a desktop cannot do says WHICH desktop and WHAT to use instead.

use neuron::action::{SummonMode, WindowPick};

/// The OS window PRIMITIVES every verb routes through — the parity-enforced seam. All three backends
/// implement it against the SAME signatures the verbs call, so the compiler catches any drift on every
/// target. Methods take `&self`; the implementors are zero-sized, so the receiver is free.
trait WmOs {
    /// Every window matching `needle` as `(hwnd, title)`, frontmost first (the summon CYCLE source).
    fn matches(&self, needle: &str) -> Vec<(isize, String)>;
    /// Run `name` as an app: the Win+R resolve. The caller holds the arm gate.
    fn shell_open(&self, name: &str) -> bool;
    /// The live cursor position in screen pixels, or `None` when this platform will not say. `None`
    /// is not `(0, 0)`: a hover pick must never act on a guess about where the pointer is.
    fn cursor(&self) -> Option<(i32, i32)>;
    /// Bring `hwnd` to the foreground (teleport's topmost-flip + arm-gated input handoff on Windows).
    fn focus(&self, hwnd: isize) -> Result<(), String>;
    /// Pull `hwnd` so its centre lands on a screen point (the summon-here move).
    fn summon_to(&self, hwnd: isize, to: (i32, i32)) -> Result<(), String>;
    /// The lowercased exe file-stem owning `hwnd` (the kill denylist key).
    fn exe_stem(&self, hwnd: isize) -> String;
    /// The PID owning `hwnd` (0 if it can't be found).
    fn pid_of(&self, hwnd: isize) -> u32;
    /// Our own PID — the kill self-guard compares against this.
    fn current_pid(&self) -> u32;
    /// Force-terminate `pid`. See [`TerminateOutcome`].
    fn terminate(&self, pid: u32) -> TerminateOutcome;
    /// Is `stem` a process whose death would take this session with it — the shell, the session
    /// manager, the display server? `Some(reason)` to refuse, `None` to allow.
    ///
    /// This lives in the backend because the names are the backend's: `explorer` and `dwm` on Windows,
    /// `systemd` and `gnome-shell` here. A list in the portable layer would be a list that matched
    /// nothing on either platform.
    fn is_session_critical(&self, stem: &str) -> Option<String>;
    /// The foreground top-level window, if any.
    fn focused(&self) -> Option<isize>;
    /// The top-level window under the cursor (shell/desktop/tool surfaces excluded).
    fn under_cursor(&self) -> Option<isize>;
    /// Every visible top-level window mostly HIDDEN behind others (the declutter sweep).
    fn occluded(&self) -> Vec<isize>;
    /// Can this platform SEE which windows are covered at all? An empty [`Self::occluded`] means
    /// "your desk is clear" only when this is true; otherwise it means nobody can tell, and the verb
    /// says so instead of congratulating the user on a tidy desk that may be a pile.
    fn sees_occlusion(&self) -> bool;
    /// Is `hwnd` still a live window?
    fn is_window(&self, hwnd: isize) -> bool;
    /// Is `hwnd` the foreground window right now?
    fn is_foreground(&self, hwnd: isize) -> bool;
    /// Restore `hwnd` if it is minimised.
    fn restore_if_min(&self, hwnd: isize) -> Result<(), String>;
    /// Minimise `hwnd`.
    fn minimize(&self, hwnd: isize) -> Result<(), String>;
    /// Release any leftover cursor clip after banishing `hwnd`.
    fn free_cursor(&self, hwnd: isize);
    /// Does this platform have an always-on-top state at all? `false` where it does not — a tiling
    /// window manager, Hyprland's `pin`-is-not-the-same-thing — and the pin preview then offers nothing
    /// rather than offering a verb whose only answer would be a refusal.
    fn has_topmost(&self) -> bool;
    /// Is `hwnd` currently always-on-top? (read-only — the bit `toggle_topmost` flips.)
    fn is_topmost(&self, hwnd: isize) -> bool;
    /// Flip `hwnd`'s always-on-top bit; returns the NEW state (true = now topmost).
    fn toggle_topmost(&self, hwnd: isize) -> Result<bool, String>;
    /// Does this platform have a fullscreen state at all? Same shape as `has_topmost`: a tiling
    /// compositor that refuses fullscreen gets `false` here and the verb offers nothing rather
    /// than a refusal.
    fn has_fullscreen(&self) -> bool;
    /// Is `hwnd` currently fullscreen? (read-only — the bit `toggle_fullscreen` flips.)
    fn is_fullscreen(&self, hwnd: isize) -> bool;
    /// Flip `hwnd`'s fullscreen bit; returns the NEW state (true = now fullscreen).
    fn toggle_fullscreen(&self, hwnd: isize) -> Result<bool, String>;
    /// `hwnd`'s screen rect as `(left, top, right, bottom)`.
    fn window_rect(&self, hwnd: isize) -> Option<(i32, i32, i32, i32)>;
    /// Warp the cursor to `(x, y)` and HOLD it there for a breath against the post-warp burst.
    fn pin_cursor(&self, x: i32, y: i32) -> Result<(), String>;
    /// A short, friendly window title for status lines (the exe stem if title is empty/huge).
    fn title_of(&self, hwnd: isize) -> String;
}

/// The live backend the verbs call: Win32 on Windows, the Linux desktop seam on Linux, the
/// always-compiled no-op elsewhere. All implementors are zero-sized, so returning `impl WmOs` by value
/// is a zero-cost selection.
#[cfg(windows)]
fn os() -> impl WmOs {
    imp::Win
}
#[cfg(target_os = "linux")]
fn os() -> impl WmOs {
    imp_linux::Linux
}
#[cfg(not(any(windows, target_os = "linux")))]
fn os() -> impl WmOs {
    stub::Null
}

/// Session-critical processes on Windows. `TerminateProcess` on any of these crashes or locks the whole
/// session: the shell, the desktop window manager, and the services the logon depends on. Windows
/// protects most of them at the OS level too, but the verb gives a CLEAR reason here instead of a
/// confusing "access denied — elevated?".
#[cfg(windows)]
fn win_critical() -> &'static [&'static str] {
    &[
        "system",
        "smss",
        "csrss",
        "wininit",
        "winlogon",
        "services",
        "lsass",
        "dwm",
        "explorer",
        "fontdrvhost",
    ]
}

/// Whether `pid` stops existing within `budget`.
///
/// The one place the verb's promise — "killed" means gone — is actually checked, on both platforms. A
/// process that has exited but not been reaped by its parent still has a `/proc` entry on Linux and a
/// handle that still signals on Windows, so this is deliberately about the process object, not about a
/// signal having been accepted.
fn wait_gone(pid: u32, budget: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if !alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Is `pid` still a live process? Platform-specific and deliberately separate from the wait above, so
/// the wait's contract has one obvious answer per platform.
#[cfg(windows)]
fn alive(pid: u32) -> bool {
    // SAFETY: OpenHandle on a pid we were given by the verb; a handle that cannot be opened is a
    // process that no longer exists for our purposes.
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &raw mut code) != 0;
        let _ = CloseHandle(handle);
        ok && code == STILL_ACTIVE as u32
    }
}

/// Is `pid` still a live process? `/proc/<pid>` is the test: the directory is removed when the process
/// is gone, whether it exited on its own or was killed.
#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn alive(_pid: u32) -> bool {
    false
}

/// Outcome of asking the OS to terminate a process — kept three-state so the shared `kill` verb can
/// report three distinguishable messages:
///
/// - `Err(())` — the request could not be made at all (no handle, no permission, no such tool).
/// - `Ok(true)` — **the process is gone.** Not "the call returned", and not "a polite request was
///   sent": a verb that reports a kill on the strength of a queued `SIGTERM` reports one that has not
///   happened, and the app it was aimed at may well be the hung one that ignores polite requests.
///   Backends therefore wait, bounded, for the pid to disappear and report what they observed.
/// - `Ok(false)` — the request was made and the process is still there.
type TerminateOutcome = Result<bool, ()>;

/// Why this platform cannot say which windows are buried. One sentence in one place, so the
/// declutter sweep's message is the same wherever it runs.
#[cfg(target_os = "linux")]
fn no_occlusion_reason() -> &'static str {
    imp_linux::OCCLUDED_IS_HONEST
}

#[cfg(not(target_os = "linux"))]
fn no_occlusion_reason() -> &'static str {
    "this platform does not report window coverage"
}

// ── SUMMON ──────────────────────────────────────────────────────────────────────────────────────

/// Summon the app `needle` (title/exe substring, like glance), delivered by `mode`. Summon now
/// means "give me that app", open or not: NO match LAUNCHES it (resolved the Win+R way, so `brave`
/// opens Brave even when nothing's running); ONE match is raised/brought; SEVERAL matches CYCLE —
/// a bound key has no wheel under it to fan into, so each press walks to the NEXT window of the app
/// (a stable order, wrapping), the way a taskbar icon steps an app's windows. The radial wheel
/// still FANS all the matches out visually as a second tier (see `beacon::resolve_fan`).
pub fn summon(needle: &str, mode: SummonMode) -> String {
    let wins = os().matches(needle);
    match wins.len() {
        0 => launch(needle),
        1 => summon_hwnd(wins[0].0, mode),
        n => {
            // STABLE order (by hwnd) so the cycle visits EVERY window — raising one reshuffles the
            // focus z-order, so we can't index the focus-ordered list; we remember the last hwnd we
            // brought forward and advance past it instead.
            let mut order: Vec<isize> = wins.iter().map(|(h, _)| *h).collect();
            order.sort_unstable();
            let last = summon_cycle()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(needle)
                .copied();
            let next = match last.and_then(|h| order.iter().position(|&x| x == h)) {
                Some(i) => order[(i + 1) % n],
                None => order[0],
            };
            summon_cycle()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(needle.to_string(), next);
            let at = order.iter().position(|&x| x == next).unwrap_or(0) + 1;
            format!(
                "{} \u{00b7} {at}/{n} (press to cycle)",
                summon_hwnd(next, mode)
            )
        }
    }
}

/// Per-app cursor for the bound-key summon CYCLE: the last window brought forward for a needle, so
/// the next press advances to a different one (the wheel fans the matches; a key walks them).
fn summon_cycle() -> &'static std::sync::Mutex<std::collections::HashMap<String, isize>> {
    use std::sync::OnceLock;
    static C: OnceLock<std::sync::Mutex<std::collections::HashMap<String, isize>>> = OnceLock::new();
    C.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Deliver an already-resolved window per `mode` — the body summon shares with the wheel's
/// fan-out (which hands a SPECIFIC matched hwnd, so a multi-match summon picks exactly one).
pub(crate) fn summon_hwnd(hwnd: isize, mode: SummonMode) -> String {
    let title = os().title_of(hwnd);
    match mode {
        SummonMode::Here => match os().cursor() {
            Some(at) => match os().summon_to(hwnd, at) {
                Ok(()) => format!("summoned {title} \u{2192} here"),
                Err(why) => format!("could not summon {title} here — {why}"),
            },
            // A platform that will not say where the pointer is cannot be asked to put a window
            // under it, and guessing would move a window somewhere the user did not point.
            None => format!("could not summon {title} here — this desktop will not say where the pointer is"),
        },
        SummonMode::Focus => match os().focus(hwnd) {
            Ok(()) => format!("summoned {title}"),
            Err(why) => format!("could not summon {title} — {why}"),
        },
        SummonMode::Toggle => {
            if os().is_foreground(hwnd) {
                match os().minimize(hwnd) {
                    Ok(()) => format!("{title} dropped"),
                    Err(why) => format!("could not drop {title} — {why}"),
                }
            } else {
                match os().restore_if_min(hwnd).and_then(|()| os().focus(hwnd)) {
                    Ok(()) => format!("{title} raised"),
                    Err(why) => format!("could not raise {title} — {why}"),
                }
            }
        }
    }
}

/// LAUNCH an app by name when none of its windows are open — the "summon it into existence" half.
/// Spawning a process is a real side-effect, so it honours the SAME arm gate as `Run`/scripts
/// (a launch a window-verb couldn't already do must not fire in safe mode).
fn launch(needle: &str) -> String {
    let name = needle.trim();
    if name.is_empty() {
        return "summon needs an app name".into();
    }
    if !neuron::action::process_spawn_armed() {
        return format!("summon would launch '{name}' [disarmed]");
    }
    // ShellExecute's success sentinel is the legacy "> 32" (the HINSTANCE is a status code here);
    // `shell_open` does the raw call and that comparison, returning the plain success bool.
    if os().shell_open(name) {
        format!("\u{2728} launched {name}")
    } else {
        format!("no '{name}' open, and couldn't launch it")
    }
}

// ── BANISH (minimise) ────────────────────────────────────────────────────────────────────────────

/// Banish (minimise) per `pick`: the focused window, the one under the cursor, or every window
/// buried behind another (the declutter sweep).
pub fn banish(pick: WindowPick) -> String {
    match pick {
        WindowPick::Focused => match os().focused() {
            Some(h) => {
                let t = os().title_of(h);
                match os().minimize(h) {
                    Ok(()) => {
                        os().free_cursor(h);
                        format!("banished {t}")
                    }
                    Err(why) => format!("could not banish {t} — {why}"),
                }
            }
            None => "nothing focused to banish".into(),
        },
        WindowPick::Hover => match os().under_cursor() {
            Some(h) => {
                let t = os().title_of(h);
                match os().minimize(h) {
                    Ok(()) => {
                        os().free_cursor(h);
                        format!("banished {t} (under cursor)")
                    }
                    Err(why) => format!("could not banish {t} — {why}"),
                }
            }
            None => "no window under the cursor".into(),
        },
        WindowPick::Behind => {
            let buried = os().occluded();
            if buried.is_empty() {
                // An empty list here means the platform cannot SEE what is buried, which is not the
                // same as a clear desk. The backend says which it is, so the line does too.
                return if os().sees_occlusion() {
                    "nothing's buried \u{2014} your desk is clear".into()
                } else {
                    format!("nothing buried that this desktop will name ({})", no_occlusion_reason())
                };
            }
            let mut kept = 0usize;
            for &h in &buried {
                if os().minimize(h).is_ok() {
                    kept += 1;
                }
            }
            match kept {
                1 => "banished 1 buried window".into(),
                n => format!("banished {n} buried windows"),
            }
        }
    }
}

// ── KILL (force-terminate the owning process) ──────────────────────────────────────────────────────

/// Force-TERMINATE the process owning the picked window — not a polite `WM_CLOSE`, the hard
/// `TerminateProcess` for a hung app. Gated by the arm switch (safe-mode suppresses it) since it's
/// destructive and unrecoverable. `Behind` falls back to the focused window (killing every buried
/// app at once would be a footgun).
pub fn kill(pick: WindowPick) -> String {
    if !neuron::action::input_armed() {
        return "kill suppressed \u{2014} safe mode (arm input to allow)".into();
    }
    let hwnd = match pick {
        WindowPick::Hover => os().under_cursor(),
        _ => os().focused(),
    };
    let Some(hwnd) = hwnd else {
        return "no window to kill".into();
    };
    let t = os().title_of(hwnd);
    let stem = os().exe_stem(hwnd);
    // never let the user terminate US by accident (kill the hovered tile and lose the app).
    let pid = os().pid_of(hwnd);
    if pid == 0 {
        return format!("can't find {t}'s process");
    }
    if pid == os().current_pid() {
        return "won't kill Neuron itself".into();
    }
    // Refuse to force-terminate a session-critical process: killing the shell or a session manager
    // takes the whole session with it, and a hover-misfire must never be able to do that. WHAT is
    // critical is the backend's knowledge and only the backend's — the Windows list is `explorer`,
    // `dwm`, `winlogon`, and this session's are `systemd`, `gnome-shell`, `sway`, `Xorg`. A shared
    // list would be a list that matches nothing on the platform it was written for and nothing on
    // the other, which is how a Linux hover-misfire ends up killing the compositor.
    if let Some(reason) = os().is_session_critical(&stem) {
        return format!("{reason} ({stem})");
    }
    match os().terminate(pid) {
        Err(()) => format!("can't terminate {stem} (access denied \u{2014} elevated?)"),
        Ok(true) => format!("\u{2620} killed {stem} ({t})"),
        Ok(false) => format!("terminate failed on {stem}"),
    }
}

// ── PIN (always-on-top toggle) ────────────────────────────────────────────────────────────────────

/// Pin (toggle always-on-top) per `pick` (focused / hover). Behind isn't meaningful for pin, so it
/// falls back to the focused window.
pub fn pin(pick: WindowPick) -> String {
    let hwnd = match pick {
        WindowPick::Hover => os().under_cursor(),
        _ => os().focused(),
    };
    let Some(hwnd) = hwnd else {
        return "no window to pin".into();
    };
    let t = os().title_of(hwnd);
    match os().toggle_topmost(hwnd) {
        Ok(true) => format!("\u{1f4cc} {t} pinned on top"),
        Ok(false) => format!("{t} unpinned"),
        Err(why) => format!("could not pin {t} — {why}"),
    }
}

// ── FULLSCREEN (toggle) ─────────────────────────────────────────────────────────────────────────

/// Fullscreen per `pick` (focused / hover). Mirrors `pin`: the state lives on the window, the verb
/// flips it and reports the new one.
pub fn fullscreen(pick: WindowPick) -> String {
    let hwnd = match pick {
        WindowPick::Hover => os().under_cursor(),
        _ => os().focused(),
    };
    let Some(hwnd) = hwnd else {
        return "no window to fullscreen".into();
    };
    let t = os().title_of(hwnd);
    match os().toggle_fullscreen(hwnd) {
        Ok(true) => format!("\u{1f5b5} {t} fullscreen"),
        Ok(false) => format!("{t} left fullscreen"),
        Err(why) => format!("could not fullscreen {t} — {why}"),
    }
}

/// Predict the fullscreen toggle for `pick` (read-only): the window a press targets + whether it is
/// ALREADY fullscreen — same label-honesty gate as `pin_preview`. A desktop with no fullscreen
/// state offers nothing rather than a preview whose only answer would be a refusal.
pub fn fullscreen_preview(pick: WindowPick) -> Option<(String, bool)> {
    if !os().has_fullscreen() {
        return None;
    }
    let hwnd = match pick {
        WindowPick::Hover => os().under_cursor(),
        _ => os().focused(),
    }?;
    Some((os().title_of(hwnd), os().is_fullscreen(hwnd)))
}

/// Predict the pin toggle for `pick` (read-only): the window a press targets + whether it's
/// ALREADY pinned — so the wedge can say "unpin" on a pinned window instead of always claiming
/// "pin" (the same label-lies-about-the-press bug the tether had). `Behind` → focused, like `pin()`.
pub fn pin_preview(pick: WindowPick) -> Option<(String, bool)> {
    // A desktop with no always-on-top state has no pin to preview, and a preview that says "pin" and then
    // answers "this window manager has no such state" is exactly the lie this gate exists to stop. The
    // platform knowledge lives in the backend; the gate itself is portable.
    if !os().has_topmost() {
        return None;
    }
    let hwnd = match pick {
        WindowPick::Hover => os().under_cursor(),
        _ => os().focused(),
    }?;
    Some((os().title_of(hwnd), os().is_topmost(hwnd)))
}

// ── TETHER (the warpstone) ────────────────────────────────────────────────────────────────────────

/// A saved window-state: which window, and where in it the cursor sat (relative to its top-left, so
/// the cursor lands in the same SPOT even if the window has since moved).
#[derive(Clone, Copy)]
struct Anchor {
    hwnd: isize,
    rel: (i32, i32),
}

fn stones() -> &'static std::sync::Mutex<std::collections::HashMap<String, Anchor>> {
    use std::sync::OnceLock;
    static S: OnceLock<std::sync::Mutex<std::collections::HashMap<String, Anchor>>> =
        OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// One stone's anchor, read out under the lock and checked OUTSIDE it.
///
/// The check is a window-liveness question, and on Linux that question costs a compositor query — a
/// subprocess. Holding the map's lock across it would block every other reader of the stones (the UI
/// thread that draws the teleport map, the radial's preview) for as long as the desktop takes to
/// answer, which is the "leaf lock, released before the callback" discipline the core seams state and
/// test for. So: copy under, check after.
fn live_stone(key: &str) -> Option<Anchor> {
    let anchor = stones()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(key)
        .copied();
    anchor.filter(|a| os().is_window(a.hwnd))
}

/// Every live anchor, read out under the lock and checked outside it. Order is arbitrary.
fn live_stones() -> Vec<Anchor> {
    // The intermediate Vec is load-bearing: the stones lock must drop before the OS calls below.
    #[allow(clippy::needless_collect)]
    let anchors: Vec<Anchor> = stones()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .copied()
        .collect();
    anchors.into_iter().filter(|a| os().is_window(a.hwnd)).collect()
}

/// The windows currently holding a tether anchor (any slot) — so the teleport map can SHOW where
/// your warpstones are while you aim. Dead/closed windows are filtered out (a stone whose window
/// is gone is as good as unset, exactly as [`tether`] treats it).
pub fn tether_hwnds() -> Vec<isize> {
    live_stones().into_iter().map(|anchor| anchor.hwnd).collect()
}

/// What pressing the tether on `slot` would do RIGHT NOW — the wedge label predicts the action at
/// cast time instead of just naming the current stone. Mirrors [`tether`]'s exact three-state
/// decision (live anchor? cursor's window on it?) so what the label says IS what activation does.
/// `Release` is the destructive branch (the wedge can glow warm for it).
pub enum TetherPreview {
    /// nothing tethered here → a press SETS the stone at the current window+spot
    Set,
    /// away from the stone → a press WARPS back to `title`
    Warp { title: String },
    /// standing on the stone → a press RELEASES it (the only unset path)
    Release { title: String },
}

/// Predict the tether action for `slot` (see [`TetherPreview`]). Read-only — the same anchor +
/// foreground checks [`tether`] commits with, so the radial wedge never lies about its next press.
pub fn tether_preview(slot: &str) -> TetherPreview {
    let key = slot.trim().to_string();
    // a stone whose window has since closed is as good as unset — exactly tether()'s `existing`.
    let existing = live_stone(&key);
    match existing {
        Some(a) if os().is_foreground(a.hwnd) => TetherPreview::Release {
            title: os().title_of(a.hwnd),
        },
        Some(a) => TetherPreview::Warp {
            title: os().title_of(a.hwnd),
        },
        None => TetherPreview::Set,
    }
}

/// The warpstone — ONE intuitive button, three natural states off a single press: with nothing
/// tethered it drops the stone at the window+spot you're in now (mark); while you're away it warps
/// you back to it (recall); while you're already on it, it releases the tether (untether — the
/// thing the old toggle never let you do). To move a tether: release it (press while on it), then
/// press on the new window. `slot` names the stone (blank = the default; bind more for more stones).
pub fn tether(slot: &str) -> String {
    let key = slot.trim().to_string();
    let label = if key.is_empty() {
        String::new()
    } else {
        format!(" [{key}]")
    };
    // a stone whose window has since closed is as good as unset.
    let existing = live_stone(&key);

    match existing {
        // standing ON the tethered window → let it go (this is the untether the toggle never had)
        Some(a) if os().is_foreground(a.hwnd) => {
            stones()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
            format!("\u{1f5ff} tether released{label}")
        }
        // away from the stone → come back to it
        Some(a) => {
            warp_to(a);
            format!("\u{2728} warped back{label} \u{2192} {}", os().title_of(a.hwnd))
        }
        // nothing tethered → drop the stone here
        None => match capture() {
            Some(a) => {
                stones()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key, a);
                format!("\u{1f5ff} tethered{label} \u{2192} {}", os().title_of(a.hwnd))
            }
            None => "nothing to tether to here".into(),
        },
    }
}

// ── WORMHOLE (the two-anchor portal) ───────────────────────────────────────────────────────────────
// Where `tether` is arbitrary-place → ONE anchor, a wormhole is a portal between TWO fixed anchors:
// the slot holds A and B, and a press swaps you A ⇄ B (focus + cursor), regardless of which virtual
// desktop or window you're on. The two anchors live in the SAME `stones()` map under derived keys
// (a control-char prefix that no trimmed user slot can produce), so the warp machinery is shared.

/// The two `stones()` keys a wormhole `slot` stores its anchors under — `\u{1}` can't appear in a
/// trimmed user slot, so a wormhole's endpoints never collide with a plain mark tether's stone.
fn wormhole_keys(slot: &str) -> (String, String) {
    let s = slot.trim();
    (format!("\u{1}wh:{s}:a"), format!("\u{1}wh:{s}:b"))
}

/// What a wormhole press will do RIGHT NOW (the wedge predicts it). `Set` = an endpoint is still
/// empty, so a press CAPTURES the current window into it (`side` = "a"/"b" — the rebind that builds
/// the portal by use); `Swap` = both ends exist (or you're standing on one), and a press warps to
/// the OTHER endpoint named by `title`.
pub enum WormholePreview {
    Set { side: &'static str },
    Swap { title: String },
}

/// Predict the wormhole action for `slot` (see [`WormholePreview`]) — read-only, the exact anchor +
/// foreground checks [`wormhole`] commits with, so the wedge never lies.
pub fn wormhole_preview(slot: &str) -> WormholePreview {
    let (ka, kb) = wormhole_keys(slot);
    let (a, b) = (live_stone(&ka), live_stone(&kb));
    match (a, b) {
        // both ends set: a press swaps to the side you're NOT on (default → A when at neither).
        (Some(a), Some(b)) => {
            let to = if os().is_foreground(a.hwnd) { b } else { a };
            WormholePreview::Swap {
                title: os().title_of(to.hwnd),
            }
        }
        // a half-built portal completes itself: the empty endpoint is what a press captures next.
        (None, _) => WormholePreview::Set { side: "a" },
        (Some(_), None) => WormholePreview::Set { side: "b" },
    }
}

/// The WORMHOLE — a portal between two fixed anchors. With both ends set, a press swaps you A ⇄ B
/// (you land on the endpoint you're NOT currently at; from neither, you go to A). While an endpoint
/// is still empty, a press CAPTURES the current window+spot into it (A first, then B) — so you build
/// the portal by standing in each place and pressing once, and thereafter it just swaps. `slot`
/// names the portal (blank = the default; bind more for more portals). Reuses the warpstone warp.
pub fn wormhole(slot: &str) -> String {
    let key = slot.trim();
    let label = if key.is_empty() {
        String::new()
    } else {
        format!(" [{key}]")
    };
    let (ka, kb) = wormhole_keys(slot);
    let live = |k: &str| {
        stones()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(k)
            .copied()
            .filter(|a| os().is_window(a.hwnd))
    };
    let (a, b) = (live(&ka), live(&kb));

    match (a, b) {
        // both anchors live → swap to the far side (the side you're not standing on; A from neither)
        (Some(a), Some(b)) => {
            let to = if os().is_foreground(a.hwnd) { b } else { a };
            warp_to(to);
            format!("\u{1f300} wormhole{label} \u{2192} {}", os().title_of(to.hwnd))
        }
        // endpoint A empty → capture here as A (the first half of the portal)
        (None, _) => match capture() {
            Some(anc) => {
                stones()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(ka, anc);
                format!(
                    "\u{1f300} wormhole A set{label} \u{2192} {} \u{00b7} now mark B",
                    os().title_of(anc.hwnd)
                )
            }
            None => "nothing to anchor here".into(),
        },
        // A set, B empty → capture here as B (completes the portal)
        (Some(_), None) => match capture() {
            Some(anc) => {
                stones()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(kb, anc);
                format!(
                    "\u{1f300} wormhole B set{label} \u{2192} {} \u{00b7} press to swap",
                    os().title_of(anc.hwnd)
                )
            }
            None => "nothing to anchor here".into(),
        },
    }
}

/// Snapshot the current window-state (foreground window + cursor relative to it).
fn capture() -> Option<Anchor> {
    let hwnd = os().focused()?;
    let r = os().window_rect(hwnd)?;
    // No pointer means no anchor: a warpstone that remembers a guessed offset is worse than none,
    // because it lands the cursor somewhere the user never put it.
    let (x, y) = os().cursor()?;
    Some(Anchor {
        hwnd,
        rel: (x - r.0, y - r.1),
    })
}

/// Return to a saved state: restore + focus the window (switches desktop natively), drop the
/// cursor back on the same spot inside it — and make the landing STICK even while the physical
/// mouse keeps moving.
fn warp_to(a: Anchor) {
    // The stone's value is the window, not the cursor: restore and raise even where the platform
    // cannot move the pointer, and report the cursor's fate separately.
    let _ = os().restore_if_min(a.hwnd);
    let raised = os().focus(a.hwnd);
    if let Some(r) = os().window_rect(a.hwnd) {
        let (x, y) = (r.0 + a.rel.0, r.1 + a.rel.1);
        // clamp into the window so a shrunk window never parks the cursor off it
        let x = x.clamp(r.0, r.2 - 1);
        let y = y.clamp(r.1, r.3 - 1);
        let _ = os().pin_cursor(x, y);
    }
    // A tether reports what happened through its own message; the raise's own error is the one the
    // user needs when the stone's window is gone.
    if let Err(why) = raised {
        eprintln!("[wm] tether could not raise its window: {why}");
    }
}

// ── per-OS window primitives ─────────────────────────────────────────────────────────────────────
// The verbs above are platform-neutral: they route the opaque `isize` handle and decide what to do.
// Everything that actually TOUCHES the OS — focus, minimise, topmost, enumerate, terminate, cursor —
// lives behind the [`WmOs`] seam. `imp::Win` is the real Win32 (the bodies relocated VERBATIM from
// the old whole-file body, only wrapped as `&self` methods); `stub::Null` is an honest no-op so the
// verbs degrade to "no window" off-Windows, and — crucially — is ALWAYS compiled, so the compiler
// type-checks BOTH backends against the trait on every target (the parity guarantee). The verbs pick
// the live one through `os()`, calling `os().focused()` etc. without a cfg in their bodies.

#[cfg(target_os = "linux")]
#[path = "wm_linux.rs"]
mod imp_linux;

#[cfg(windows)]
mod imp {
    use super::{TerminateOutcome, WmOs};

    /// The real Win32 backend (zero-sized: every method talks straight to the OS, no state to hold).
    pub struct Win;

    impl WmOs for Win {
        fn matches(&self, needle: &str) -> Vec<(isize, String)> {
            crate::glance::matches(needle)
        }

        fn shell_open(&self, name: &str) -> bool {
            use windows_sys::Win32::UI::Shell::ShellExecuteW;
            use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            let file: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let verb: Vec<u16> = "open\0".encode_utf16().collect();
            let rc = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    file.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    SW_SHOWNORMAL as _,
                )
            };
            rc as isize > 32
        }

        fn cursor(&self) -> Option<(i32, i32)> {
            let mut c = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
            // SAFETY: a POINT out-param; GetCursorPos fills both fields and cannot fail for a
            // non-NULL out-param.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&raw mut c) };
            // (0,0) is a real place a cursor can be, and a failed GetCursorPos leaves the POINT at
            // the origin — so a zero is reported as unknown rather than as a position.
            (c.x != 0 || c.y != 0).then_some((c.x, c.y))
        }

        fn focus(&self, hwnd: isize) -> Result<(), String> {
            crate::teleport::force_foreground(hwnd);
            Ok(())
        }

        fn summon_to(&self, hwnd: isize, to: (i32, i32)) -> Result<(), String> {
            // `cross_desktop` is always true here and always was: the arm the verbs call is the
            // "summon it to my hand" one, and the Win32 move refuses to cross desktops anyway.
            let _ = crate::teleport::summon(hwnd, to, true);
            Ok(())
        }

        fn exe_stem(&self, hwnd: isize) -> String {
            crate::teleport::exe_stem(hwnd)
        }

        fn pid_of(&self, hwnd: isize) -> u32 {
            let mut pid = 0u32;
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                    hwnd as _, &raw mut pid,
                );
            }
            pid
        }

        fn current_pid(&self) -> u32 {
            unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() }
        }

        fn is_session_critical(&self, stem: &str) -> Option<String> {
            // Case-insensitively, like the Linux backend: the name a process reports is not guaranteed to
            // be lowercased by the caller, and a refusal that misses on capitalisation is no refusal.
            let stem = stem.to_lowercase();
            super::win_critical()
                .contains(&stem.as_str())
                .then(|| "refusing to kill a critical system process".to_string())
        }

        fn terminate(&self, pid: u32) -> TerminateOutcome {
            unsafe {
                use windows_sys::Win32::System::Threading::{
                    OpenProcess, TerminateProcess, PROCESS_TERMINATE,
                };
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if h.is_null() {
                    return Err(());
                }
                // SAFETY: a process handle opened for termination; TerminateProcess on it is the hard
                // stop this verb promises, and CloseHandle releases it on every path below.
                let ok = TerminateProcess(h, 1) != 0;
                windows_sys::Win32::Foundation::CloseHandle(h);
                // `TerminateProcess` returning true means the call was accepted, and Windows delivers it
                // at once for every process that can be terminated — but the verb's contract is that
                // the process is GONE, so wait for the handle to stop signalling a live object.
                Ok(ok && super::wait_gone(pid, std::time::Duration::from_millis(500)))
            }
        }

        fn focused(&self) -> Option<isize> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetAncestor, GetForegroundWindow, GA_ROOT,
            };
            unsafe {
                let h = GetForegroundWindow();
                if h.is_null() {
                    return None;
                }
                let root = GetAncestor(h, GA_ROOT);
                Some(if root.is_null() {
                    h as isize
                } else {
                    root as isize
                })
            }
        }

        fn under_cursor(&self) -> Option<isize> {
            use windows_sys::Win32::Foundation::POINT;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetAncestor, GetCursorPos, WindowFromPoint, GA_ROOT,
            };
            unsafe {
                let mut p = POINT { x: 0, y: 0 };
                GetCursorPos(&raw mut p);
                let h = WindowFromPoint(p);
                if h.is_null() {
                    return None;
                }
                let root = GetAncestor(h, GA_ROOT);
                let root = if root.is_null() { h } else { root };
                // ignore the desktop/shell — banishing the desktop is nonsense
                if is_ignorable(root as isize) {
                    None
                } else {
                    Some(root as isize)
                }
            }
        }

        /// Every visible, titled, non-tool top-level window that is mostly HIDDEN behind others —
        /// found by sampling its interior against the live z-order (`WindowFromPoint` resolves to the
        /// root that actually owns each pixel). A window <30% visible is "behind" and gets swept.
        fn sees_occlusion(&self) -> bool {
            // `EnumWindows` walks the z-order back-to-front on Windows, so coverage is computable
            // here — which is the one platform where the declutter sweep has something to say.
            true
        }

        fn occluded(&self) -> Vec<isize> {
            use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT};
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                EnumWindows, GetAncestor, IsIconic, IsWindowVisible, WindowFromPoint, GA_ROOT,
            };
            unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> i32 {
                unsafe {
                    let out = &mut *(lp as *mut Vec<isize>);
                    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                        return 1;
                    }
                    if is_ignorable(hwnd as isize) {
                        return 1;
                    }
                    let Some(r) = window_rect(hwnd as isize) else {
                        return 1;
                    };
                    let (w, h) = (r.2 - r.0, r.3 - r.1);
                    if w < 80 || h < 60 {
                        return 1;
                    }
                    // 4×4 interior grid, inset off the edges (borders/shadows lie about ownership)
                    let mut seen = 0;
                    let mut vis = 0;
                    for gy in 1..=4 {
                        for gx in 1..=4 {
                            let px = r.0 + w * gx / 5;
                            let py = r.1 + h * gy / 5;
                            let top = WindowFromPoint(POINT { x: px, y: py });
                            if top.is_null() {
                                continue;
                            }
                            let root = GetAncestor(top, GA_ROOT);
                            let root = if root.is_null() { top } else { root };
                            seen += 1;
                            if root as isize == hwnd as isize {
                                vis += 1;
                            }
                        }
                    }
                    if seen > 0 && (vis as f32) / (seen as f32) < 0.30 {
                        out.push(hwnd as isize);
                    }
                    1
                }
            }
            let mut out: Vec<isize> = Vec::new();
            unsafe {
                EnumWindows(Some(cb), &raw mut out as isize);
            }
            out
        }

        fn is_window(&self, hwnd: isize) -> bool {
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd as _) != 0 }
        }

        fn is_foreground(&self, hwnd: isize) -> bool {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() as isize == hwnd
            }
        }

        fn restore_if_min(&self, hwnd: isize) -> Result<(), String> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_RESTORE};
            if is_iconic(hwnd) {
                // SAFETY: ShowWindow on a window handle the verbs already resolved.
                unsafe { ShowWindow(hwnd as _, SW_RESTORE) };
            }
            Ok(())
        }

        fn minimize(&self, hwnd: isize) -> Result<(), String> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MINIMIZE};
            // SAFETY: as above — ShowWindow on a resolved handle.
            unsafe { ShowWindow(hwnd as _, SW_MINIMIZE) };
            Ok(())
        }

        /// Free the cursor after banishing `hwnd`. A fullscreen game that `ClipCursor`-confined the
        /// mouse to the screen centre keeps that clip alive even once its window is minimised —
        /// Windows only resets the clip on the next foreground activation, so until the user alt-tabs
        /// (or hits Win) the cursor stays "locked to the centre" with nowhere to go. We do that
        /// handoff immediately: drop the system clip ourselves AND make whoever Windows raised
        /// genuinely foreground — the clip only obeys the foreground thread, so revoking the banished
        /// game's foreground is what makes the release STICK even if it re-clips from its own loop. We
        /// use the STRONG handoff (`force_foreground`: the topmost flip + `AttachThreadInput`) rather
        /// than a bare `SetForegroundWindow` the game can deny — a denied handoff would leave the game
        /// foreground and its per-frame re-clip would win again. Then we clear the clip ONCE MORE a
        /// beat later (off-thread) to catch a last re-clip the game's loop fires before it loses
        /// foreground. No jank, just the alt-tab you shouldn't need.
        fn free_cursor(&self, _hwnd: isize) {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ClipCursor, GetForegroundWindow};
            unsafe { ClipCursor(std::ptr::null()) }; // release the screen-confine the game left behind
                                                     // make whoever Windows raised after the minimise GENUINELY foreground — the clip only obeys the
                                                     // foreground thread, so revoking the game's foreground is what makes the release stick.
            let fg = unsafe { GetForegroundWindow() };
            if !fg.is_null() {
                crate::teleport::force_foreground(fg as isize);
            }
            // a game can fire one more ClipCursor from its render loop before it loses foreground; clear it
            // again a beat later so that last in-flight re-clip can't re-lock the cursor to centre.
            crate::worker::spawn_detached("neuron-wm-unclip", || {
                std::thread::sleep(std::time::Duration::from_millis(40));
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ClipCursor(std::ptr::null()) };
            });
        }

        fn has_topmost(&self) -> bool {
            true
        }

        fn is_topmost(&self, hwnd: isize) -> bool {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                GetWindowLongW, GWL_EXSTYLE, WS_EX_TOPMOST,
            };
            unsafe { (GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST != 0 }
        }

        fn toggle_topmost(&self, hwnd: isize) -> Result<bool, String> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            };
            let was = self.is_topmost(hwnd);
            // SAFETY: SetWindowPos on a resolved handle, with no move and no size change.
            unsafe {
                let after = if was { HWND_NOTOPMOST } else { HWND_TOPMOST };
                SetWindowPos(
                    hwnd as _,
                    after,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            Ok(!was)
        }

        fn has_fullscreen(&self) -> bool {
            true
        }

        fn is_fullscreen(&self, hwnd: isize) -> bool {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, WS_MAXIMIZE};
            // A minimized window keeps its WS_MAXIMIZE style bit — minimising preserves it and
            // `IsIconic` is the distinct state (this file already treats iconic as distinct in
            // `occluded`). Reading the bit alone reports a banished window as fullscreen: the wedge
            // shows lit "windowed" for a minimized window, and the toggle issues SW_RESTORE —
            // un-minimizing a window the user had put away.
            if is_iconic(hwnd) {
                return false;
            }
            // SAFETY: style bits are a plain read off a resolved handle.
            unsafe { (GetWindowLongW(hwnd as _, GWL_STYLE) as u32) & WS_MAXIMIZE != 0 }
        }

        fn toggle_fullscreen(&self, hwnd: isize) -> Result<bool, String> {
            use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MAXIMIZE, SW_RESTORE};
            let was = self.is_fullscreen(hwnd);
            // SAFETY: ShowWindow on a resolved handle; SW_MAXIMIZE/SW_RESTORE are the toggle pair.
            unsafe { ShowWindow(hwnd as _, if was { SW_RESTORE } else { SW_MAXIMIZE }) };
            Ok(!was)
        }

        fn window_rect(&self, hwnd: isize) -> Option<(i32, i32, i32, i32)> {
            window_rect(hwnd)
        }

        /// Warp the cursor to (x, y) and HOLD it there for a breath. A bare `SetCursorPos` loses the
        /// race the user reported: `force_foreground` whispers a `SendInput` move, the OS still has
        /// in-flight physical mouse deltas queued, and the user's own hand keeps moving — all of which
        /// overwrite the cursor the instant after the set, so it snaps back and "continues moving as
        /// if it never teleported". Re-asserting the target on a tight ~90ms settle absorbs that
        /// post-warp motion: the landing wins, then the hand has the cursor back. A held-still mouse
        /// never notices (re-pinning to the same spot is invisible) — the case that already worked is
        /// byte-unchanged.
        fn pin_cursor(&self, x: i32, y: i32) -> Result<(), String> {
            use windows_sys::Win32::Foundation::POINT;
            use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
            // Off the caller's (dispatch) thread so a warp never blocks the worker. Re-assert the landing
            // ONLY until the post-warp burst (queued deltas + the foreground whisper) has DRAINED — i.e. the
            // cursor stays put across two reads — then stop, so a hand that's genuinely moving again gets
            // control back fast (a held-still mouse releases in ~12ms, not a flat 90ms "stick"). Capped so a
            // continuously-moving mouse can't be fought forever; by the cap the landing has still won.
            crate::worker::spawn_detached("neuron-wm-pin-cursor", move || unsafe {
                SetCursorPos(x, y);
                let mut stable = 0;
                for _ in 0..16 {
                    std::thread::sleep(std::time::Duration::from_millis(6));
                    let mut c = POINT { x: 0, y: 0 };
                    GetCursorPos(&raw mut c);
                    if (c.x - x).abs() <= 1 && (c.y - y).abs() <= 1 {
                        stable += 1;
                        if stable >= 2 {
                            break; // landing held twice running — the burst is over, release the cursor
                        }
                    } else {
                        stable = 0;
                        SetCursorPos(x, y); // a delta knocked it off the spot; re-assert the target
                    }
                }
            });
            Ok(())
        }

        fn title_of(&self, hwnd: isize) -> String {
            use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW;
            unsafe {
                let mut buf = [0u16; 128];
                let n = GetWindowTextW(hwnd as _, buf.as_mut_ptr(), buf.len() as i32);
                let title = if n > 0 {
                    String::from_utf16_lossy(&buf[..n as usize])
                } else {
                    String::new()
                };
                let title = title.trim();
                if title.is_empty() || title.chars().count() > 40 {
                    let exe = crate::teleport::exe_stem(hwnd);
                    if exe.is_empty() {
                        "window".into()
                    } else if title.is_empty() {
                        exe
                    } else {
                        // long title: prefer the first chunk before a separator, else the exe
                        title
                            .split([' ', '-', '\u{2014}', '|'])
                            .next()
                            .unwrap_or(&exe)
                            .trim()
                            .to_string()
                    }
                } else {
                    title.to_string()
                }
            }
        }
    }

    // ── private helpers (not part of the seam) ──
    // These stay free module-level fns: `is_ignorable`/`is_iconic` are internal predicates, and
    // `window_rect` is shared by the `WmOs::window_rect` method AND the `occluded` EnumWindows
    // callback (an `extern "system" fn` that has no `&self` to dispatch through), so its GetWindowRect
    // body lives here once, called verbatim from both.

    /// Windows we must never act on: ours, the shell, the desktop, untitled tool surfaces.
    fn is_ignorable(hwnd: isize) -> bool {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, GWL_EXSTYLE,
            WS_EX_TOOLWINDOW,
        };
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd as _, &raw mut pid);
            if pid == GetCurrentProcessId() {
                return true; // never our own overlay / tiles / palette
            }
            if GetWindowTextLengthW(hwnd as _) == 0 {
                return true;
            }
            (GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32) & WS_EX_TOOLWINDOW != 0
        }
    }

    fn is_iconic(hwnd: isize) -> bool {
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd as _) != 0 }
    }

    fn window_rect(hwnd: isize) -> Option<(i32, i32, i32, i32)> {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd as _, &raw mut r) == 0 {
                None
            } else {
                Some((r.left, r.top, r.right, r.bottom))
            }
        }
    }
}

mod stub {
    // ALWAYS compiled (NOT cfg-gated) — this is the crux of the seam. On Windows `Null` is never the
    // live backend, but the compiler still type-checks `impl WmOs for Null` against the SAME trait
    // the verbs call, so any drift between a verb's needs and the seam breaks the Windows build at
    // once instead of only off-Windows. The no-op bodies touch no platform API, so always compiling
    // them is free. `#![allow(dead_code)]`: on Windows nothing constructs `Null`, so its struct (and
    // its trait methods, which are reachable only through that unused type) would otherwise warn.
    #![allow(dead_code)]
    use super::{TerminateOutcome, WmOs};

    /// The honest no-op backend (zero-sized). Off-Windows there is no window system here yet: every
    /// read finds nothing and every act is a no-op, so the portable verbs fall through to their
    /// honest "no window" / "windows-only" paths. The handle stays an opaque `isize` — these never
    /// produce a real one, so callers only ever see the empty/None/Err answers.
    pub struct Null;

    impl WmOs for Null {
        fn matches(&self, _needle: &str) -> Vec<(isize, String)> {
            Vec::new()
        }
        fn shell_open(&self, _name: &str) -> bool {
            false
        }
        fn cursor(&self) -> Option<(i32, i32)> {
            None
        }
        fn focus(&self, _hwnd: isize) -> Result<(), String> {
            Ok(())
        }
        fn summon_to(&self, _hwnd: isize, _to: (i32, i32)) -> Result<(), String> {
            Ok(())
        }
        fn exe_stem(&self, _hwnd: isize) -> String {
            String::new()
        }
        fn pid_of(&self, _hwnd: isize) -> u32 {
            0
        }
        fn current_pid(&self) -> u32 {
            // Belt-and-suspenders: off-Windows `kill` returns early at `pid == 0` (since `pid_of`
            // here is always 0), so the `pid == current_pid()` self-guard is never actually reached
            // in the stub. We still hand back a nonzero, never-matched sentinel — it just must never
            // equal 0 (which would mean "no process") in case that early-out ever changes.
            u32::MAX
        }
        fn terminate(&self, _pid: u32) -> TerminateOutcome {
            Err(())
        }
        fn is_session_critical(&self, stem: &str) -> Option<String> {
            // The honest no-op backend refuses everything, so the one answer it gives here is "yes,
            // that would be critical" — a backend that cannot see the session should not authorise a
            // kill on a guess.
            let _ = stem;
            Some("this platform cannot tell what is session-critical".to_string())
        }
        fn focused(&self) -> Option<isize> {
            None
        }
        fn under_cursor(&self) -> Option<isize> {
            None
        }
        fn occluded(&self) -> Vec<isize> {
            Vec::new()
        }
        fn is_window(&self, _hwnd: isize) -> bool {
            false
        }
        fn is_foreground(&self, _hwnd: isize) -> bool {
            false
        }
        fn restore_if_min(&self, _hwnd: isize) -> Result<(), String> {
            Ok(())
        }
        fn minimize(&self, _hwnd: isize) -> Result<(), String> {
            Ok(())
        }
        fn free_cursor(&self, _hwnd: isize) {}
        fn sees_occlusion(&self) -> bool {
            false
        }
        fn has_topmost(&self) -> bool {
            false
        }
        fn is_topmost(&self, _hwnd: isize) -> bool {
            false
        }
        fn toggle_topmost(&self, _hwnd: isize) -> Result<bool, String> {
            Ok(false)
        }
        fn has_fullscreen(&self) -> bool {
            false
        }
        fn is_fullscreen(&self, _hwnd: isize) -> bool {
            false
        }
        fn toggle_fullscreen(&self, _hwnd: isize) -> Result<bool, String> {
            Ok(false)
        }
        fn window_rect(&self, _hwnd: isize) -> Option<(i32, i32, i32, i32)> {
            None
        }
        fn pin_cursor(&self, _x: i32, _y: i32) -> Result<(), String> {
            Ok(())
        }
        fn title_of(&self, _hwnd: isize) -> String {
            "window".into()
        }
    }
}
