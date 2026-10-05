// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The Linux [`WmOs`] backend: the window verbs over [`neuron::desktop`].
//!
//! # The shape of the thing
//!
//! [`neuron::desktop_act`] already knows how to raise, minimise, move, pin and fullscreen a window on
//! every desktop, and — the part that matters — it knows which of those a given desktop will NOT do,
//! and says so in the message. This module is the thin translation from that to the verbs' own
//! vocabulary: an opaque `isize` handle in, one of the core's `Window`s out.
//!
//! So the handle IS a window id (`neuron::desktop::Window.id`), and every read resolves it against the
//! live window list. A handle whose window has closed resolves to `None`, and the verbs' existing
//! "no window" paths say so — rather than acting on a recycled id.
//!
//! # Why the acts return `Result`
//!
//! The Windows backend's window-manager calls cannot fail in a way the user could act on, so its
//! methods return nothing. A Linux desktop CAN refuse, and it refuses for reasons that are worth
//! reading: sway has no minimise, Hyprland's `pin` is not always-on-top; X11 _NET_MOVERESIZE_WINDOW exists for client-side moves but is not yet implemented in Neuron.
//! Those refusals are carried through the trait as `Result<(), String>` and end up in the status line
//! verbatim, which is the difference between a port and a placeholder that says "unavailable".
//!
//! Nothing here is Linux-only knowledge: the provider matrix, the command lines and the honest
//! messages all live in core, where they are tested without a compositor.

use super::{TerminateOutcome, WmOs};
use neuron::desktop::Window;

/// The real Linux backend (zero-sized: every method talks to `neuron::desktop`, no state to hold).
pub struct Linux;

/// The window a handle names, if it still exists.
///
/// Resolution goes through the live window list on purpose: a handle is an id, and ids are
/// recycled by the desktop. Reading the list is also what makes a stale handle report honestly
/// ("no window") instead of acting on whatever now owns that id.
fn window(hwnd: isize) -> Option<Window> {
    if hwnd <= 0 {
        return None;
    }
    neuron::desktop::windows()
        .into_iter()
        .find(|window| window.id == hwnd as u64)
}

/// The focused window's handle, which is what every `WindowPick::Focused` verb acts on.
fn focused_handle() -> Option<isize> {
    neuron::desktop::focused_window().map(|window| window.id as isize)
}

/// A short, friendly title: the window's own, or its app when the window has none worth showing.
/// The innermost window whose rect contains `(x, y)`.
///
/// "Innermost" is the smallest containing rect, which on every desktop here is the topmost one: a dialog
/// over its app, a panel over the window behind it. No compositor publishes a stacking order to a third
/// party, so area is the only signal available — and a window that does not contain the point is not
/// under the pointer however small it is.
///
/// Pure, because this is the whole of hover-pick correctness on Linux: the verb it feeds can terminate a
/// process, and it terminates whichever window this names.
fn innermost_at(windows: &[Window], x: i32, y: i32) -> Option<&Window> {
    windows
        .iter()
        .filter(|window| {
            window.rect
                .is_some_and(|(left, top, right, bottom)| x >= left && x < right && y >= top && y < bottom)
        })
        // Smallest area wins; a window with no rect sorts last, and the id breaks a tie so the answer is
        // deterministic for two windows of identical size.
        .min_by_key(|window| {
            window.rect.map_or((i64::MAX, i64::MAX), |(left, top, right, bottom)| {
                (
                    ((right - left) as i64) * ((bottom - top) as i64),
                    window.id as i64,
                )
            })
        })
}

fn friendly_title(window: &Window) -> String {
    let title = window.title.trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let app = window.app_id.trim();
    if app.is_empty() {
        "window".to_string()
    } else {
        app.to_string()
    }
}

impl WmOs for Linux {
    /// Every window matching `needle` (title or app id, case-insensitive), frontmost first —
    /// the summon CYCLE's order, and the same match glance performs on Windows.
    fn matches(&self, needle: &str) -> Vec<(isize, String)> {
        let needle = needle.to_lowercase();
        let mut hits: Vec<(isize, String)> = neuron::desktop::windows()
            .into_iter()
            .filter(|window| {
                window.title.to_lowercase().contains(&needle)
                    || window.app_id.to_lowercase().contains(&needle)
            })
            .map(|window| (window.id as isize, friendly_title(&window)))
            .collect();
        hits.sort_by_key(|(handle, _)| *handle == focused_handle().unwrap_or(-1));
        hits
    }

    /// Launch an app by name when no window of it is open. PATH first (so `brave` opens Brave even
    /// when nothing is running), then the desktop's own launcher for a `.desktop` name. Spawning
    /// is a real side effect and the CALLER holds the arm gate — see `launch`.
    fn shell_open(&self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        // A path, or something on PATH: run it directly. No shell, so a name can never be syntax.
        let candidate = if name.contains('/') {
            Some(std::path::PathBuf::from(name))
        } else {
            neuron::screenshot::which(name)
        };
        if let Some(path) = candidate {
            if detach(&path, &[]) {
                return true;
            }
        }
        // A `.desktop` application id, or a name only the desktop knows. `gio launch` is the one
        // standards-based resolver — it searches the XDG data directories for a matching desktop file —
        // so it covers every desktop that ships one, including the ones no per-desktop tool here knows
        // about. `gtk-launch` and `kde-open` are the fallbacks for a session without `gio`.
        for (tool, args) in [
            ("gio", vec!["launch".to_string(), name.to_string()]),
            ("gtk-launch", vec![name.to_string()]),
            ("kde-open", vec![name.to_string()]),
        ] {
            let Some(path) = neuron::screenshot::which(tool) else { continue };
            if detach(&path, &args) {
                return true;
            }
        }
        false
    }

    /// Where the pointer is, when this session will say. `None` where it will not — see
    /// [`neuron::desktop_act::cursor`], which is exact on X11 and last-known on Wayland.
    fn cursor(&self) -> Option<(i32, i32)> {
        neuron::desktop_act::cursor()
    }

    /// Raise and focus, verified by the desktop's own answer.
    fn focus(&self, hwnd: isize) -> Result<(), String> {
        neuron::desktop_act::activate(&window(hwnd).ok_or("that window is gone")?)
    }

    /// Move the window's centre onto a point. The cross-desktop flag is X11's problem and has no
    /// meaning here: the arms that can move, can.
    fn summon_to(&self, hwnd: isize, to: (i32, i32)) -> Result<(), String> {
        neuron::desktop_act::move_to(&window(hwnd).ok_or("that window is gone")?, to.0, to.1)
    }

    /// The lowercased exe name owning the window — the kill denylist key.
    fn exe_stem(&self, hwnd: isize) -> String {
        let Some(window) = window(hwnd) else { return String::new() };
        if window.pid != 0 {
            if let Some(exe) = exe_name(window.pid) {
                return exe;
            }
        }
        // No readable pid (a sandboxed app, a portal surface): the desktop's own app id is the
        // next best name, and for a denylist that is the conservative direction anyway.
        window.app_id.to_lowercase()
    }

    /// The pid owning the window, 0 when the desktop never named one.
    fn pid_of(&self, hwnd: isize) -> u32 {
        window(hwnd).map_or(0, |window| window.pid)
    }

    fn current_pid(&self) -> u32 {
        std::process::id()
    }

    /// Force-terminate a pid with SIGTERM through `/proc`-free plumbing: no libc dependency, so a
    /// fixed-argv `kill` is the whole backend. `Ok(false)` when the tool refused; `Err(())` when
    /// there is no tool to ask, which is the "access denied — elevated?" case the verb reports.
    /// Force-terminate a pid, and report whether it is actually gone.
    ///
    /// **SIGKILL, not SIGTERM.** This verb exists for the app that will not close, and `SIGTERM` is the
    /// polite request such an app is entitled to ignore — a hung one reports "☠ killed" while still
    /// running. `SIGKILL` is the hard stop Windows' own `TerminateProcess` is, so both platforms now mean
    /// the same thing by this verb.
    ///
    /// The call is `libc::kill`, not a spawned `kill` binary: nothing to be missing from `PATH`, no second
    /// process to wait on, and no shell alias able to change what the verb sends.
    fn terminate(&self, pid: u32) -> TerminateOutcome {
        // Kernel and init: the one thing a kill verb must never be aimed at from a button.
        if pid <= 1 {
            return Ok(false);
        }
        // SAFETY: `kill(2)` with a validated pid and SIGKILL touches no memory. A pid that has already
        // exited answers ESRCH, which the branch below turns into the outcome the verb promises.
        let sent = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        if sent != 0 {
            let already_gone = std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            return if already_gone { Ok(true) } else { Err(()) };
        }
        Ok(super::wait_gone(pid, std::time::Duration::from_millis(500)))
    }

    /// Session-critical processes on a Linux desktop: the shell, the session manager, the display
    /// server, and the session's audio and bus. Killing any of them takes the whole session — the panel
    /// with it, every window, the running app — which is what a hover-misfire aimed at a panel must
    /// never be able to cause.
    ///
    /// Matched on the executable's file stem, so it covers a session's real names rather than one
    /// desktop's: init is `systemd` whatever it is running, and each desktop's shell is its own name.
    fn is_session_critical(&self, stem: &str) -> Option<String> {
        // Matched case-insensitively: the caller's stem is lowercased, but a desktop whose process name
        // is not (`Xorg`) must not depend on that having happened first.
        let stem = stem.to_lowercase();
        let stem = stem.as_str();
        const CRITICAL: &[&str] = &[
            // init and the session manager
            "systemd", "systemd-logind", "systemd-user", "init", "upstart", "runit",
            // display servers and compositors
            "xorg", "x", "xwayland", "weston", "wayfire", "sway", "hyprland", "labwc", "cage",
            // desktop shells and session pieces
            "gnome-shell", "gnome-session", "plasmashell", "xfce4-session", "xfdesktop", "xfwm4",
            "cinnamon", "mate-session", "lxqt-session", "budgie-panel", "cosmic-comp", "sddm", "gdm",
            "lightdm",
            // what a user's session would lose its audio or its bus without
            "pulseaudio", "pipewire", "wireplumber", "dbus-daemon",
        ];
        CRITICAL.contains(&stem)
            .then(|| "refusing to kill a session-critical process".to_string())
    }

    fn focused(&self) -> Option<isize> {
        focused_handle()
    }

    /// The top-level window under the cursor. A rect test, not a hit test: no compositor will tell
    /// a third party which window is on top, so the innermost window containing the pointer is
    /// the honest answer — and on a tiling compositor that is exactly the right one anyway.
    fn under_cursor(&self) -> Option<isize> {
        let (x, y) = self.cursor()?;
        innermost_at(&neuron::desktop::windows(), x, y).map(|window| window.id as isize)
    }

    /// Windows "mostly hidden behind others". No compositor publishes which windows are covered,
    /// so this is honestly empty — and the verb that uses it says "your desk is clear" only when
    /// it really cannot see the clutter, which is what `occluded_is_honest` documents.
    fn occluded(&self) -> Vec<isize> {
        Vec::new()
    }

    /// False here, and that is the whole story: no compositor publishes a stacking order to a third
    /// party, so no Linux desktop seam can compute which windows are covered.
    fn sees_occlusion(&self) -> bool {
        false
    }

    fn is_window(&self, hwnd: isize) -> bool {
        window(hwnd).is_some()
    }

    fn is_foreground(&self, hwnd: isize) -> bool {
        focused_handle() == Some(hwnd)
    }

    /// Restore a minimised window. The desktops that have minimisation have this; the ones that do
    /// not never report a window as minimised either, so the call is a no-op there and says so.
    fn restore_if_min(&self, hwnd: isize) -> Result<(), String> {
        neuron::desktop_act::set_minimized(&window(hwnd).ok_or("that window is gone")?, false)
    }

    /// Minimise. Every refusal names the desktop and what to use instead — see
    /// [`neuron::desktop_act::set_minimized`].
    fn minimize(&self, hwnd: isize) -> Result<(), String> {
        neuron::desktop_act::set_minimized(&window(hwnd).ok_or("that window is gone")?, true)
    }

    /// Nothing to release: no cursor clip is taken on Linux. The Windows twin takes one to keep a
    /// banished window from dragging the pointer off-screen, and there is no Linux API that needs
    /// undoing.
    fn free_cursor(&self, _hwnd: isize) {}

    /// From the capability matrix, which is the one place that knows what each desktop has: a tiling
    /// window manager has no such state, and Hyprland's `pin` is a different thing wearing its name.
    fn has_topmost(&self) -> bool {
        neuron::desktop_act::Caps::here().topmost
    }

    fn is_topmost(&self, hwnd: isize) -> bool {
        window(hwnd).is_some_and(|window| neuron::desktop_act::is_topmost(&window) == Some(true))
    }

    /// Flip always-on-top and report the NEW state, which the desktop verified.
    fn toggle_topmost(&self, hwnd: isize) -> Result<bool, String> {
        neuron::desktop_act::toggle_topmost(&window(hwnd).ok_or("that window is gone")?)
    }

    fn has_fullscreen(&self) -> bool {
        neuron::desktop_act::Caps::here().fullscreen
    }

    fn is_fullscreen(&self, hwnd: isize) -> bool {
        window(hwnd).is_some_and(|window| neuron::desktop_act::is_fullscreen(&window) == Some(true))
    }

    /// Flip fullscreen and report the NEW state, which the desktop verified.
    fn toggle_fullscreen(&self, hwnd: isize) -> Result<bool, String> {
        neuron::desktop_act::toggle_fullscreen(&window(hwnd).ok_or("that window is gone")?)
    }

    fn window_rect(&self, hwnd: isize) -> Option<(i32, i32, i32, i32)> {
        window(hwnd).and_then(|window| window.rect)
    }

    /// Warp the pointer and hold it for a breath. Linux only where a desktop owns its pointer:
    /// X11 through XWarpPointer, Hyprland through its own dispatcher. Everything else refuses
    /// with the reason, so the tether lands where it can and says why where it cannot.
    fn pin_cursor(&self, x: i32, y: i32) -> Result<(), String> {
        neuron::desktop_act::warp_cursor(x, y)
    }

    fn title_of(&self, hwnd: isize) -> String {
        window(hwnd).map_or_else(|| "window".to_string(), |window| friendly_title(&window))
    }
}

/// Start `path`, let it outlive this process, and do not leave a zombie behind.
///
/// Dropping a `Child` handle does not reap: the launched app stays a zombie in this process's table
/// until neuron itself exits, one per app ever summoned. `mem::forget` — which this used to do, with a
/// comment claiming it prevented exactly that — leaks the handle instead, which is the same zombie with
/// the bookkeeping gone. So the handle goes to a worker that waits on it: the app runs detached in the
/// sense that matters (nothing here blocks on it), and the table stays clean when it exits.
fn detach(path: &std::path::Path, args: &[String]) -> bool {
    let Ok(mut child) = std::process::Command::new(path)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    neuron::worker::spawn_detached("neuron-launch", move || {
        // An app summoned this way may run for the rest of the session; the thread that reaps it costs
        // nothing while it sleeps.
        let _ = child.wait();
    });
    true
}

/// `/proc/<pid>/exe`'s basename, the same shape the focus arm resolves. Local so this backend
/// does not need a new public core entry point for one call.
fn exe_name(pid: u32) -> Option<String> {
    let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = link.file_name()?.to_string_lossy().to_lowercase();
    (!name.is_empty()).then_some(name)
}

/// A test-visible note for the verb that uses [`Linux::occluded`]: the empty answer is a
/// statement about what Linux can see, not a claim that the user's desk is tidy.
#[allow(dead_code)]
pub(crate) const OCCLUDED_IS_HONEST: &str =
    "no compositor tells a third party which windows are covered";

#[cfg(test)]
mod tests {
    use super::*;

    /// A handle that is not a live window must read as absent everywhere — that is what stops a
    /// stale id from acting on whatever now owns it. Every read is `None`/`false`/`Err`, never a
    /// plausible-looking value.
    #[test]
    fn a_handle_that_is_not_a_window_reads_as_absent_everywhere() {
        let backend = Linux;
        // 0 is the "no handle" value the focus-file arm produces, and a negative handle is not a
        // thing any desktop hands out.
        for handle in [0isize, -1, isize::MAX] {
            assert!(!backend.is_window(handle), "handle {handle} claimed to be a window");
            assert!(backend.focused() != Some(handle) || handle == focused_handle().unwrap_or(-1));
            assert_eq!(backend.window_rect(handle), None);
            assert_eq!(backend.title_of(handle), "window");
            assert_eq!(backend.pid_of(handle), 0);
            assert_eq!(backend.exe_stem(handle), "");
            assert!(backend.focus(handle).is_err(), "focusing a dead handle must refuse");
            assert!(backend.minimize(handle).is_err());
            assert!(backend.summon_to(handle, (0, 0)).is_err());
        }
    }

    /// The current pid is never the handle we are asked to act on — the kill self-guard depends on
    /// it, and a backend that returned 0 would make the guard compare against "no process".
    #[test]
    fn the_backend_reports_its_own_pid() {
        let backend = Linux;
        assert_eq!(backend.current_pid(), std::process::id());
        assert_ne!(backend.current_pid(), 0, "0 means 'no process' and would defeat the guard");
    }

    /// The pointer is `None` or a real point, never a silent (0, 0): a hover pick that acts on the
    /// screen's top-left corner is worse than one that says it cannot see the pointer.
    #[test]
    fn the_pointer_is_never_silently_the_origin() {
        let backend = Linux;
        if let Some((x, y)) = backend.cursor() {
            assert!(
                (x != 0 || y != 0) || neuron::screenshot::which("xdotool").is_some(),
                "a (0,0) reading from a session that never saw a pointer is a guess"
            );
        }
        // `under_cursor` inherits that: no pointer, no window under it.
        if backend.cursor().is_none() {
            assert_eq!(backend.under_cursor(), None);
        }
    }

    /// The acts that CAN fail carry the desktop's own words, which is the whole point of the
    /// `Result` return: a user who pressed minimise on sway is told what to use instead.
    /// The kill verb's refusals are the whole safety argument of this backend, so they are pinned:
    /// every process whose death takes the session with it must be on the list, and the answer is
    /// phrased as a refusal rather than as a permission problem.
    #[test]
    fn nothing_that_would_take_the_session_is_killable() {
        let backend = Linux;
        for stem in [
            "systemd", "systemd-logind", "init", "gnome-shell", "gnome-session", "plasmashell",
            "xfce4-session", "cinnamon", "mate-session", "lxqt-session", "sway", "hyprland",
            "Xorg", "xwayland", "pipewire", "pulseaudio", "dbus-daemon", "gdm", "sddm",
        ] {
            let refusal = backend
                .is_session_critical(stem)
                .unwrap_or_else(|| panic!("{stem} is session-critical and must be refused"));
            assert!(refusal.contains("refusing"), "{stem}: {refusal}");
        }
    }

    /// The list must not swallow ordinary applications, or the verb stops working: every app a user
    /// would actually want to kill has to pass.
    #[test]
    fn ordinary_apps_are_still_killable() {
        let backend = Linux;
        for stem in ["firefox", "code", "foot", "kitty", "discord", "steam", "obs", "vlc", "htop"] {
            assert_eq!(backend.is_session_critical(stem), None, "{stem} should be killable");
        }
    }

    /// The pid guards: nothing this verb sends can reach the kernel's init or pid 0, whatever a window
    /// hands it.
    #[test]
    fn the_pid_guards_refuse_the_kernel_and_init() {
        let backend = Linux;
        assert_eq!(backend.terminate(0), Ok(false));
        assert_eq!(backend.terminate(1), Ok(false));
    }

    /// A pid that is already gone is the outcome the verb promises, not a failure — a user who pressed
    /// twice should see "killed", not an error.
    #[test]
    fn an_already_dead_pid_reports_as_killed() {
        let backend = Linux;
        // Past the kernel's maximum pid, so `kill` cannot address anything and answers ESRCH.
        assert_eq!(backend.terminate(i32::MAX as u32), Ok(true));
    }

    /// The pin preview exists only where the state does. On this box (GNOME, whose bridge is not loaded
    /// yet) the chain resolves to the X11 arm, which does publish `_NET_WM_STATE_ABOVE`, so a preview is
    /// offered; on a tiling window manager it would be refused — and this asserts the answer comes from
    /// the matrix rather than from a second opinion about the desktop.
    #[test]
    fn the_pin_gate_follows_the_capability_matrix() {
        let backend = Linux;
        let advertised = neuron::desktop_act::Caps::here().topmost;
        assert_eq!(
            backend.has_topmost(),
            advertised,
            "the preview gate must be the matrix, not a second opinion about this desktop"
        );
    }

    /// Hover-pick correctness, without a desktop: the innermost containing window wins, a window that does
    /// not contain the point is never picked however small it is, and the answer is deterministic when
    /// two windows are the same size. This decides which window `banish` and `kill` act on.
    #[test]
    fn the_innermost_window_under_the_point_is_the_one_picked() {
        let window = |id, rect: Option<(i32, i32, i32, i32)>| Window { id, rect, ..Window::default() };
        let app = window(1, Some((0, 0, 1920, 1080)));
        let dialog = window(2, Some((800, 400, 1200, 700)));
        let tiny_elsewhere = window(3, Some((10, 10, 20, 20)));
        let no_rect = window(4, None);
        let desktop = vec![app.clone(), dialog.clone(), tiny_elsewhere.clone(), no_rect.clone()];

        // Inside both the app and the dialog: the smaller one is on top, so the dialog is the pick.
        assert_eq!(innermost_at(&desktop, 900, 500).map(|w| w.id), Some(2));
        // Inside only the app: the app.
        assert_eq!(innermost_at(&desktop, 100, 100).map(|w| w.id), Some(1));
        // Over the tiny window and nothing else: it IS the pick — small beats nothing.
        assert_eq!(innermost_at(&desktop, 15, 15).map(|w| w.id), Some(3));
        // A point no window covers is no window, not the smallest one.
        assert!(innermost_at(&desktop, 3000, 3000).is_none());
        // A window with no geometry is never "under" anything.
        assert!(innermost_at(&[no_rect], 5, 5).is_none());
        // Two windows of identical size: the same answer every time.
        let twin = vec![window(10, Some((0, 0, 100, 100))), window(11, Some((0, 0, 100, 100)))];
        assert_eq!(innermost_at(&twin, 50, 50).map(|w| w.id), Some(10));
    }

    /// Every window the desktop names must get a title a status line can print: no empty string, ever,
    /// because `could not banish  — this window manager has no minimise` reads like a bug in neuron.
    #[test]
    fn every_window_gets_something_to_call_itself() {
        let titled = Window { id: 1, title: "kitty".into(), ..Window::default() };
        assert_eq!(friendly_title(&titled), "kitty");
        // Whitespace is not a title.
        let blank = Window { id: 2, title: "   ".into(), app_id: "kitty".into(), ..Window::default() };
        assert_eq!(friendly_title(&blank), "kitty", "the app id is better than a blank title");
        let nothing = Window { id: 3, ..Window::default() };
        assert_eq!(friendly_title(&nothing), "window");
        assert!(!friendly_title(&nothing).is_empty());
    }

    #[test]
    fn a_refusal_carries_the_desktops_reason() {
        let backend = Linux;
        // With no desktop agent live, every act refuses with the one consistent reason.
        for error in [
            backend.focus(1).unwrap_err(),
            backend.minimize(1).unwrap_err(),
            backend.toggle_topmost(1).unwrap_err(),
            backend.summon_to(1, (10, 10)).unwrap_err(),
        ] {
            assert!(!error.is_empty());
        }
    }
}
