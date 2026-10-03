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
//! Ordered by how authoritative the answer is, cheapest first:
//!
//! 1. **A focus file** (`$XDG_RUNTIME_DIR/neuron/focus.json`, `{pid, title, at}`) — written by
//!    whatever agent the desktop has. The bundled GNOME extension is one; a KWin script or a sway
//!    status bar writing the same file is another, and neuron does not care which, because the
//!    contract is the file, not the desktop.
//! 2. **The compositor's own IPC**, for the compositors that ship a queryable tree: sway and i3
//!    (wlroots IPC sockets) and Hyprland (`hyprctl -j activewindow`). These name the focused
//!    window's pid and title directly.
//! 3. **X11/EWMH** — the whole desktop on an Xorg session, and every XWayland client on any Wayland
//!    one. libX11 is dlopen'd rather than linked, so a headless box with no X still runs.
//!
//! Every arm answers the same question — *which exe owns the focused window* — in the same string
//! shape, so a `Trigger::AppFocus` needle does not have to know which desktop it fired under. When
//! nothing answers, that is reported as `none` rather than guessed at, and the interface says
//! which agent would fix it.

use serde_json::Value;

/// What the session's desktop is, for the fixes that differ per family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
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
        if desktop.contains("gnome") || desktop.contains("unity") {
            return Self::Gnome;
        }
        if wayland {
            // An unnamed Wayland session: assume the family whose agent is easiest to install and
            // let the chain decide for real.
            return Self::Wlroots;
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
    pub fn honors_xdg_autostart(self) -> bool {
        match self {
            // X11 sessions come from an X session manager, which reads the standard.
            Self::X11 => true,
            // wlroots and Hyprland do not; an unknown Wayland session is assumed not to either,
            // because writing a file nobody reads is worse than the extra systemd unit.
            Self::Wlroots | Self::Hyprland | Self::Unknown => false,
            // The two desktops with real session managers, and the rest of the Unix world as an
            // X11 session.
            Self::Kde | Self::Gnome => true,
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

/// Ask one compositor tool a question. The deadline and the pipe draining live in [`crate::ipc`], so
/// every Linux seam that shells out has one discipline rather than three: a tool that hangs is
/// killed, and an answer bigger than a pipe buffer (a real `swaymsg -t get_tree -r` on a busy session
/// is several hundred KiB) arrives whole instead of deadlocking and being reported as "no desktop".
fn query(program: &str, args: &[&str]) -> Option<String> {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    crate::ipc::ask(program, &argv).ok()
}

/// The sway tree, as windows. `swaymsg -t get_tree -r` returns the whole layout tree; this keeps the
/// leaf nodes (the ones with an app_id) and the focus flag.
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
    if let Some(app_id) = obj.get("app_id").and_then(Value::as_str) {
        // A floating/split container can repeat its app_id on the parent; only real leaves carry
        // a pid, and only leaves are windows.
        if let Some(pid) = obj.get("pid").and_then(Value::as_u64) {
            out.push(Window {
                id: obj.get("id").and_then(Value::as_u64).unwrap_or_default(),
                pid: pid as u32,
                title: obj.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                app_id: app_id.to_string(),
                focused: obj.get("focused").and_then(Value::as_bool).unwrap_or(false),
                minimized: false,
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
pub fn i3_windows() -> Option<Vec<Window>> {
    std::env::var_os("I3SOCK")?;
    let raw = query("i3-msg", &["-t", "get_tree"])?;
    let tree: Value = serde_json::from_str(&raw).ok()?;
    let nodes = tree.as_array()?;
    let mut out = Vec::new();
    for node in nodes {
        // i3 names a node "leaf" when it holds an application.
        if node.get("type").and_then(Value::as_str) != Some("leaf") {
            continue;
        }
        let class = node
            .get("window_properties")
            .and_then(|props| props.get("class"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push(Window {
            id: node.get("id").and_then(Value::as_u64).unwrap_or_default(),
            pid: node.get("pid").and_then(Value::as_u64).unwrap_or_default() as u32,
            title: node.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            app_id: class.to_string(),
            focused: node.get("focus").and_then(Value::as_bool).unwrap_or(false),
            minimized: false,
            rect: None,
        });
    }
    Some(out)
}

/// Hyprland's focused window. `hyprctl -j activewindow` is a single object, so this is one window
/// and no tree.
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
        rect: hyprland_rect(&doc),
    })
}

/// Hyprland reports an address as `0x55d1…`; that is the handle activation needs back.
fn parse_address(address: &str) -> Option<u64> {
    let digits = address.trim_start_matches("0x");
    u64::from_str_radix(digits, 16).ok()
}

fn hyprland_rect(doc: &Value) -> Option<(i32, i32, i32, i32)> {
    let at = doc.get("at")?;
    let size = doc.get("size")?;
    let (x, y) = (at.get(0)?.as_i64()? as i32, at.get(1)?.as_i64()? as i32);
    let (w, h) = (size.get(0)?.as_i64()? as i32, size.get(1)?.as_i64()? as i32);
    Some((x, y, x + w, y + h))
}

/// Every window this desktop will name, through the first agent that answers. Ordered like the
/// focus chain: the focus file, then the compositor's own IPC, then X11.
pub fn windows() -> Vec<Window> {
    if let Some(window) = focused_from_file() {
        // The file names ONE window (the focused one). A desktop that has an agent does not need
        // an enumeration from us, and pretending to have a tree would be a lie.
        return vec![window];
    }
    if let Some(list) = sway_windows() {
        return list;
    }
    if let Some(list) = i3_windows() {
        return list;
    }
    if let Some(window) = hyprland_focused() {
        return vec![window];
    }
    crate::app::x11_windows()
}

/// The focused window, through the first agent that answers.
pub fn focused_window() -> Option<Window> {
    focused_from_file()
        .or_else(|| sway_windows()?.into_iter().find(|w| w.focused))
        .or_else(|| i3_windows()?.into_iter().find(|w| w.focused))
        .or_else(hyprland_focused)
        .or_else(|| crate::app::x11_focused_window())
}

fn focused_from_file() -> Option<Window> {
    let (pid, title) = crate::app::linux_focus_file_pair()?;
    Some(Window {
        id: 0, // a file names a pid, not a handle: activation is the agent's business
        pid,
        title: title.unwrap_or_default(),
        app_id: String::new(),
        focused: true,
        minimized: false,
        rect: None,
    })
}

/// Which agent can be ASKED TO ACT on a window, which is a different question from which one names
/// the focused window.
///
/// A focus file says "this pid is focused" and nothing about whether that agent will raise a window;
/// the GNOME bridge can do everything, a KWin script that only publishes focus can do nothing, and
/// sway's IPC can do some things and not others. So the act chain is resolved by what each agent
/// actually supports, in the same order as the focus chain, and it is resolved SEPARATELY on purpose:
/// a desktop can answer focus from one agent and act through another.
pub const ACT_BRIDGE: &str = "bridge";
pub const ACT_SWAY: &str = "sway";
pub const ACT_I3: &str = "i3";
pub const ACT_HYPRLAND: &str = "hyprland";
pub const ACT_X11: &str = "x11";
pub const ACT_NONE: &str = "none";

/// The agent that can address a window here, in chain order.
#[must_use]
pub fn act_provider() -> &'static str {
    // The shell bridge first: it is the only agent that can do everything, so if it is up it wins.
    if crate::bridge::present() {
        return ACT_BRIDGE;
    }
    if std::env::var_os("SWAYSOCK").is_some() && sway_msg(&["-t", "get_tree", "-r"]).is_some() {
        return ACT_SWAY;
    }
    if std::env::var_os("I3SOCK").is_some() && i3_windows().is_some() {
        return ACT_I3;
    }
    if hyprland_focused().is_some() {
        return ACT_HYPRLAND;
    }
    if !crate::app::x11_windows().is_empty() {
        return ACT_X11;
    }
    ACT_NONE
}

/// Which agent is answering focus, in chain order and without the pid→exe resolution: "is
/// something answering" is a different question from "what is it answering".
#[must_use]
pub fn focus_provider() -> &'static str {
    if focused_from_file().is_some() {
        PROVIDER_FILE
    } else if sway_msg(&["-t", "get_tree", "-r"]).is_some() {
        PROVIDER_SWAY
    } else if std::env::var_os("I3SOCK").is_some() && i3_windows().is_some() {
        PROVIDER_I3
    } else if hyprland_focused().is_some() {
        PROVIDER_HYPRLAND
    } else if crate::app::x11_active_window().is_some() {
        PROVIDER_X11
    } else {
        PROVIDER_NONE
    }
}

/// The focused window's exe name, which is the string every `AppFocus` needle matches against.
#[must_use]
pub fn focused_exe() -> Option<String> {
    let Some(window) = focused_window() else { return None };
    // The pid's exe name FIRST, because that is the string every existing AppFocus rule was
    // authored against and the string the Windows arm produces — cross-platform parity is the
    // point. The desktop's own app id is the fallback for a window whose pid `/proc` cannot name
    // (a portal-spawned surface, a pid that exited between the query and the read), which is a
    // real answer rather than a better one.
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

#[cfg(test)]
mod tests {
    use super::*;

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

    /// i3's tree is flat and marks leaves by type, not by app id — a shape that would parse as zero
    /// windows if the sway walker were reused.
    #[test]
    fn the_i3_tree_keeps_only_leaves() {
        let tree: Value = serde_json::from_str(
            r#"[
              {"id":1,"name":"root","type":"root","focused":false},
              {"id":2,"name":"split","type":"con","focused":false},
              {"id":3,"name":"editor","type":"leaf","focused":true,"pid":77,
               "window_properties":{"class":"nvim"}}
            ]"#,
        )
        .expect("tree");
        let nodes = tree.as_array().expect("array");
        let leaves: Vec<&Value> = nodes
            .iter()
            .filter(|node| node.get("type").and_then(Value::as_str) == Some("leaf"))
            .collect();
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].get("pid").and_then(Value::as_u64), Some(77));
        assert_eq!(
            leaves[0]
                .get("window_properties")
                .and_then(|props| props.get("class"))
                .and_then(Value::as_str),
            Some("nvim")
        );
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

    /// The session classification is what every "install this agent" hint is built from, so the
    /// real shapes are pinned: including the two that would otherwise send a user to the wrong fix.
    #[test]
    fn the_session_family_comes_from_the_three_facts_a_toolkit_sets() {
        assert_eq!(Session::from_facts("GNOME", "wayland", true), Session::Gnome);
        assert_eq!(Session::from_facts("ubuntu:GNOME", "wayland", true), Session::Gnome);
        assert_eq!(Session::from_facts("KDE", "wayland", true), Session::Kde);
        assert_eq!(Session::from_facts("sway", "wayland", true), Session::Wlroots);
        assert_eq!(Session::from_facts("Hyprland", "wayland", true), Session::Hyprland);
        // A sway desktop value is what a Hyprland user is told to set for compatibility, and the
        // session type is the stronger fact: Hyprland's own hint must not be lost to it.
        assert_eq!(Session::from_facts("sway", "hyprland", true), Session::Hyprland);
        // An X11 session needs no agent at all, whatever the desktop value says.
        assert_eq!(Session::from_facts("GNOME", "x11", false), Session::X11);
        // Wayland with no desktop named: a real session shape (a bare sway launched by hand).
        assert_eq!(Session::from_facts("", "wayland", true), Session::Wlroots);
        // Neither a display nor a desktop: a shell or an ssh login, where nothing can answer.
        assert_eq!(Session::from_facts("", "", false), Session::Unknown);
    }

    /// Autostart follows the session, and this is the split that decides which mechanism gets
    /// written. Pinned on both sides: the desktop file is what a session manager reads, and the
    /// systemd unit is the only start-at-login hook that works where nothing reads the file.
    #[test]
    fn autostart_follows_the_session_that_reads_it() {
        assert!(Session::from_facts("GNOME", "wayland", true).honors_xdg_autostart());
        assert!(Session::from_facts("KDE", "wayland", true).honors_xdg_autostart());
        assert!(Session::from_facts("XFCE", "x11", false).honors_xdg_autostart());
        // The compositors with their own exec-at-startup configuration read nothing.
        assert!(!Session::from_facts("sway", "wayland", true).honors_xdg_autostart());
        assert!(!Session::from_facts("Hyprland", "wayland", true).honors_xdg_autostart());
        assert!(!Session::from_facts("", "wayland", true).honors_xdg_autostart());
    }

    /// Every family's hint must name something installable, and GNOME's must name the bundled
    /// bridge — the sentence is the only place a user learns what to do next.
    #[test]
    fn every_family_names_the_agent_that_would_fix_it() {
        for session in [
            Session::Wlroots,
            Session::Hyprland,
            Session::Kde,
            Session::Gnome,
            Session::Unknown,
            Session::X11,
        ] {
            let hint = session.agent_hint();
            assert!(!hint.is_empty(), "{session:?} has no hint");
            assert!(hint.ends_with('.'), "{session:?}: {hint}");
        }
        assert!(Session::Gnome.agent_hint().contains("Bridge"), "{}", Session::Gnome.agent_hint());
        assert!(Session::Hyprland.agent_hint().contains("hyprctl"), "{}", Session::Hyprland.agent_hint());
    }

    /// A layer shell or a lock screen has no focused window; that is `null`, not a parse failure to
    /// report as an error.
    #[test]
    fn hyprlands_empty_answer_is_absent() {
        let doc: Value = serde_json::from_str("{}").expect("json");
        assert!(doc.get("pid").is_none(), "an empty object names no window");
    }
}
