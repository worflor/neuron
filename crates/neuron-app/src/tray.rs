// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The system tray — the 90% surface. A resident `TrayIcon` whose menu reads as neuron's state:
//! a status line, then profile, lighting, brightness and DPI each labelled with what they are now,
//! HyperShift, the write gate, and the way out. The rows keep one order whatever is plugged in, so
//! the menu is learnable; a row with nothing to act on stays in place, disabled, saying why. The
//! global hotkeys are shown beside the rows they trigger. Events arrive on tray-icon's and
//! global-hotkey's static channels; we drain them from the Slint event loop via a `Timer`.
//!
//! `sync` rebuilds the menu whenever the state it shows changes. Hotkeys are registered once and
//! survive every rebuild (their ids live in a separate map).

#[cfg(any(windows, target_os = "linux"))]
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager};
#[cfg(any(windows, target_os = "linux"))]
use std::cell::{Cell, RefCell};
#[cfg(any(windows, target_os = "linux"))]
use std::sync::mpsc::{self, Receiver};
#[cfg(any(windows, target_os = "linux"))]
use std::collections::HashMap;
#[cfg(any(windows, target_os = "linux"))]
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
#[cfg(any(windows, target_os = "linux"))]
use tray_icon::{TrayIcon, TrayIconBuilder, TrayIconEvent};

/// A decoded action the tray/hotkey raised, handed to the glue to execute on the UI thread.
#[derive(Clone, Debug)]
pub enum TrayAction {
    Open,
    Quit,
    GotoSettings,
    ToggleHyperShift,
    ToggleWritesPaused,
    ApplyProfile(String),
    SetEffect(String),
    SetBrightness(f32),
    SetDpi(f32),
    ReportBug,
    /// Download the offered release if needed, install it and restart.
    UpdateInstall,
    /// Open the window on the update's notes.
    UpdateNotes,
    /// Restart into the version just installed.
    UpdateRestart,
}

#[cfg(any(windows, target_os = "linux"))]
enum QueuedEvent {
    Menu(MenuEvent),
    Icon,
    Hotkey(GlobalHotKeyEvent),
    /// Straight from the evdev chord watcher (Wayland, where the X11 hotkey
    /// manager cannot register): no OS hotkey id exists, just the action.
    #[cfg(target_os = "linux")]
    Action(TrayAction),
}

#[cfg(any(windows, target_os = "linux"))]
thread_local! {
    static EVENT_WAKE: RefCell<Option<Box<dyn Fn()>>> = RefCell::new(None);
}

#[cfg(any(windows, target_os = "linux"))]
fn wake_event_loop() {
    let _ = slint::invoke_from_event_loop(|| {
        EVENT_WAKE.with(|slot| {
            if let Some(wake) = slot.borrow().as_ref() {
                wake();
            }
        });
    });
}

/// The tray menu state, compared before applying refreshes so unchanged values stay untouched.
#[derive(Clone, PartialEq, Default)]
pub struct TraySnapshot {
    pub profiles: Vec<String>,
    pub effects: Vec<String>,
    pub active: String,
    /// the effect the device is running, by index into `effects`
    pub effect: Option<usize>,
    pub paused: bool,
    pub armed: bool,
    pub hyper: bool,
    /// the selected device and its brightness (percent), when it has lighting
    pub light: Option<(String, i32)>,
    /// the selected device, its DPI and its stages, when it has DPI
    pub dpi: Option<(String, i32, Vec<i32>)>,
    /// the updater's phase, the version it concerns, and download progress in tenths
    pub update: Option<(String, String, u8)>,
}

/// The tray's update line for the updater's `phase`, and what clicking it does (`None`: a status
/// line, not a button).
pub(crate) fn update_line(phase: &str, version: &str, tenths: u8) -> Option<(String, Option<TrayAction>)> {
    Some(match phase {
        "available" | "ready" => (format!("Install v{version} and restart"), Some(TrayAction::UpdateInstall)),
        "downloading" => (format!("Downloading v{version} · {}%", u32::from(tenths) * 10), None),
        "installing" => (format!("Installing v{version}…"), None),
        "installed" => (format!("Restart to finish v{version}"), Some(TrayAction::UpdateRestart)),
        "error" => (format!("Update to v{version} stopped · try again"), Some(TrayAction::UpdateInstall)),
        "updated" => (format!("Updated to v{version} · what's new"), Some(TrayAction::UpdateNotes)),
        "rolled-back" => (format!("v{version} rolled back · details"), Some(TrayAction::UpdateNotes)),
        _ => return None,
    })
}


/// Other platforms have no tray backend yet.
#[cfg(not(any(windows, target_os = "linux")))]
pub struct Tray;

#[cfg(not(any(windows, target_os = "linux")))]
impl Tray {
    pub fn build(
        _profiles: &[String],
        _effects: &[String],
        _active: &str,
        _paused: bool,
        _hyper: bool,
    ) -> anyhow::Result<Self> {
        Ok(Tray)
    }

    pub fn sync(&self, _snap: &TraySnapshot, _force: bool) {}
    pub fn install_wake(&self, _wake: impl Fn() + 'static) {}
    pub fn uninstall_wake(&self) {}

    pub fn poll(&self) -> Vec<TrayAction> {
        Vec::new()
    }
}

/// The resident tray. Holds the icon + the hotkey manager alive for the process lifetime.
#[cfg(any(windows, target_os = "linux"))]
pub struct Tray {
    icon: TrayIcon,
    _hotkeys: Option<GlobalHotKeyManager>,
    /// "hk:{id}" -> action — registered ONCE; never dropped by a menu rebuild.
    hotkey_map: HashMap<String, TrayAction>,
    /// menu-item id -> action — replaced wholesale on every rebuild.
    menu_map: RefCell<HashMap<String, TrayAction>>,
    /// what the current menu shows (the diff key for `sync`).
    snapshot: RefCell<TraySnapshot>,
    events: RefCell<Option<Receiver<QueuedEvent>>>,
    /// The event channel's sender, handed to `install_wake` (and the chord watcher at build).
    channel: RefCell<Option<mpsc::SyncSender<QueuedEvent>>>,
    menu_clicked: Cell<bool>,
    /// The Wayland chord-watcher's stop flag (None = the OS hotkey manager is live).
    #[cfg(target_os = "linux")]
    watcher_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[cfg(any(windows, target_os = "linux"))]
impl Tray {
    /// Build the tray with the given snapshot of profiles/effects/active/gates.
    pub fn build(
        profiles: &[String],
        effects: &[String],
        active: &str,
        paused: bool,
        hyper: bool,
    ) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        gtk::init()?;

        let snap = TraySnapshot {
            profiles: profiles.to_vec(),
            effects: effects.to_vec(),
            active: active.to_string(),
            paused,
            hyper,
            ..TraySnapshot::default()
        };
        let (menu, map) = build_menu(&snap);

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Neuron: anti-Synapse")
            .with_icon(load_icon()?)
            .build()?;

        // global hotkeys are best-effort: register a couple of muscle-memory shortcuts.
        let mut hotkey_map = HashMap::new();
        let hotkeys = register_hotkeys(&mut hotkey_map);

        // One event channel shared by every producer (menu, icon, OS hotkeys, chord watcher).
        let (tx, rx) = mpsc::sync_channel(64);
        // On Wayland the X11 hotkey manager cannot bind, so the chords are watched through the resident
        // input pump instead: it already reads every keyboard for dispatch, so the same chords it sees
        // drive the tray. Same actions, same channel, no new OS surface and — the point — no second grab.
        //
        // What the user gets when NEITHER path can bind is said out loud, because the alternative is a
        // tray whose three advertised chords do nothing with no explanation anywhere.
        #[cfg(target_os = "linux")]
        let watcher_stop = if hotkeys.is_none() {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            spawn_evdev_hotkeys(tx.clone(), stop.clone());
            Some(stop)
        } else {
            None
        };

        #[cfg(target_os = "linux")]
        if hotkeys.is_none() && tray_action_label(&hotkey_map).is_none() {
            // The session is asked, not asserted: on an X11 session this is a grabbed chord or an
            // X hiccup (retryable, transient), and telling that user "this session is Wayland" is a
            // lie with a wrong remedy attached. Only a non-X11 session gets the Wayland sentence —
            // stated as "not X11" rather than an enumeration, so the next Wayland desktop needs no
            // update here.
            let wayland = !matches!(
                neuron::desktop::Session::detect(),
                neuron::desktop::Session::X11
            );
            if wayland {
                eprintln!(
                    "[neuron] no tray hotkeys are bound (Ctrl+Alt+H/P/N do nothing) — this session is \
                     Wayland, so the chords need a compositor keybinding or an X session; the tray MENU works"
                );
            } else {
                eprintln!(
                    "[neuron] no tray hotkeys are bound (Ctrl+Alt+H/P/N do nothing) — the chords may be \
                     grabbed by another app; the tray MENU works"
                );
            }
        }

        Ok(Tray {
            icon,
            _hotkeys: hotkeys,
            hotkey_map,
            menu_map: RefCell::new(map),
            snapshot: RefCell::new(snap),
            events: RefCell::new(Some(rx)),
            channel: RefCell::new(Some(tx)),
            menu_clicked: Cell::new(false),
            #[cfg(target_os = "linux")]
            watcher_stop,
        })
    }

    /// Forward tray and hotkey events to the UI loop as they arrive, so resident status polling
    /// can run slowly without delaying the controls people use from the tray.
    pub fn install_wake(&self, wake: impl Fn() + 'static) {
        EVENT_WAKE.with(|slot| *slot.borrow_mut() = Some(Box::new(wake)));
        // The channel was created in `build` (shared with the Wayland chord watcher); clone the
        // sender for the OS-side handlers this wires up.
        let Some(tx) = self.channel.borrow_mut().take() else { return }; // install_wake runs once
        let menu_tx = tx.clone();
        MenuEvent::set_event_handler(Some(move |ev| {
            if menu_tx.try_send(QueuedEvent::Menu(ev)).is_ok() {
                wake_event_loop();
            }
        }));
        let icon_tx = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |ev| {
            if matches!(ev, TrayIconEvent::Click { button: tray_icon::MouseButton::Left, .. })
                && icon_tx.try_send(QueuedEvent::Icon).is_ok()
            {
                wake_event_loop();
            }
        }));
        GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
            if ev.state == global_hotkey::HotKeyState::Pressed
                && tx.try_send(QueuedEvent::Hotkey(ev)).is_ok()
            {
                wake_event_loop();
            }
        }));
    }

    /// Drop the installed wake closure. It can own runtime state whose Drop joins worker threads;
    /// left in the thread-local, that Drop runs during process teardown after Windows has already
    /// killed those threads, and the join panics.
    pub fn uninstall_wake(&self) {
        EVENT_WAKE.with(|slot| slot.borrow_mut().take());
    }

    /// Rebuild the menu if the live truth differs from what's shown (or `force`, which repairs
    /// muda's client-side check auto-toggle after a menu click that didn't change model state).
    /// Cheap when nothing changed: one snapshot compare, zero Win32 calls.
    pub fn sync(&self, snap: &TraySnapshot, force: bool) {
        let force = force | self.menu_clicked.replace(false);
        if !force && *self.snapshot.borrow() == *snap {
            return;
        }
        let (menu, map) = build_menu(snap);
        self.icon.set_menu(Some(Box::new(menu)));
        *self.menu_map.borrow_mut() = map;
        *self.snapshot.borrow_mut() = snap.clone();
    }

    /// Drain pending tray menu + hotkey events, mapping them to `TrayAction`s.
    pub fn poll(&self) -> Vec<TrayAction> {
        #[cfg(target_os = "linux")]
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }

        let mut out = Vec::new();
        if let Some(rx) = self.events.borrow().as_ref() {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    QueuedEvent::Menu(ev) => {
                        self.menu_clicked.set(true);
                        if let Some(a) = self.menu_map.borrow().get(&ev.id.0) {
                            out.push(a.clone());
                        }
                    }
                    QueuedEvent::Icon => out.push(TrayAction::Open),
                    #[cfg(target_os = "linux")]
                    QueuedEvent::Action(a) => out.push(a),
                    QueuedEvent::Hotkey(ev) => {
                        if let Some(a) = self.hotkey_map.get(&format!("hk:{}", ev.id)) {
                            out.push(a.clone());
                        }
                    }
                }
            }
            return out;
        }
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if let Some(a) = self.menu_map.borrow().get(&ev.id.0) {
                out.push(a.clone());
            }
        }
        // left-click the tray icon -> open
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                ..
            } = ev
            {
                out.push(TrayAction::Open);
            }
        }
        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if ev.state == global_hotkey::HotKeyState::Pressed {
                if let Some(a) = self.hotkey_map.get(&format!("hk:{}", ev.id)) {
                    out.push(a.clone());
                }
            }
        }
        out
    }
}

/// The menu's first line: what neuron is doing right now.
pub(crate) fn status_line(snap: &TraySnapshot) -> String {
    let state = if snap.paused {
        "device writes paused"
    } else if !snap.armed {
        "input off (safe mode)"
    } else {
        "live"
    };
    if snap.active.is_empty() { format!("Neuron · {state}") } else { format!("Neuron · {state} · {}", snap.active) }
}

/// Construct the menu + its id->action map from a snapshot (shared by build and sync).
#[cfg(any(windows, target_os = "linux"))]
fn build_menu(snap: &TraySnapshot) -> (Menu, HashMap<String, TrayAction>) {
    use tray_icon::menu::accelerator::Accelerator;
    let key = |s: &str| s.parse::<Accelerator>().ok();
    let mut map = HashMap::new();
    let menu = Menu::new();
    let mut item = |text: &str, enabled: bool, accel: Option<Accelerator>, act: Option<TrayAction>| {
        let it = MenuItem::new(text, enabled, accel);
        if let Some(a) = act { map.insert(it.id().0.clone(), a); }
        let _ = menu.append(&it);
    };
    item(&status_line(snap), false, None, None);
    if let Some((text, act)) = snap.update.as_ref().and_then(|(phase, version, tenths)| update_line(phase, version, *tenths)) {
        let on = act.is_some();
        item(&text, on, None, act);
    }
    item("Open Neuron", true, key("Ctrl+Alt+N"), Some(TrayAction::Open));
    let _ = menu.append(&PredefinedMenuItem::separator());

    let pick = |sub: &Submenu, map: &mut HashMap<String, TrayAction>, text: &str, on: bool, act: TrayAction| {
        let it = CheckMenuItem::new(text, true, on, None);
        map.insert(it.id().0.clone(), act);
        let _ = sub.append(&it);
    };
    let note = |sub: &Submenu, text: &str| { let _ = sub.append(&MenuItem::new(text, false, None)); };

    let label = if snap.active.is_empty() { "Profile".to_string() } else { format!("Profile: {}", snap.active) };
    let prof = Submenu::new(label, !snap.profiles.is_empty());
    for p in &snap.profiles {
        pick(&prof, &mut map, p, *p == snap.active, TrayAction::ApplyProfile(p.clone()));
    }
    let _ = menu.append(&prof);

    let running = snap.effect.and_then(|i| snap.effects.get(i));
    let label = match running {
        Some(e) => format!("Lighting: {e}"),
        None if snap.effects.is_empty() => "Lighting: no device".into(),
        None => "Lighting".into(),
    };
    let fx = Submenu::new(label, !snap.effects.is_empty());
    for (i, e) in snap.effects.iter().enumerate() {
        pick(&fx, &mut map, e, snap.effect == Some(i), TrayAction::SetEffect(e.clone()));
    }
    let _ = menu.append(&fx);

    match &snap.light {
        Some((device, now)) => {
            let sub = Submenu::new(format!("Brightness: {now}%"), true);
            note(&sub, device);
            for v in [100, 75, 50, 25, 0] {
                let text = if v == 0 { "Off".to_string() } else { format!("{v}%") };
                pick(&sub, &mut map, &text, *now == v, TrayAction::SetBrightness(v as f32));
            }
            let _ = menu.append(&sub);
        }
        None => { let _ = menu.append(&Submenu::new("Brightness: no lighting selected", false)); }
    }
    match &snap.dpi {
        Some((device, now, stages)) => {
            let sub = Submenu::new(format!("DPI: {now}"), true);
            note(&sub, device);
            for &v in stages {
                pick(&sub, &mut map, &v.to_string(), *now == v, TrayAction::SetDpi(v as f32));
            }
            let _ = menu.append(&sub);
        }
        None => { let _ = menu.append(&Submenu::new("DPI: no mouse selected", false)); }
    }

    let hs = CheckMenuItem::new("HyperShift", true, snap.hyper, key("Ctrl+Alt+H"));
    map.insert(hs.id().0.clone(), TrayAction::ToggleHyperShift);
    let _ = menu.append(&hs);
    let _ = menu.append(&PredefinedMenuItem::separator());

    let pause = CheckMenuItem::new("Pause device writes", true, snap.paused, key("Ctrl+Alt+P"));
    map.insert(pause.id().0.clone(), TrayAction::ToggleWritesPaused);
    let _ = menu.append(&pause);
    let _ = menu.append(&PredefinedMenuItem::separator());

    let mut item = |text: &str, act: TrayAction| {
        let it = MenuItem::new(text, true, None);
        map.insert(it.id().0.clone(), act);
        let _ = menu.append(&it);
    };
    item("Report a bug…", TrayAction::ReportBug);
    item("Settings", TrayAction::GotoSettings);
    item("Quit Neuron", TrayAction::Quit);

    (menu, map)
}

/// Did the tray end up with a working path to its own chords?
///
/// Pure, because it is the difference between "the tray has hotkeys" and "the tray has a menu", and the
/// answer decides whether the fallback watcher spawned. `true` when either the OS manager bound something
/// or the chord watcher is running.
#[must_use]
fn chords_are_live(hotkeys_bound: bool, watcher_running: bool) -> bool {
    hotkeys_bound || watcher_running
}

/// The first bound chord's label, for a sentence about what works. `None` when nothing is bound.
fn tray_action_label(map: &HashMap<String, TrayAction>) -> Option<&str> {
    map.keys().any(|key| key.starts_with("hk:")).then_some("OS hotkeys")
}

/// Register OS-wide hotkeys. `Ctrl+Alt+H` toggles `HyperShift`, `Ctrl+Alt+P` pauses writes, `Ctrl+Alt+N`
/// opens the window.
///
/// Returns the manager ONLY when at least one bind landed, which is the question the caller actually needs.
///
/// # Why a manager is not the answer
///
/// `GlobalHotKeyManager::new()` succeeds on a Wayland session that has no X display at all: it only
/// spawns a thread, and the X connection is made on that thread — where its failure kills the thread. Each
/// `register` then talks to a dead receiver, which `recv` reports as an error the crate swallows, so
/// `register` returns `Ok(())` for every key. The caller got `Some(manager)`, put three phantom entries in
/// its map, and therefore believed it had hotkeys: the Wayland evdev fallback below never spawned,
/// `Ctrl+Alt` did nothing, and nothing anywhere said why. So the decision is made on what BOUND.
///
/// Returns `None` on "nothing bound", which is what makes the caller fall back and — importantly — what
/// lets it say so out loud.
#[cfg(any(windows, target_os = "linux"))]
fn register_hotkeys(map: &mut HashMap<String, TrayAction>) -> Option<GlobalHotKeyManager> {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    let mgr = GlobalHotKeyManager::new().ok()?;
    let mods = Modifiers::CONTROL | Modifiers::ALT;
    let binds = [
        (
            HotKey::new(Some(mods), Code::KeyH),
            TrayAction::ToggleHyperShift,
        ),
        (
            HotKey::new(Some(mods), Code::KeyP),
            TrayAction::ToggleWritesPaused,
        ),
        (HotKey::new(Some(mods), Code::KeyN), TrayAction::Open),
    ];
    for (hk, action) in binds {
        if mgr.register(hk).is_ok() {
            map.insert(format!("hk:{}", hk.id()), action);
        }
    }
    (map.keys().any(|key| key.starts_with("hk:"))).then_some(mgr)
}

/// The Wayland hotkey fallback: watch the same chords through the evdev listener the live
/// dispatcher already rides. An OBSERVER (no grabs, `esc_stops=false`), so it can never
/// interfere with remaps: a chord fires its tray action exactly once per press — the letter's
/// down edge is the completing event, and chords whose keys span two physical keyboards do not
/// trigger (hits are per-device, matching how the OS hotkey sees one keyboard).
#[cfg(target_os = "linux")]
/// Watch for the tray's own hotkey chords by SUBSCRIBING to the resident input pump.
///
/// # Why not a listener of its own
///
/// This used to call `controls::listen_until`, which on Linux is the full input pump: it opens every
/// `/dev/input/event*` node and then asks each one whether it may grab it. The argument this call passed as
/// "resident: ESC is a bindable key, not a quit signal" is the same argument the pump reads as "may grab" —
/// so the comment and the flag said opposite things, and the watcher took a second EVIOCGRAB on every
/// keyboard. Two listeners, two grabs, two replay paths: every non-suppressed keystroke and mouse event
/// reached the desktop twice, which is what a gaming-guard user sees as "the keyboard echoes".
///
/// The subscription is the same one the GUI's press-to-bind capture uses: the resident pump is already
/// decoding these events and publishing them, so a second reader of the same fds was never needed. One
/// listener, one grab, any number of subscribers.
/// The chord the tray answers to, as HID (page, usage) pairs — the same shape the pump publishes.
///
/// Ctrl/Alt in either handedness plus the letter's down edge: H toggles HyperShift, P pauses writes,
/// N opens the window. `None` for anything else, including bare modifiers (Ctrl+Alt alone is not a
/// chord) and a letter without both modifiers. Pure, so the exact triples a real keyboard produces
/// are pinned by a test instead of trusted to two matching constant tables.
#[cfg(target_os = "linux")]
fn chord_action(hits: &[(u16, u16)]) -> Option<TrayAction> {
    const CTRL: (u16, u16) = (0x07, 0xE0);
    const RCTRL: (u16, u16) = (0x07, 0xE4);
    const ALT: (u16, u16) = (0x07, 0xE2);
    const RALT: (u16, u16) = (0x07, 0xE6);
    const H: (u16, u16) = (0x07, 0x0B);
    const P: (u16, u16) = (0x07, 0x13);
    const N: (u16, u16) = (0x07, 0x11);
    let modifier = |m: (u16, u16), other: (u16, u16)| hits.contains(&m) || hits.contains(&other);
    if !modifier(CTRL, RCTRL) || !modifier(ALT, RALT) {
        return None;
    }
    if hits.contains(&H) {
        Some(TrayAction::ToggleHyperShift)
    } else if hits.contains(&P) {
        Some(TrayAction::ToggleWritesPaused)
    } else if hits.contains(&N) {
        Some(TrayAction::Open)
    } else {
        None
    }
}

fn spawn_evdev_hotkeys(tx: mpsc::SyncSender<QueuedEvent>, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use neuron::controls::observe_controls;
    let _ = neuron::worker::spawn_named("neuron-tray-hotkeys", move || {
        // Dropping this unregisters the sink, which is also how the loop below ends.
        let controls = observe_controls();
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            // A short wait so the stop flag is noticed promptly; the events themselves arrive as they
            // happen, so this is a liveness poll and not a cadence.
            let Ok(ev) = controls.recv_timeout(std::time::Duration::from_millis(100)) else { continue };
            if let Some(action) = chord_action(ev.hits.as_slice()) {
                let _ = tx.try_send(QueuedEvent::Action(action));
                wake_event_loop();
            }
        }
    });
}

/// Stop the Wayland chord watcher with the tray (the OS hotkey manager needs no such help —
/// dropping it unregisters).
#[cfg(target_os = "linux")]
impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(stop) = self.watcher_stop.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// The tray icon: neuron's mark (see `mark.rs`).
#[cfg(any(windows, target_os = "linux"))]
fn load_icon() -> anyhow::Result<tray_icon::Icon> {
    Ok(tray_icon::Icon::from_rgba(crate::mark::rgba(32), 32, 32)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_status_line_says_what_neuron_is_doing() {
        let snap = |paused, armed| TraySnapshot { paused, armed, active: "work".into(), ..TraySnapshot::default() };
        assert_eq!(status_line(&snap(false, true)), "Neuron · live · work");
        assert_eq!(status_line(&snap(true, true)), "Neuron · device writes paused · work");
        assert_eq!(status_line(&snap(false, false)), "Neuron · input off (safe mode) · work");
    }

    #[test]
    fn the_update_line_offers_the_next_step_or_reports_progress() {
        assert!(matches!(update_line("ready", "0.1.8", 10), Some((t, Some(TrayAction::UpdateInstall))) if t == "Install v0.1.8 and restart"));
        assert!(matches!(update_line("downloading", "0.1.8", 4), Some((t, None)) if t == "Downloading v0.1.8 · 40%"));
        assert!(matches!(update_line("updated", "0.1.8", 0), Some((_, Some(TrayAction::UpdateNotes)))));
        assert!(update_line("", "0.1.8", 0).is_none());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{chord_action, TrayAction};

    /// The exact triples a real keyboard produces, through the pump's HID mapping.
    ///
    /// evdev 29/56/35 (leftctrl/leftalt/h) arrive as HID (0x07, 0xE0/0xE2/0x0B) — verified live with
    /// a uinput probe: the compositor receives all six edges symmetrically. What this pins is the
    /// watcher's reading of those triples: both handednesses, each letter to its action, and nothing
    /// firing for bare modifiers or a letter without its modifiers.
    #[test]
    fn the_tray_chords_fire_on_ctrl_alt_plus_their_letter_and_nothing_else() {
        let h = |ctrl: (u16, u16), alt: (u16, u16), letter: (u16, u16)| vec![ctrl, alt, letter];
        // Left-handed and right-handed, all three letters.
        assert!(matches!(
            chord_action(&h((0x07, 0xE0), (0x07, 0xE2), (0x07, 0x0B))),
            Some(TrayAction::ToggleHyperShift)
        ));
        assert!(matches!(
            chord_action(&h((0x07, 0xE4), (0x07, 0xE6), (0x07, 0x13))),
            Some(TrayAction::ToggleWritesPaused)
        ));
        assert!(matches!(
            chord_action(&h((0x07, 0xE0), (0x07, 0xE2), (0x07, 0x11))),
            Some(TrayAction::Open)
        ));
        // Bare modifiers are not a chord.
        assert!(chord_action(&[(0x07, 0xE0), (0x07, 0xE2)]).is_none());
        // A letter without both modifiers is typing, not a chord.
        assert!(chord_action(&[(0x07, 0x0B)]).is_none());
        assert!(chord_action(&[(0x07, 0xE0), (0x07, 0x0B)]).is_none());
        // Some other key with the modifiers held is not ours.
        assert!(chord_action(&[(0x07, 0xE0), (0x07, 0xE2), (0x07, 0x04)]).is_none());
        // Nothing held at all.
        assert!(chord_action(&[]).is_none());
    }
}
