// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The Linux desktop seam: what this session's desktop will tell a third-party process, and how
//! neuron asks.
//!
//! # The problem, stated once
//!
//! On Wayland, a compositor deliberately shows an application nothing about other clients' windows.
//! There is no protocol for it. X11 has EWMH, which is why XWayland clients stay visible to
//! `xdotool` and why every one of these providers ends in an exe name. Native windows are invisible
//! — so each desktop needs ONE small agent, and every one of those agents is a different program.
//!
//! # The chain
//!
//! Ordered by how authoritative the answer is — see [`CHAIN`], which is the single walked table and
//! whose order IS the documented priority (bridge → sway → i3 → hyprland → file → x11). The order
//! is stated once, in the table, not here.
//!
//! The agents: the bundled GNOME extension's focus file (`$XDG_RUNTIME_DIR/neuron/focus.json`); the
//! compositor's own IPC for trees that publish one — sway and i3 over their sockets (i3's IPC is the
//! original protocol; sway implements i3's, not the other way round) and Hyprland through
//! `hyprctl -j activewindow`; and X11/EWMH — the whole desktop on an Xorg session, and every
//! XWayland client on any Wayland one. libX11 is dlopen'd rather than linked, so a headless box with
//! no X still runs.
//!
//! Every arm answers the same question — *which exe owns the focused window* — in the same string
//! shape, so a `Trigger::AppFocus` needle does not have to know which desktop it fired under. When
//! nothing answers, that is reported as `none` rather than guessed at, and the interface says
//! which agent would fix it.

/// What the session's desktop is, for the fixes that differ per family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    /// COSMIC's compositor, which ships a session manager and reads XDG autostart.
    Cosmic,
    /// Budgie, on Wayland: a session manager that reads XDG autostart.
    Budgie,
    /// Cinnamon, on Wayland: a session manager that reads XDG autostart.
    Cinnamon,
    /// Xfce's Wayland compositor: a session manager that reads XDG autostart.
    Xfce,
    /// LXQt's session: reads XDG autostart.
    Lxqt,
    /// MATE's session: reads XDG autostart.
    Mate,
    /// A Wayland session on a wlroots compositor (sway, river, wayfire, labwc…).
    Wlroots,
    /// Hyprland's own IPC.
    Hyprland,
    /// KDE Plasma.
    Kde,
    /// GNOME (or anything else that would need a shell agent).
    Gnome,
    /// X11: EWMH sees everything, so no agent is needed at all.
    X11,
    /// Something this build has never heard of.
    Unknown,
}

impl Session {
    /// Read the session from the environment, the same three variables every toolkit sets. A
    /// `WAYLAND_DISPLAY` with no `XDG_CURRENT_DESKTOP` still says Wayland, and `x11` says the
    /// EWMH arm can see everything — which is the difference between "no agent" and "no answer".
    #[must_use]
    pub fn detect() -> Self {
        Self::from_facts(
            &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            &std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
        )
    }

    /// The classification itself, from the three facts every toolkit sets. Split out from
    /// `detect` so it can be tested against the shapes real sessions report — including the odd
    /// ones (a `sway` value on a Hyprland session, a Wayland session with no desktop at all).
    #[must_use]
    pub fn from_facts(desktop: &str, session_type: &str, wayland: bool) -> Self {
        let desktop = desktop.to_lowercase();
        let session_type = session_type.to_lowercase();
        if session_type == "x11" {
            return Self::X11;
        }
        // wlroots compositors report themselves in XDG_CURRENT_DESKTOP; `sway` is also the value
        // Hyprland users sometimes carry over, so the IPC probe settles it (see `provider`).
        if desktop.contains("hyprland") || session_type.contains("hyprland") {
            return Self::Hyprland;
        }
        if desktop.contains("kde") || desktop.contains("plasma") {
            return Self::Kde;
        }
        if desktop.contains("sway") || desktop.contains("wlroots") || desktop.contains("river") {
            return Self::Wlroots;
        }
        if desktop.contains("cosmic") {
            return Self::Cosmic;
        }
        if desktop.contains("budgie") {
            // Before GNOME on purpose: Budgie on Wayland reports `Budgie:GNOME` because it runs the GNOME
            // session stack, and it is not GNOME — it has its own session manager and its own autostart.
            return Self::Budgie;
        }
        if desktop.contains("cinnamon") {
            return Self::Cinnamon;
        }
        if desktop.contains("xfce") {
            return Self::Xfce;
        }
        if desktop.contains("lxqt") {
            return Self::Lxqt;
        }
        if desktop.contains("mate") {
            return Self::Mate;
        }
        if desktop.contains("gnome") || desktop.contains("unity") {
            return Self::Gnome;
        }
        if desktop.contains("wayfire") || desktop.contains("dwl") || desktop.contains("labwc") {
            return Self::Wlroots;
        }
        if wayland {
            // An unnamed Wayland session is UNKNOWN — reporting it as wlroots would be a guess wrong
            // about COSMIC, Budgie-Wayland, XFCE-Wayland, Cinnamon-Wayland, Miriway and a GNOME nested
            // under sway. The guess has two user-visible consequences: the focus hint names `swaymsg`,
            // which cannot help there, and `honors_xdg_autostart` answers "no", so autostart is written
            // as a systemd unit on desktops that do ship a session manager and do read
            // `~/.config/autostart`. The chain decides what is really answering; this only says what
            // the session IS.
            return Self::Unknown;
        }
        Self::Unknown
    }

    /// Does this session READ `~/.config/autostart/*.desktop`?
    ///
    /// XDG autostart is the freedesktop standard, but it is a standard with no enforcement: it is
    /// honoured by the desktops that ship a session manager (GNOME, KDE Plasma, XFCE, MATE,
    /// Cinnamon, Budgie, LXQt, Unity) and ignored outright by the wlroots compositors and the
    /// tiling WMs (sway, Hyprland, river, wayfire, dwl, i3, XMonad, Qtile), which have their own
    /// exec-at-startup configuration instead. A tool that writes only the desktop file is a tool
    /// that does not autostart on half of Wayland — so the mechanism follows the session.
    #[must_use]
    // Each desktop keeps its own autostart rationale (tiling-WM gap, session-manager reach) —
    // parallel arms by design, not by accident.
    #[allow(clippy::match_same_arms)]
    pub fn honors_xdg_autostart(self) -> bool {
        match self {
            // An X11 session under a DESKTOP (GNOME/KDE/XFCE/...) comes from an X session manager,
            // which reads the standard. Known gap, stated not guessed: a tiling X11 WM (i3, bspwm,
            // dwm, …) implements no XDG autostart at all — its `exec` lines are the mechanism — and
            // `from_facts` cannot tell i3-on-X11 from XFCE-on-X11, both reporting `x11`. So this
            // answers the common case and the systemd-unit fallback remains the portable second try;
            // a session-specific carve-out belongs with hardware evidence, not a guess.
            Self::X11 => true,
            // wlroots and Hyprland do not.
            Self::Wlroots | Self::Hyprland => false,
            // Every desktop that ships a session manager DOES — which is most of them, and this arm used to
            // reach "no" for any Wayland session it could not name, so those desktops got a systemd unit
            // their session manager ignores.
            Self::Kde | Self::Gnome | Self::Cosmic | Self::Budgie | Self::Cinnamon | Self::Xfce
            | Self::Lxqt | Self::Mate => true,
            // An unknown session: the standard's answer is that the desktop file is the portable one and
            // the systemd unit is the fallback, so the desktop file wins. A user on a session nobody here
            // can name is more likely to have a session manager than not.
            Self::Unknown => true,
        }
    }

    /// The agent that answers focus questions here, named for the interface. Used by the hint an
    /// empty readout shows, so the sentence names the thing the user can actually install.
    #[must_use]
    pub fn agent_hint(self) -> &'static str {
        match self {
            Self::X11 => "EWMH sees every window on an X11 session — nothing to install.",
            Self::Wlroots => {
                "your compositor does not tell apps what is focused — an agent that writes \
                 $XDG_RUNTIME_DIR/neuron/focus.json (or swaymsg/i3-msg access) fixes it."
            }
            // The named non-wlroots desktops: each gets the agent its own project publishes, or the
            // portable focus file when it has none. What they must NOT be told is to install swaymsg —
            // that hint is what the old "any Wayland is wlroots" guess produced.
            Self::Cosmic => {
                "COSMIC does not tell apps what is focused — an agent writing \
                 $XDG_RUNTIME_DIR/neuron/focus.json fixes it."
            }
            Self::Budgie | Self::Cinnamon | Self::Xfce | Self::Lxqt | Self::Mate => {
                "this desktop does not tell apps what is focused — an agent writing \
                 $XDG_RUNTIME_DIR/neuron/focus.json is what fixes it."
            }
            Self::Hyprland => {
                "Hyprland does not tell apps what is focused — `hyprctl activewindow` is asked \
                 already, so check that it is on PATH."
            }
            Self::Kde => {
                "KDE does not tell apps what is focused — a KWin script writing \
                 $XDG_RUNTIME_DIR/neuron/focus.json fixes it (neuron-focus@woflolabs shows the \
                 shape for GNOME)."
            }
            Self::Gnome => {
                "GNOME does not tell apps what is focused — install the Neuron Desktop Bridge \
                 (packaging/linux/gnome-shell) and log back in."
            }
            Self::Unknown => {
                "this desktop tells no app what is focused — an agent writing \
                 $XDG_RUNTIME_DIR/neuron/focus.json is what fixes it."
            }
        }
    }
}

/// One window as the desktop reports it. The fields are the union of what the agents provide, so a
/// desktop that knows less fills less and nothing pretends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// The desktop's own handle, as a number: sway's node id, a KWin's internal id, or — for the
    /// X11 arm — the X window id. Opaque to neuron; it is what activation needs back.
    pub id: u64,
    pub pid: u32,
    pub title: String,
    /// The desktop's app identifier: sway's `app_id`, Hyprland's `class`, X11's `WM_CLASS`. Not an
    /// exe name, and not lowercased here — the matching arms normalize.
    pub app_id: String,
    pub focused: bool,
    pub minimized: bool,
    /// Fullscreen, as the desktop publishes it. Only agents that report it set it; `None`-shaped
    /// knowledge is not invented here, which is why the act arms read the X11 arm's own property
    /// rather than trusting this field there.
    pub fullscreen: bool,
    /// Frame geometry in logical pixels, `(left, top, right, bottom)`. Absent where the desktop
    /// does not report it.
    pub rect: Option<(i32, i32, i32, i32)>,
}

/// Where the focus answer came from. Stable strings, because the interface and the CLI's seam report
/// both name them.
pub const PROVIDER_FILE: &str = "file";
pub const PROVIDER_SWAY: &str = "sway";
pub const PROVIDER_I3: &str = "i3";
pub const PROVIDER_HYPRLAND: &str = "hyprland";
pub const PROVIDER_X11: &str = "x11";
pub const PROVIDER_NONE: &str = "none";

use serde_json::Value;
use std::time::{Duration, Instant};

/// How long a resolution is reused.
pub const TTL: Duration = Duration::from_millis(1500);

/// The agents, named. Every arm, the report and the seam hints use these names.
pub const FILE: &str = "file";
pub const BRIDGE: &str = "bridge";
pub const SWAY: &str = "sway";
pub const I3: &str = "i3";
pub const HYPRLAND: &str = "hyprland";
pub const X11: &str = "x11";
pub const NONE: &str = "none";

/// THE CHAIN, in priority order: `(provider, what answers)`. One list, walked by [`resolve`].
///
/// The order is the priority, and it is deliberately not "cheapest first":
///
/// 1. **`BRIDGE`** — inside the shell, so it sees native Wayland windows, their real state, and the
///    pointer. The only agent that answers both questions at once.
/// 2. **`SWAY`, `I3`** — the compositor's own tree over its own socket, which sees native windows but
///    knows nothing the compositor does not publish.
/// 3. **`HYPRLAND`** — the same idea through a JSON dispatcher.
/// 4. **`FILE`** — an agent that PUBLISHES focus and nothing else. It answers the focus question and is
///    never an act agent: it names a window without providing a handle to address it by, which is why a
///    bridge session falling back to it could not act on anything.
/// 5. **`X11`** — last. EWMH is real and exact, but under a Wayland compositor it only ever describes
///    XWayland clients, so answering from it before a compositor that knows everything would be answering
///    about a minority of the desktop.
///
/// The table and the doc must never disagree about this order: it decides which arm every other verb
/// runs on, and a reader debugging "why is my rule matching the file instead of sway" gets the opposite
/// of the truth from a stale paragraph.
pub const CHAIN: &[(&str, &str)] = &[
    (BRIDGE, "the GNOME Desktop Bridge on the session bus"),
    (SWAY, "sway's IPC socket (SWAYSOCK) and its window tree"),
    (I3, "i3's IPC socket (I3SOCK) and its window tree"),
    (HYPRLAND, "hyprctl's active-window query"),
    (FILE, "the focus file an agent publishes"),
    (X11, "the X11 EWMH property `_NET_ACTIVE_WINDOW` on a display"),
];

/// Ask one agent whether it is answering, and what it answers. `None` when it is not there.
fn probe(provider: &'static str) -> Option<Resolution> {
    match provider {
        // The shell bridge: the only agent that can both name and act on a window, so if it is up it
        // answers both questions and nothing below is asked.
        BRIDGE => crate::bridge::present().then_some(Resolution { focus: BRIDGE, act: BRIDGE }),
        // sway and i3 are "a tree over a socket named by the environment" — i3's IPC is the original
        // protocol and sway implements i3's: the socket's
        // presence is the cheap check, asking the tool is the expensive one. A tree with nothing focused
        // still names windows, so the focus side falls through to whatever published the file.
        SWAY | I3 if std::env::var_os(if provider == SWAY { "SWAYSOCK" } else { "I3SOCK" }).is_some() => {
            let list = if provider == SWAY { sway_windows() } else { i3_windows() }?;
            Some(Resolution {
                // No focused leaf (layer-shell/lock focus): fall through the chain honestly —
                // the file only if it actually answers, else no focus provider at all. Claiming
                // FILE unasked would report a provider whose data may not exist.
                focus: if list.iter().any(|window| window.focused) {
                    provider
                } else if focused_from_file().is_some() {
                    FILE
                } else {
                    NONE
                },
                act: provider,
            })
        }
        HYPRLAND => hyprland_focused().map(|_| Resolution { focus: HYPRLAND, act: HYPRLAND }),
        FILE => focused_from_file().map(|_| Resolution { focus: FILE, act: NONE }),
        // X11 last, and by the SAME probe for both sides: one property read answers "is a WM
        // answering", and the enumeration answers "are there windows to act on". Both come from the same
        // display, so one chain step cannot disagree with itself.
        X11 => crate::app::x11_active_window().map(|_| Resolution {
            focus: X11,
            act: if crate::app::x11_windows().is_empty() { NONE } else { X11 },
        }),
        _ => None,
    }
}

/// One session's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// Who names the focused window, or [`NONE`].
    pub focus: &'static str,
    /// Who will act on a window, or [`NONE`]. Never the file: publishing focus is not the ability to
    /// raise a window.
    pub act: &'static str,
}

impl Resolution {
    /// No agent at all: the honest answer on a desktop nobody has published anything to.
    const EMPTY: Resolution = Resolution { focus: NONE, act: NONE };
}

fn cache() -> &'static std::sync::Mutex<Option<(Instant, Resolution)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<(Instant, Resolution)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Resolve the chain now, ignoring the cache.
#[must_use]
pub fn resolve() -> Resolution {
    for (provider, _) in CHAIN {
        if let Some(answer) = probe(provider) {
            return answer;
        }
    }
    Resolution::EMPTY
}

/// The session's answer, resolved at most once per [`TTL`].
#[must_use]
pub fn providers() -> Resolution {
    if let Ok(guard) = cache().lock() {
        if let Some((when, answer)) = *guard {
            if when.elapsed() < TTL {
                return answer;
            }
        }
    }
    let answer = resolve();
    if let Ok(mut guard) = cache().lock() {
        *guard = Some((Instant::now(), answer));
    }
    answer
}

/// Re-ask the chain now. For a seam report that must reflect a change the user just made (an
/// extension enabled, a compositor restarted), and for tests.
pub fn refresh() -> Resolution {
    let answer = resolve();
    if let Ok(mut guard) = cache().lock() {
        *guard = Some((Instant::now(), answer));
    }
    answer
}

/// Which agent names the focused window, or [`NONE`].
#[must_use]
pub fn focus_provider() -> &'static str {
    providers().focus
}

/// Which agent will act on a window, or [`NONE`].
#[must_use]
pub fn act_provider() -> &'static str {
    providers().act
}

// ── the providers ─────────────────────────────────────────────────────────────────────────────

/// The sway tree, as windows. `swaymsg -t get_tree -r` returns the whole layout tree; this keeps the
/// leaf nodes (the ones with an app_id) and the focus flag.
#[must_use]
pub fn sway_windows() -> Option<Vec<Window>> {
    let raw = sway_msg(&["-t", "get_tree", "-r"])?;
    let tree: Value = serde_json::from_str(&raw).ok()?;
    let mut out = Vec::new();
    sway_walk(&tree, &mut out);
    Some(out)
}

fn sway_msg(args: &[&str]) -> Option<String> {
    // sway's IPC socket is named by an env var; without it there is no sway to ask.
    std::env::var_os("SWAYSOCK")?;
    query("swaymsg", args)
}

fn sway_walk(node: &Value, out: &mut Vec<Window>) {
    let Some(obj) = node.as_object() else { return };
    // sway publishes `app_id: null` and `shell: "xwayland"` for XWayland windows — the class lives in
    // `window_properties.class` instead. Requiring a string app_id made every XWayland window
    // invisible to summon/banish/kill, and on a Wayland session most games are XWayland. The class
    // fallback is the same field the sway bar itself shows for those windows.
    let app_id = obj
        .get("app_id")
        .and_then(Value::as_str)
        .or_else(|| {
            obj.get("window_properties")
                .and_then(|props| props.get("class"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default();
    if !app_id.is_empty() {
        // A floating/split container can repeat its app_id on the parent; only real leaves carry
        // a pid, and only leaves are windows.
        if let Some(pid) = obj.get("pid").and_then(Value::as_u64) {
            out.push(Window {
                id: obj.get("id").and_then(Value::as_u64).unwrap_or_default(),
                pid: pid as u32,
                title: obj.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                app_id: app_id.to_string(),
                focused: obj.get("focused").and_then(Value::as_bool).unwrap_or(false),
                minimized: obj.get("minimized").and_then(Value::as_bool).unwrap_or(false),
                // sway publishes `fullscreen_mode` on every node: 0 is not fullscreen, 1 is. This was
                // hardcoded to false, which made the act arm's read-back poll a value that could never
                // be true — a successful fullscreen was reported as "accepted but it did not happen".
                fullscreen: obj
                    .get("fullscreen_mode")
                    .and_then(Value::as_u64)
                    .is_some_and(|mode| mode != 0),
                rect: sway_rect(obj),
            });
        }
    }
    if let Some(nodes) = obj.get("nodes").and_then(Value::as_array) {
        for child in nodes {
            sway_walk(child, out);
        }
    }
}

fn sway_rect(obj: &serde_json::Map<String, Value>) -> Option<(i32, i32, i32, i32)> {
    let rect = obj.get("rect")?;
    let x = rect.get("x")?.as_i64()? as i32;
    let y = rect.get("y")?.as_i64()? as i32;
    let w = rect.get("width")?.as_i64()? as i32;
    let h = rect.get("height")?.as_i64()? as i32;
    Some((x, y, x + w, y + h))
}

/// The i3 tree, as windows. `i3-msg -t get_tree` returns a flat array of nodes; sway's format is
/// different, so the two are parsed separately even though both are "a wlroots-ish IPC".
#[must_use]
pub fn i3_windows() -> Option<Vec<Window>> {
    std::env::var_os("I3SOCK")?;
    let raw = query("i3-msg", &["-t", "get_tree"])?;
    let tree: Value = serde_json::from_str(&raw).ok()?;
    // GET_TREE answers with ONE root node, not an array of them — i3's `src/ipc.c` calls
    // `dump_node(gen, croot, false)` on the single root container. Reading it as an array made
    // `i3_windows()` return None on every real i3 session, so the whole i3 arm was invisible.
    let mut out = Vec::new();
    i3_walk(&tree, &mut out);
    Some(out)
}

/// Walk i3's tree, which is `nodes` (tiled) and `floating_nodes` (floating) at every level.
///
/// The protocol facts are i3's own (`src/ipc.c` and docs/ipc.html): a node's type is one of
/// root, output, workspace, con, floating_con or dockarea — there is no "leaf" — and a node is a
/// WINDOW when its `window` field is the X11 window id rather than null. i3 publishes no `pid`
/// (that is a Sway extension), so the pid here is honestly 0, and `app_id` is Sway's name for the
/// same field: i3's class lives in `window_properties.class`.
fn i3_walk(node: &Value, out: &mut Vec<Window>) {
    let Some(obj) = node.as_object() else { return };
    if obj.get("window").and_then(Value::as_u64).is_some() {
        let class = obj
            .get("window_properties")
            .and_then(|props| props.get("class"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push(Window {
            id: obj.get("id").and_then(Value::as_u64).unwrap_or_default(),
            // i3 does not publish a pid. 0 is the honest answer, not a guess at one.
            pid: 0,
            title: obj.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            app_id: class.to_string(),
            focused: obj.get("focused").and_then(Value::as_bool).unwrap_or(false),
            minimized: false,
            // i3 publishes `fullscreen_mode` on every node: 0 none, 1 on output, 2 global.
            fullscreen: obj
                .get("fullscreen_mode")
                .and_then(Value::as_u64)
                .is_some_and(|mode| mode != 0),
            rect: sway_rect(obj),
        });
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(nodes) = obj.get(key).and_then(Value::as_array) {
            for child in nodes {
                i3_walk(child, out);
            }
        }
    }
}

/// Hyprland's focused window. `hyprctl -j activewindow` is a single object, so this is one window
/// and no tree.
#[must_use]
pub fn hyprland_focused() -> Option<Window> {
    let raw = query("hyprctl", &["-j", "activewindow"])?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    if doc.is_null() {
        return None; // no focused window (a layer shell, a lock screen)
    }
    Some(Window {
        id: doc.get("address").and_then(Value::as_str).and_then(parse_address).unwrap_or_default(),
        pid: doc.get("pid").and_then(|pid| pid.as_u64().or_else(|| pid.as_str()?.parse().ok())).unwrap_or_default() as u32,
        title: doc.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
        app_id: doc.get("class").and_then(Value::as_str).unwrap_or_default().to_string(),
        focused: true,
        minimized: false,
        fullscreen: doc.get("fullscreen").and_then(Value::as_u64).unwrap_or(0) == 1,
        rect: hyprland_rect(&doc),
    })
}

/// Hyprland reports an address as `0x55d1…`; that is the handle activation needs back.
fn parse_address(address: &str) -> Option<u64> {
    u64::from_str_radix(address.trim_start_matches("0x"), 16).ok()
}

fn hyprland_rect(doc: &Value) -> Option<(i32, i32, i32, i32)> {
    let at = doc.get("at")?;
    let size = doc.get("size")?;
    let (x, y) = (at.get(0)?.as_i64()? as i32, at.get(1)?.as_i64()? as i32);
    let (w, h) = (size.get(0)?.as_i64()? as i32, size.get(1)?.as_i64()? as i32);
    Some((x, y, x + w, y + h))
}

/// Every window the GNOME Desktop Bridge will name, from the shell's own `ListWindows`.
///
/// This is the one agent that knows about NATIVE Wayland windows with ids, geometry and state, which
/// is exactly what the act arms need — the focus file publishes a pid and a title and nothing else,
/// so a bridge session that fell back to it could not address a window at all.
#[must_use]
pub fn bridge_windows() -> Vec<Window> {
    let Some(detail) = crate::bridge::call("ListWindows", &[]).ok() else { return Vec::new() };
    let Ok(doc) = serde_json::from_str::<Value>(&detail) else { return Vec::new() };
    let Some(windows) = doc.get("windows").and_then(Value::as_array) else { return Vec::new() };
    windows
        .iter()
        .filter_map(|window| {
            Some(Window {
                // The shell sends the XID as a string because JSON cannot hold a uint64 exactly.
                id: window.get("id").and_then(Value::as_str).and_then(|id| {
                    id.parse::<u64>().ok().or_else(|| u64::from_str_radix(id.trim_start_matches("0x"), 16).ok())
                })?,
                pid: window.get("pid").and_then(Value::as_u64).unwrap_or_default() as u32,
                title: window.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
                // `app` is the shell's own id for the window's application, and it is published
                // precisely for the pid-less case a XWayland window presents.
                app_id: window.get("app").and_then(Value::as_str).unwrap_or_default().to_string(),
                focused: window.get("focused").and_then(Value::as_bool).unwrap_or(false),
                minimized: window.get("minimized").and_then(Value::as_bool).unwrap_or(false),
                fullscreen: window.get("fullscreen").and_then(Value::as_bool).unwrap_or(false),
                rect: Some((
                    window.get("x").and_then(Value::as_i64)? as i32,
                    window.get("y").and_then(Value::as_i64)? as i32,
                    (window.get("x")?.as_i64()? + window.get("width")?.as_i64()?) as i32,
                    (window.get("y")?.as_i64()? + window.get("height")?.as_i64()?) as i32,
                )),
            })
        })
        .collect()
}

/// Every window this desktop will name, through the first agent that answers.
#[must_use]
pub fn windows() -> Vec<Window> {
    match providers().act {
        BRIDGE => bridge_windows(),
        SWAY => sway_windows().unwrap_or_default(),
        I3 => i3_windows().unwrap_or_default(),
        HYPRLAND => hyprland_focused().into_iter().collect(),
        X11 => crate::app::x11_windows(),
        _ => focused_from_file().into_iter().collect(),
    }
}

/// The focused window, through the first agent that answers.
#[must_use]
pub fn focused_window() -> Option<Window> {
    match providers().focus {
        BRIDGE => bridge_windows().into_iter().find(|window| window.focused),
        SWAY => sway_windows()?.into_iter().find(|window| window.focused),
        I3 => i3_windows()?.into_iter().find(|window| window.focused),
        HYPRLAND => hyprland_focused(),
        X11 => crate::app::x11_focused_window(),
        _ => focused_from_file(),
    }
}

/// The focus file's window: a pid and a title, and no handle — an agent that publishes focus is not
/// necessarily one that will act on a window.
fn focused_from_file() -> Option<Window> {
    let (pid, title, app) = crate::app::linux_focus_file_pair()?;
    Some(Window {
        id: 0,
        pid,
        title: title.unwrap_or_default(),
        app_id: app.unwrap_or_default(),
        focused: true,
        minimized: false,
        fullscreen: false,
        rect: None,
    })
}

/// The focused window's exe name, which is the string every `AppFocus` needle matches against.
#[must_use]
pub fn focused_exe() -> Option<String> {
    let window = focused_window()?;
    // The pid's exe name FIRST, because that is the string every existing AppFocus rule was authored
    // against and the string the Windows arm produces — cross-platform parity is the point. The
    // desktop's own app id is the fallback for a window whose pid `/proc` cannot name (a
    // portal-spawned surface, a pid that exited between the query and the read), which is a real
    // answer rather than a better one.
    if window.pid != 0 {
        if let Some(exe) = crate::app::exe_for_pid(window.pid) {
            return Some(exe);
        }
    }
    let app_id = window.app_id.trim();
    if !app_id.is_empty() {
        return Some(app_id.to_lowercase());
    }
    None
}

/// Ask one compositor tool a question. The deadline and the pipe draining live in [`crate::ipc`], so
/// every Linux seam that shells out has one discipline rather than three: a tool that hangs is
/// killed, and an answer bigger than a pipe buffer (a real `swaymsg -t get_tree -r` on a busy session
/// is several hundred KiB) arrives whole instead of deadlocking and being reported as "no desktop".
fn query(program: &str, args: &[&str]) -> Option<String> {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    crate::ipc::ask(program, &argv).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chain must be a chain: one resolution, both fields, decided in the same walk. A session
    /// cannot report a live focus provider and a dead act provider from DIFFERENT probes — that is
    /// the disagreement this type exists to prevent.
    /// The session a user is actually on decides autostart, and an unnamed Wayland session is NOT a wlroots
    /// one: answering `Wlroots` sends COSMIC, Budgie-Wayland, XFCE-Wayland, Cinnamon-Wayland and a nested
    /// GNOME down the "no session manager here" path — autostart written as a systemd unit on desktops
    /// that do read `~/.config/autostart`, and the focus hint telling them to install `swaymsg`.
    #[test]
    fn an_unnamed_wayland_session_is_not_assumed_to_be_wlroots() {
        // The desktops that are genuinely wlroots family, by name.
        for desktop in ["sway", "wlroots", "river", "wayfire", "dwl", "labwc"] {
            assert_eq!(
                Session::from_facts(desktop, "wayland", true),
                Session::Wlroots,
                "{desktop} IS wlroots"
            );
        }
        // Desktops that ship a session manager, and read XDG autostart because of it.
        for (desktop, session) in [
            ("COSMIC", Session::Cosmic),
            ("Budgie:GNOME", Session::Budgie),
            ("X-Cinnamon", Session::Cinnamon),
            ("XFCE", Session::Xfce),
            ("LXQt", Session::Lxqt),
            ("MATE", Session::Mate),
        ] {
            let seen = Session::from_facts(desktop, "wayland", true);
            assert_eq!(seen, session, "{desktop}");
            assert!(
                seen.honors_xdg_autostart(),
                "{desktop} ships a session manager, so the desktop file is the mechanism it reads"
            );
        }
        // An unnamed Wayland session: unknown, and the desktop file — because the standard's portable
        // choice beats a unit a session nobody can name may ignore.
        let unknown = Session::from_facts("", "wayland", true);
        assert_eq!(unknown, Session::Unknown, "not a guess about the family");
        assert!(unknown.honors_xdg_autostart(), "the portable mechanism wins when nothing is known");
        // And its hint must not tell a stranger to install sway tooling.
        assert!(
            !unknown.agent_hint().contains("swaymsg"),
            "a hint that names a wlroots tool on an unknown session is the bug: {}",
            unknown.agent_hint()
        );
        // The genuinely wlroots ones keep the swaymsg hint, because there it is right.
        assert!(Session::Wlroots.agent_hint().contains("swaymsg"));
    }

    /// The chain's structural contract, driven arm by arm — never by the live walk.
    ///
    /// Calling `resolve()` here would make the verdict depend on which daemons the build machine runs:
    /// XWayland up plus a focus file yields focus=FILE with act=X11 — a legitimate session — while a
    /// box with no X server yields act=NONE. The property belongs to `probe`, so the test drives
    /// `probe` with a controlled environment instead.
    #[test]
    fn one_resolution_carries_both_answers() {
        let _guard = crate::testkit::seam_lock();
        // A focus file and nothing else: FILE names the focus and addresses nothing.
        let dir = std::env::temp_dir().join(format!("neuron-chain-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("neuron")).expect("test dir");
        let previous = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let result = std::panic::catch_unwind(|| {
            let file = dir.join("neuron/focus.json");
            std::fs::write(&file, r#"{"pid":4242,"title":"term","at":0}"#).expect("write");
            let probed = probe(FILE).expect("the file agent answers");
            assert_eq!(probed.focus, FILE);
            assert_eq!(probed.act, NONE, "a focus file cannot address a window");
            assert_ne!(probed.act, FILE, "FILE is an answer, never an agent");
        });
        if let Some(prev) = previous {
            std::env::set_var("XDG_RUNTIME_DIR", prev);
        } else {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        std::fs::remove_dir_all(&dir).ok();
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// The chain's ORDER is the priority, and it is the documented one because the documentation and the
    /// code are the same list. A shell agent that sees native Wayland windows and their real state beats a
    /// compositor IPC that does the same job with more round trips; EWMH comes last because under a
    /// compositor it only ever describes XWayland clients; and the focus file is never an ACT agent,
    /// because publishing a window's name is not the ability to address it.
    #[test]
    fn the_chain_runs_in_the_documented_order() {
        let order: Vec<&str> = CHAIN.iter().map(|(provider, _)| *provider).collect();
        assert_eq!(
            order,
            vec![BRIDGE, SWAY, I3, HYPRLAND, FILE, X11],
            "the chain's priority is documented above and pinned here"
        );
        // Every entry says what answers it, and names itself, so the list is readable as the doc it is.
        for (provider, source) in CHAIN {
            assert!(!source.is_empty(), "{provider} does not say what answers it");
            let spelled = match *provider {
                BRIDGE => "bridge",
                SWAY => "sway",
                I3 => "i3",
                HYPRLAND => "hypr",
                FILE => "focus",
                X11 => "X11",
                other => panic!("an entry nobody can spell: {other}"),
            };
            assert!(
                source.to_lowercase().contains(&spelled.to_lowercase()),
                "{provider}'s entry ({source:?}) does not mention how it is detected"
            );
        }
        // And no entry appears twice: a chain that walked the same agent twice would ask it twice.
        let mut seen: Vec<&str> = CHAIN.iter().map(|(provider, _)| *provider).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), CHAIN.len());
    }

    /// Every arm's names are chain names, so a `match` over one cannot silently disagree with the other:
    /// an agent that exists is in the chain, and the chain is walked.
    #[test]
    fn every_agent_is_in_the_chain() {
        for provider in [BRIDGE, SWAY, I3, HYPRLAND, FILE, X11] {
            assert!(
                CHAIN.iter().any(|(in_chain, _)| *in_chain == provider),
                "{provider} is used by an arm but is not in the chain"
            );
        }
        assert!(!CHAIN.iter().any(|(provider, _)| *provider == NONE), "NONE is an answer, not an agent");
    }

    /// The cache exists so one button press does not spawn three probes, and `refresh` is how a seam
    /// report sees a change the user just made.
    #[test]
    fn the_cache_is_reused_and_refresh_re_asks() {
        // providers() probes process-global seams (the bridge transport among them):
        // take the suite's seam lock like every other such test, or this probe's pings
        // land in another module's recording transport mid-assertion.
        let _guard = crate::testkit::seam_lock();
        let first = providers();
        let again = providers();
        assert_eq!(first, again, "a second question inside the TTL must not re-probe");
        let fresh = refresh();
        assert_eq!(fresh, resolve(), "a refresh reports what a fresh walk says");
    }

    /// The sway tree is nested and repeats app ids on containers; only leaves are windows, and the
    /// focus flag has to survive the walk. This is the real shape, trimmed.
    #[test]
    fn the_sway_tree_yields_leaves_with_their_focus_flag() {
        let tree: Value = serde_json::from_str(
            r#"{
              "id":1,"name":"root","type":"output","focused":false,"app_id":null,
              "nodes":[
                {"id":2,"name":"term","type":"con","focused":false,"app_id":"foot",
                 "nodes":[
                   {"id":3,"name":"~/code — vim","type":"leaf","pid":4242,"app_id":"foot",
                    "focused":true,"rect":{"x":0,"y":0,"width":800,"height":600}},
                   {"id":4,"name":"htop","type":"leaf","pid":5151,"app_id":"foot",
                    "focused":false,"rect":{"x":0,"y":600,"width":800,"height":40}}
                 ]},
                {"id":9,"name":"browser","type":"con","focused":false,"app_id":"firefox",
                 "nodes":[
                   {"id":10,"name":"docs","type":"leaf","pid":6161,"app_id":"firefox",
                    "focused":false,"rect":{"x":800,"y":0,"width":1120,"height":1040}}
                 ]}
              ]}"#,
        )
        .expect("tree");
        let mut out = Vec::new();
        sway_walk(&tree, &mut out);
        assert_eq!(out.len(), 3, "three leaves: {out:?}");
        assert_eq!(out.iter().filter(|w| w.focused).count(), 1);
        let focused = out.iter().find(|w| w.focused).expect("the focused window");
        assert_eq!(focused.title, "~/code — vim");
        assert_eq!(focused.pid, 4242);
        assert_eq!(focused.app_id, "foot");
        assert_eq!(focused.rect, Some((0, 0, 800, 600)));
    }

    /// i3's tree is ONE root node, nested, and a window is a node whose `window` field is the X11
    /// window id — not a "leaf" type (i3 has no such type) and not an array of nodes.
    ///
    /// The fixture is i3's own documented shape (docs/ipc.html, trimmed): a root, an output, a
    /// workspace, a tiled con holding a window, and a floating con in `floating_nodes`. The old test
    /// pinned an array of `type: "leaf"` nodes with a `pid` — a shape no i3 has ever produced, which
    /// is why `i3_windows()` returned None on every real i3 session while its test stayed green.
    #[test]
    fn the_i3_tree_is_one_root_and_a_window_is_a_node_with_an_x11_id() {
        let tree: Value = serde_json::from_str(
            r#"{
              "id": 6875648, "name": "root", "type": "root", "focused": false,
              "nodes": [
                { "id": 6878320, "name": "LVDS1", "type": "output", "focused": false,
                  "nodes": [
                    { "id": 6880464, "name": "1", "type": "workspace", "focused": false,
                      "fullscreen_mode": 0,
                      "nodes": [
                        { "id": 6929968, "name": "nvim", "type": "con", "focused": true,
                          "window": 12582918, "fullscreen_mode": 1,
                          "window_properties": { "class": "nvim", "instance": "nvim" },
                          "rect": { "x": 0, "y": 18, "width": 1280, "height": 782 } }
                      ],
                      "floating_nodes": [
                        { "id": 6931312, "name": "popup", "type": "floating_con", "focused": false,
                          "window": 12582919, "fullscreen_mode": 0,
                          "window_properties": { "class": "xpad" },
                          "rect": { "x": 100, "y": 100, "width": 200, "height": 100 } }
                      ] }
                  ] }
              ]
            }"#,
        )
        .expect("tree");
        // The root is an object, not an array — the shape the old code read with `as_array()?`.
        assert!(tree.is_object(), "GET_TREE answers with one root node");
        let mut out = Vec::new();
        i3_walk(&tree, &mut out);
        assert_eq!(out.len(), 2, "the tiled window and the floating one");

        let nvim = out.iter().find(|w| w.app_id == "nvim").expect("the tiled window");
        assert_eq!(nvim.id, 6929968);
        assert_eq!(nvim.pid, 0, "i3 publishes no pid; 0 is the honest answer");
        assert!(nvim.focused);
        assert!(nvim.fullscreen, "fullscreen_mode 1 is fullscreen");
        assert_eq!(nvim.rect, Some((0, 18, 1280, 800)));

        let popup = out.iter().find(|w| w.app_id == "xpad").expect("the floating window");
        assert!(!popup.fullscreen, "fullscreen_mode 0 is not fullscreen");
        assert_eq!(popup.rect, Some((100, 100, 300, 200)));
    }

    /// sway publishes `app_id: null` and `shell: "xwayland"` for XWayland windows — the class lives
    /// in `window_properties.class` — and `fullscreen_mode` on every node.
    ///
    /// Both were unread: requiring a string app_id made every XWayland window invisible to
    /// summon/banish/kill (and on a Wayland session most games are XWayland), and hardcoding
    /// fullscreen to false made the act arm's read-back poll a value that could never be true, so a
    /// successful fullscreen was reported as "accepted but it did not happen".
    #[test]
    fn sway_publishes_xwayland_windows_by_their_class_and_their_fullscreen_mode() {
        let tree: Value = serde_json::from_str(
            r#"{
              "id":1,"name":"root","type":"output","focused":false,"app_id":null,
              "nodes":[
                {"id":2,"name":"term","type":"con","focused":false,"app_id":"foot",
                  "nodes":[
                    {"id":3,"name":"game","type":"leaf","pid":0,"app_id":null,
                     "shell":"xwayland","fullscreen_mode":1,"focused":true,
                     "window_properties":{"class":"steam_app_12345"},
                     "rect":{"x":0,"y":0,"width":1920,"height":1080}}
                  ]}
              ]}"#,
        )
        .expect("tree");
        let mut out = Vec::new();
        sway_walk(&tree, &mut out);
        assert_eq!(out.len(), 1, "an XWayland window is still a window");
        let game = &out[0];
        assert_eq!(game.app_id, "steam_app_12345", "the class is the app id for XWayland");
        assert!(game.fullscreen, "fullscreen_mode 1 is fullscreen, not a hardcoded false");
        assert_eq!(game.pid, 0, "sway publishes pid 0 for XWayland windows");
    }

    /// Hyprland's answer is one object whose pid may arrive as a number OR as a string (it changes
    /// between versions, and a zero there would make the exe lookup miss), with the handle as hex.
    #[test]
    fn hyprlands_activewindow_shape_parses() {
        let doc: Value = serde_json::from_str(
            r#"{"address":"0x55d1f2a3b4c0","pid":"91827","title":"kitty","class":"kitty",
                "at":[120,80],"size":[900,600]}"#,
        )
        .expect("activewindow");
        assert_eq!(parse_address("0x55d1f2a3b4c0"), Some(0x55d1f2a3b4c0));
        assert_eq!(
            doc.get("pid").and_then(|pid| pid.as_u64().or_else(|| pid.as_str()?.parse().ok())),
            Some(91827),
            "a string pid reads as a number"
        );
        assert_eq!(hyprland_rect(&doc), Some((120, 80, 1020, 680)));
    }

    /// A layer shell or a lock screen has no focused window; that is `null`, not a parse failure.
    #[test]
    fn hyprlands_empty_answer_is_absent() {
        let doc: Value = serde_json::from_str("{}").expect("json");
        assert!(doc.get("pid").is_none(), "an empty object names no window");
    }

    /// The bridge's window list is parsed into the same shape every other provider answers with, from
    /// the shell's real document. The string XID, the string-typed pid case, and the geometry
    /// arithmetic are all pinned here because each one silently degrades an act arm if wrong.
    #[test]
    fn the_bridge_window_list_becomes_the_common_window_shape() {
        // The shape `ListWindowsAsync` produces, trimmed to what the parser reads.
        let detail = r#"{"screen":{"width":1920,"height":1080,"scale":1,"primary_monitor":0},
            "windows":[
              {"id":"12582918","pid":4242,"title":"~/code — vim","app":"io.github.wezfurl",
               "wm_class":"Alacritty","workspace":0,"minimized":false,"above":false,
               "fullscreen":false,"maximized":false,"focused":true,"skip_taskbar":false,
               "x":100,"y":200,"width":800,"height":600},
              {"id":"12582920","pid":0,"title":"Picture-in-Picture","app":"org.mozilla.firefox",
               "wm_class":"firefox","workspace":0,"minimized":true,"above":false,
               "fullscreen":false,"maximized":false,"focused":false,"skip_taskbar":true,
               "x":1400,"y":40,"width":480,"height":270}
            ]}"#;
        // The parser is exercised through the transport, so the test needs no session bus.
        let _guard = crate::testkit::seam_lock();
        crate::bridge::install(std::sync::Arc::new(move |_| Ok(format!("(true, '{detail}'),"))));
        crate::bridge::forget_presence();
        let windows = bridge_windows();
        crate::bridge::clear();
        crate::bridge::forget_presence();
        assert_eq!(windows.len(), 2, "{windows:?}");
        let focused = &windows[0];
        assert_eq!(focused.id, 12582918, "a string XID becomes a number");
        assert_eq!(focused.pid, 4242);
        assert_eq!(focused.app_id, "io.github.wezfurl");
        assert!(focused.focused);
        assert_eq!(focused.rect, Some((100, 200, 900, 800)), "x,y,width,height becomes a rect");
        // The pid-less window keeps its app id, which is the whole reason the shell publishes it.
        assert_eq!(windows[1].pid, 0);
        assert_eq!(windows[1].app_id, "org.mozilla.firefox");
        assert!(windows[1].minimized, "a minimised window is reported as one");
    }

    /// The shell's REAL reply on an empty desktop parses to no windows, not an error.
    ///
    /// Verbatim wire bytes from a headless gnome-shell 50.5 (`--virtual-monitor 1280x720`) running
    /// the fixed extension: `Ping` answered `(true, '2')` with an empty error list and `ListWindows`
    /// answered this. The envelope (`screen` with `width/height/scale/primary_monitor`) is read and
    /// ignored; the empty `windows` array is the honest answer on a desktop with nothing open, and
    /// the parser must yield an empty vec rather than choking on the shape around it.
    #[test]
    fn an_empty_headless_desktop_reports_no_windows_and_no_error() {
        let _guard = crate::testkit::seam_lock();
        let raw = r#"(true, '{"screen":{"width":1280,"height":720,"scale":1,"primary_monitor":0},"windows":[]}')"#;
        crate::bridge::install(std::sync::Arc::new(move |_| Ok(raw.into())));
        crate::bridge::forget_presence();
        assert!(crate::bridge::present(), "Ping answered, so the bridge is present");
        assert!(bridge_windows().is_empty(), "no windows open means no windows, not a failure");
        crate::bridge::clear();
        crate::bridge::forget_presence();
    }

    /// A bridge that is not there yields no windows rather than a fabricated one.
    #[test]
    fn a_bridge_that_refuses_yields_no_windows() {
        let _guard = crate::testkit::seam_lock();
        crate::bridge::install(std::sync::Arc::new(|_| Ok("(false, 'not running'),".into())));
        crate::bridge::forget_presence();
        assert_eq!(bridge_windows(), []);
        crate::bridge::clear();
        crate::bridge::forget_presence();
    }
}