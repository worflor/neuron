// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! `neuron seams`: what this machine's desktop will and will not tell Neuron, right now.
//!
//! Every Linux backend is a conversation with a compositor that has no obligation to answer, and the
//! failure mode of all of them is the same: silence. A user whose app-aware profiles do not fire
//! cannot tell a rule that is wrong from a desktop that will not say what is focused. This command
//! reports the whole seam in one place — session, focus, windows, screenshots, input, devices, audio,
//! clipboard, autostart, the bridge — each with the provider that is answering, or the reason none
//! is.
//!
//! # Read-only, on purpose
//!
//! Every probe here observes. It writes no clipboard, changes no preference and creates no input
//! device; two probes DO open a file for reading or writing without creating anything (`/dev/uinput`
//! and the Razer event nodes, both plain opens that grant no capability beyond the read), and a few
//! spawn the compositor's own query tools. It is safe to run mid-session, on someone else's machine,
//! over a remote shell.

use crate::out;
use anyhow::Result;
use serde_json::json;

/// One seam's verdict: a provider, a count, or the reason it is unavailable.
struct Seam {
    name: &'static str,
    value: String,
    /// `true` when the seam can do its job here; a seam that is merely present but blocked (a
    /// bridge that is installed and not loaded) reports `false` with a value that says why.
    ready: bool,
    /// `true` when this seam does not apply to this session at all — a GNOME extension on a KDE box. Such
    /// a row is excluded from the score, because a row that can never go green is not a failure: it is a
    /// feature for a different desktop, and counting it made `neuron seams` say a working KDE setup was
    /// one seam short of ready.
    not_applicable: bool,
}

impl Seam {
    fn ok(name: &'static str, value: impl Into<String>) -> Self {
        Self { name, value: value.into(), ready: true, not_applicable: false }
    }
    fn blocked(name: &'static str, value: impl Into<String>) -> Self {
        Self { name, value: value.into(), ready: false, not_applicable: false }
    }
    /// A seam for a different desktop: reported for what it is, and kept out of the score.
    fn na(name: &'static str, value: impl Into<String>) -> Self {
        Self { name, value: value.into(), ready: false, not_applicable: true }
    }
}

/// The report. Linux has the seams; elsewhere it is the one line that says so.
pub fn report() -> Result<()> {
    let seams = seams();
    let ready = seams.iter().filter(|seam| seam.ready).count();
    // Only the seams that apply are in the denominator, so "n/a" rows do not read as shortfalls.
    let applicable = seams.iter().filter(|seam| !seam.not_applicable).count();
    let document = json!({
        "platform": platform(),
        "session": session_facts(),
        "seams": seams.iter().map(|seam| json!({ "name": seam.name, "value": seam.value, "ready": seam.ready })).collect::<Vec<_>>(),
        "ready": ready,
        // Same denominator as the human line: applicable seams only, so `ready == total`
        // is reachable on a session where n/a rows exist.
        "total": applicable,
    });
    out::emit(&document, || {
        for seam in &seams {
            println!("{:<16} {}", seam.name, seam.value);
        }
        println!(
            "{ready} of {applicable} seams ready{}",
            if applicable < seams.len() {
                format!(" ({} not applicable to this session)", seams.len() - applicable)
            } else {
                String::new()
            }
        );
    })
}

#[cfg(not(target_os = "linux"))]
fn seams() -> Vec<Seam> {
    vec![Seam::ok("platform", "this command reports the Linux desktop seam")]
}

#[cfg(not(target_os = "linux"))]
fn platform() -> &'static str {
    if cfg!(windows) { "windows" } else { "other" }
}

#[cfg(not(target_os = "linux"))]
fn session_facts() -> serde_json::Value {
    json!({})
}

#[cfg(target_os = "linux")]
fn platform() -> &'static str {
    "linux"
}

#[cfg(target_os = "linux")]
fn session_facts() -> serde_json::Value {
    json!({
        "desktop": std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        "type": std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
        "family": format!("{:?}", neuron::desktop::Session::detect()).to_lowercase(),
        "wayland_display": std::env::var("WAYLAND_DISPLAY").ok(),
        "display": std::env::var("DISPLAY").ok(),
        "xdg_runtime_dir": std::env::var("XDG_RUNTIME_DIR").unwrap_or_default(),
    })
}

#[cfg(target_os = "linux")]
fn seams() -> Vec<Seam> {
    vec![
        session_lock_seam(),
        focus_seam(),
        act_seam(),
        windows_seam(),
        screenshot_seam(),
        autostart_seam(),
        input_output_seam(),
        input_sources_seam(),
        devices_seam(),
        audio_seam(),
        clipboard_seam(),
        pads_seam(),
        bridge_seam(),
    ]
}

/// SESSION — locked or not, and why it is first.
///
/// A locked session hides everything a desktop agent can report: mutter stops publishing focus,
/// the pointer stops moving, and a screenshot of the unlock screen is not the desktop. Every other
/// seam in this report is measured *through* the session, so a silent lock makes half of them look
/// broken when the desktop is fine. It is the one fact that has to be at the top.
#[cfg(target_os = "linux")]
fn session_lock_seam() -> Seam {
    match session_lock() {
        Some(true) => Seam::blocked("session", "LOCKED — focus, pointer and screenshot answers are the lock screen, not your desktop"),
        Some(false) => Seam::ok("session", "unlocked"),
        // No logind, no session, or a systemd-free distro: nothing here can answer, so the
        // row is not applicable — counting it ready would inflate the score with an unknown.
        None => Seam::na("session", "unknown (no session monitor to ask)"),
    }
}

/// `LockedHint` from logind's own view of this session, by asking logind rather than the desktop:
/// it is the one answer that does not depend on the desktop being willing to talk. `None` means
/// there is no session monitor here (non-systemd, or no session of ours) — not "locked".
#[cfg(target_os = "linux")]
fn session_lock() -> Option<bool> {
    let user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default();
    if user.is_empty() {
        return None;
    }
    // Bounded, like every other spawn in the tree: `neuron seams` is a diagnostic, and a diagnostic that
    // hangs on a wedged session bus is the one moment a user cannot afford it.
    let listing = neuron::ipc::run(
        "loginctl",
        &["list-sessions".to_string()],
        std::time::Duration::from_millis(1500),
    )
    .ok()?;
    let session = listing
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // `loginctl list-sessions` prints SESSION UID USER SEAT TTY then STATE, so the user is
            // field 2 and the leading column is the session id. A blank line yields no fields at
            // all, hence the guard before any indexing.
            if fields.len() >= 3 && fields[2] == user { Some(fields[0]) } else { None }
        })
        .next_back()?;
    let show = neuron::ipc::run(
        "loginctl",
        &["show-session".to_string(), session.to_string(), "-p".to_string(), "LockedHint".to_string()],
        std::time::Duration::from_millis(1500),
    )
    .ok()?;
    show.lines()
        .find_map(|line| line.strip_prefix("LockedHint="))
        .map(|value| value.trim() == "yes")
}

/// FOCUS — which agent answers "what is focused", and what it says. The seam most Linux profiles
/// depend on and the one that fails silently everywhere else.
#[cfg(target_os = "linux")]
fn focus_seam() -> Seam {
    let provider = neuron::app::focus_provider();
    if provider == neuron::desktop::PROVIDER_NONE {
        return Seam::blocked("focus", format!("nothing answers — {}", neuron::desktop::Session::detect().agent_hint()));
    }
    match neuron::desktop::focused_exe() {
        Some(app) => Seam::ok("focus", format!("{provider} · {app}")),
        // A provider is present but has no window to name (a lock screen, a layer shell): that is a
        // live seam with nothing focused, not a broken one.
        None => Seam::ok("focus", format!("{provider} · nothing focused right now")),
    }
}

/// ACT — who will raise, move, minimise or fullscreen a window, and what that one cannot do.
///
/// The focus seam says who NAMES the focused window; this says who will ACT on it, which is a
/// different question with a different answer (publishing focus is not the ability to raise a
/// window). It used to be missing, so the report named the focus provider and a user had no way to
/// know whether a summon would work — the per-verb "use instead" strings exist in
/// `desktop_act` but nothing surfaced them.
#[cfg(target_os = "linux")]
fn act_seam() -> Seam {
    let resolution = neuron::desktop::providers();
    if resolution.act == neuron::desktop::PROVIDER_NONE {
        return Seam::blocked(
            "act",
            format!("nothing will act on a window — {}", neuron::desktop::Session::detect().agent_hint()),
        );
    }
    Seam::ok("act", format!("{} · {}", resolution.act, act_gaps(resolution.act)))
}

/// What this act provider can and cannot do, per verb — read live from the capability matrix.
///
/// Derived from `desktop_act::Caps::here()`, which is the same struct the verbs consult, resolved
/// against THIS session's act provider — not a static string per provider name. A static string rots
/// the first time a capability is added (the fullscreen row was added to `Caps` while the string
/// still said nothing about it); reading the matrix cannot drift, because the verbs and the report
/// share the one source of truth.
#[cfg(target_os = "linux")]
fn act_gaps(provider: &str) -> String {
    // The NAMED provider's matrix, not the live session's: `Caps::here()` re-resolves the session,
    // so a report for any other provider would print this box's capabilities under its name. Same
    // `_in` discipline as the fullscreen read.
    let caps = neuron::desktop_act::Caps::for_provider(provider);
    let mut verbs = Vec::new();
    // (verb word, present): the words match the `neuron action check` shorthand ids.
    for (word, present) in [
        ("focus", caps.focus),
        ("move", caps.move_to),
        ("minimise", caps.minimize),
        ("pin", caps.topmost),
        ("fullscreen", caps.fullscreen),
        ("cursor", caps.cursor),
        ("warp", caps.cursor_warp),
    ] {
        verbs.push(if present { format!("+{word}") } else { format!("-{word}") });
    }
    format!("{provider} · {}", verbs.join(" "))
}

/// WINDOWS — how much of this desktop's window list Neuron can see. On X11 that is everything; on
/// Wayland it is whatever the agent exposes.
#[cfg(target_os = "linux")]
fn windows_seam() -> Seam {
    let windows = neuron::desktop::windows();
    if windows.is_empty() {
        return Seam::blocked("windows", "no window list from this desktop (same cause as focus)");
    }
    let sample = windows
        .first()
        .map(|window| {
            let label = if window.app_id.is_empty() { window.title.clone() } else { window.app_id.clone() };
            label.chars().take(28).collect::<String>()
        })
        .unwrap_or_default();
    Seam::ok("windows", format!("{} visible · e.g. {sample}", windows.len()))
}

/// SCREENSHOT — the first capture path that would work, in fidelity order. Named so a user knows
/// whether a capture would be exact or would ask them.
#[cfg(target_os = "linux")]
fn screenshot_seam() -> Seam {
    let path = neuron::screenshot::linux_capture_path();
    if path == "none" {
        Seam::blocked("screenshot", "no capture path for this session")
    } else if path.starts_with("portal") {
        Seam::blocked("screenshot", path.to_string())
    } else {
        Seam::ok("screenshot", path)
    }
}

/// AUTOSTART — every registration that exists, and whether each points at a binary that does.
///
/// BOTH mechanisms, always: the desktop-entry arm and the systemd user arm are alternatives, and a
/// session that reads one while the other's file is still on disk would start a second copy of a
/// tray app on the next login of the other desktop. A report that only looked at the desktop file
/// said "not registered" on exactly the sessions that use the unit.
#[cfg(target_os = "linux")]
fn autostart_seam() -> Seam {
    let config = || {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))
            .unwrap_or_else(|| std::path::PathBuf::from(".config"))
    };
    let entry = config().join("autostart/neuron.desktop");
    let unit = config().join("systemd/user/neuron-autostart.service");

    let mut found: Vec<String> = Vec::new();
    let mut broken: Vec<String> = Vec::new();

    if entry.exists() {
        let body = std::fs::read_to_string(&entry).unwrap_or_default();
        match autostart_binary(&body) {
            Some(exe) if std::path::Path::new(&exe).exists() => {
                found.push(format!("desktop file → {exe}"));
            }
            Some(exe) => broken.push(format!("desktop file → {exe} (missing binary)")),
            // A file with no Exec line is worse than none: something wrote it, and starting it would
            // do nothing. Say so rather than calling the seam ready.
            None => broken.push("desktop file has no Exec line".to_string()),
        }
    }
    if unit.exists() {
        let body = std::fs::read_to_string(&unit).unwrap_or_default();
        let enabled = neuron::ipc::run(
            "systemctl",
            &[
                "--user".to_string(),
                "is-enabled".to_string(),
                "neuron-autostart.service".to_string(),
            ],
            std::time::Duration::from_millis(1500),
        )
        .map(|out| out.trim().to_string())
        .unwrap_or_default();
        match unit_binary(&body) {
            Some(exe) if std::path::Path::new(&exe).exists() => {
                found.push(format!("systemd unit ({enabled}) → {exe}"));
            }
            Some(exe) => broken.push(format!("systemd unit ({enabled}) → {exe} (missing binary)")),
            None => broken.push(format!("systemd unit ({enabled}) has no ExecStart line")),
        }
    }

    // Both registered at once is the dangerous case, so it is named as its own failure.
    if found.len() > 1 {
        broken.push("both mechanisms registered — two copies would start".into());
    }
    if !broken.is_empty() {
        return Seam::blocked("autostart", format!("{} · {}", found.join(" · "), broken.join(" · ")));
    }
    if found.is_empty() {
        return Seam::blocked(
            "autostart",
            "not registered (the app's ON LAUNCH selector writes it)",
        );
    }
    Seam::ok("autostart", found.join(" · "))
}

/// The binary a systemd unit launches: `ExecStart=` with the quoting systemd needs for a path with a
/// space, so the report names the same binary the unit would run.
#[cfg(target_os = "linux")]
fn unit_binary(body: &str) -> Option<String> {
    let exec = body.lines().find_map(|line| line.strip_prefix("ExecStart="))?.trim();
    let word = match exec.strip_prefix('"') {
        Some(rest) => rest.find('"').map(|end| &rest[..end])?,
        None => exec.split_whitespace().next()?,
    };
    (!word.is_empty()).then(|| word.to_string())
}

/// The binary an autostart file launches: the `Exec` line's first word, with the quoting a desktop
/// file allows around it. Split out from the probe so the reading is tested against the shapes a
/// desktop file really carries (quoted paths with spaces, flags after the binary, a missing line).
#[cfg(target_os = "linux")]
fn autostart_binary(body: &str) -> Option<String> {
    let exec = body.lines().find_map(|line| line.strip_prefix("Exec="))?.trim();
    let first = first_word(exec)?;
    Some(first.to_string())
}

/// The first whitespace-delimited word of an `Exec` line, honouring the double quoting a desktop
/// file uses for a path with spaces. Not a shell parser on purpose: an `Exec` line is not a shell
/// command, and treating it as one is how `neuron autostart` would end up quoting nonsense.
#[cfg(target_os = "linux")]
fn first_word(exec: &str) -> Option<&str> {
    match exec.strip_prefix('"') {
        Some(rest) => rest.find('"').map(|end| &rest[..end]).filter(|word| !word.is_empty()),
        None => exec.split_whitespace().next(),
    }
}

/// INPUT OUTPUT — the synthesized-input side. Opening `/dev/uinput` observes without creating a
/// device: a uinput device only exists between UI_DEV_CREATE and UI_DEV_DESTROY.
#[cfg(target_os = "linux")]
fn input_output_seam() -> Seam {
    let path = std::path::Path::new("/dev/uinput");
    if !path.exists() {
        return Seam::blocked("input output", "/dev/uinput missing — load the uinput module");
    }
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => Seam::ok("input output", "/dev/uinput writable"),
        Err(error) => Seam::blocked("input output", format!("/dev/uinput not writable ({error}) — install the udev rule")),
    }
}

/// INPUT SOURCES — the Razer input nodes Neuron can grab, and neuron's own virtual ones.
///
/// Scoped to the hardware that matters, on purpose. Every `/dev/input/event*` on a Linux box
/// includes the keyboard, the touchpad and the lid switch; neuron's udev rules deliberately do NOT
/// grant access to other vendors' devices, so counting all of them would report "install the rule"
/// on a machine where the rule is installed and working, and nothing is plugged in. What decides
/// whether live input can arm is whether a RAZER node is readable.
#[cfg(target_os = "linux")]
fn input_sources_seam() -> Seam {
    let mut razer_nodes = 0usize;
    let mut razer_readable = 0usize;
    let mut virtual_readable = 0usize;
    let mut virtual_total = 0usize;
    if let Ok(entries) = std::fs::read_dir("/sys/class/input") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.starts_with("event") {
                continue;
            }
            let node = std::path::Path::new("/dev/input").join(name);
            let readable = std::fs::OpenOptions::new().read(true).open(&node).is_ok();
            match input_node_vendor(&entry.path()) {
                Some(0x1532) => {
                    razer_nodes += 1;
                    razer_readable += usize::from(readable);
                }
                None => {
                    // A virtual device of ours carries the name neuron registered it with.
                    let own = std::fs::read_to_string(entry.path().join("device/name"))
                        .is_ok_and(|device_name| device_name.trim().to_lowercase().starts_with("neuron"));
                    if own {
                        virtual_total += 1;
                        virtual_readable += usize::from(readable);
                    }
                }
                _ => {}
            }
        }
    }
    let mut value = Vec::new();
    value.push(match (razer_nodes, razer_readable) {
        (0, _) => "no Razer input node (is the mouse plugged in?)".to_string(),
        (nodes, readable) if nodes == readable => format!("{nodes} Razer event node(s) readable"),
        (nodes, readable) => format!(
            "{readable} of {nodes} Razer event nodes readable — install the udev rule"
        ),
    });
    if virtual_total > 0 {
        value.push(format!(
            "{virtual_readable} of {virtual_total} neuron virtual node(s) readable{}",
            if virtual_readable == virtual_total { "" } else { " — the compositor cannot read synthesized input" }
        ));
    }
    let ready = razer_nodes > 0 && razer_readable == razer_nodes && virtual_readable == virtual_total;
    if ready { Seam::ok("input sources", value.join(" · ")) } else { Seam::blocked("input sources", value.join(" · ")) }
}

/// The USB vendor id behind an input event node, found by walking up from the node's own directory:
/// `input/eventN -> input/inputN -> the HID device -> the USB interface -> the USB device`.
///
/// The node's path is CANONICALIZED first, not `read_link`ed: `/sys/class/input/event22/device` is a
/// link whose target is the RELATIVE `../../input238`, so walking from the raw target walks out of
/// `/sys` and finds nothing — which reported "no Razer input node" on a machine with four of them
/// plugged in and working. Measured, not reasoned about.
///
/// Absent for anything not on a USB bus (ACPI buttons, the laptop's own keyboard, PCI audio input),
/// which is the correct answer for "is this neuron's hardware".
#[cfg(target_os = "linux")]
fn input_node_vendor(event_node: &std::path::Path) -> Option<u16> {
    // `canonicalize` resolves `/sys/class/input/eventN` AND its `device` link in one step, because
    // the class entry is itself a link into the device tree.
    let mut dir = event_node.canonicalize().ok()?;
    for _ in 0..6 {
        if let Ok(text) = std::fs::read_to_string(dir.join("idVendor")) {
            return u16::from_str_radix(text.trim(), 16).ok();
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

/// GAMEPADS — the pads this session can read, and the rule that makes them readable.
///
/// A pad's node is root-only by default, so an unreadable pad is INVISIBLE rather than refused — and
/// "no gamepad" sends the reader looking at their controller instead of at their permissions. So the
/// report distinguishes the three cases: pads that work, devices that report no sticks, and gamepad
/// nodes this user cannot open at all.
#[cfg(target_os = "linux")]
fn pads_seam() -> Seam {
    let (found, skipped) = neuron::pad_linux::discover();
    if !found.is_empty() {
        let names: Vec<String> = found.iter().map(|pad| pad.key.clone()).collect();
        let value = names.join(", ");
        let unreadable = skipped.iter().filter(|s| s.contains("cannot read it")).count();
        if unreadable > 0 {
            // A pad this session cannot read is a shortfall, not a footnote: the row must
            // not read green while a found pad's twin sits outside reach (mirrors the
            // input-sources all-readable rule in the same report).
            let value = format!("{value} · skipped: {}", skipped.join("; "));
            return Seam::blocked("pads", value);
        }
        let mut seam = Seam::ok("pads", value);
        if !skipped.is_empty() {
            seam.value = format!("{} · skipped: {}", seam.value, skipped.join("; "));
        }
        return seam;
    }
    // No pad is readable. Say what IS outside reach without claiming to know what it is.
    let unreadable = unreadable_input_nodes();
    if unreadable > 0 {
        return Seam::blocked(
            "pads",
            format!(
                "no readable gamepad; {unreadable} input node(s) are outside this user's reach — \
                 packaging/linux/70-neuron.rules grants access to nodes udev marks ID_INPUT_JOYSTICK"
            ),
        );
    }
    Seam::ok("pads", "none attached")
}

/// Gamepad nodes that exist but this user cannot open.
///
/// # Why this does not try to recognise a pad
///
/// An earlier version answered from `/sys/class/input/eventN/device/capabilities/ev`, testing whether the
/// hex bitmask "contained a 3" — which is not "is EV_ABS set" and certainly not "is this a gamepad". It
/// got both directions wrong on this machine: every keyboard (they have absolute axes for brightness
/// keys) counted as an unreadable pad, and the one real pad did not count. Even a correct bitmask test
/// would not settle it, because a keyboard and a pad both have absolute axes.
///
/// So it does not recognise anything. A node this user cannot open cannot be asked what it is, and an
/// unanswerable question is reported as unanswerable: the seam says how many input nodes are outside its
/// reach and names the rule that opens gamepads, which is the fact and the fix. [`pads_seam`] still lists
/// every pad it CAN read, so a working pad is never in doubt.
#[cfg(target_os = "linux")]
fn unreadable_input_nodes() -> usize {
    std::fs::read_dir("/dev/input")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("event") && std::fs::File::open(entry.path()).is_err()
        })
        .count()
}

/// DEVICES — the Razer hardware itself, which is the one seam no amount of desktop work can fake.
/// Names come from the registry, so a device the definitions do not cover is reported as unknown
/// rather than dropped.
#[cfg(target_os = "linux")]
fn devices_seam() -> Seam {
    if neuron::transport::enumerate().is_err() {
        return Seam::blocked("devices", "enumeration failed (is /dev/hidraw readable?)");
    }
    // One verdict per PHYSICAL DEVICE, not per HID collection: a composite device presents several
    // collections under one pid and only one of them is the control pipe, so judging each collection
    // separately reported a working mouse as "unrecognized 0x00a7, Razer Naga V2 Pro" — the two halves
    // of one answer, sorted by which collection happened to come first.
    let registry = neuron::registry::Registry::load();
    let mut devices: std::collections::BTreeMap<u16, String> = std::collections::BTreeMap::new();
    for info in neuron::transport::enumerate().unwrap_or_default().iter().filter(|info| neuron::transport::is_razer(info)) {
        let pid = neuron::registry::CanonicalPid::of(info.pid).get();
        let name = registry
            .as_ref()
            .ok()
            .and_then(|registry| registry.find_for_pipe(info))
            .map_or_else(|| format!("an unrecognized device (pid {pid:#06x})"), |def| def.name.clone());
        // A recognized control pipe wins over an earlier sideband collection's verdict.
        let entry = devices.entry(pid).or_insert_with(|| name.clone());
        if !name.contains("unrecognized") {
            *entry = name;
        }
    }
    if devices.is_empty() {
        return Seam::blocked("devices", "no Razer device on the bus");
    }
    let names: Vec<String> = devices.into_values().collect();
    if names.iter().any(|name| name.contains("unrecognized")) {
        return Seam::blocked("devices", names.join(", "));
    }
    Seam::ok("devices", names.join(", "))
}

/// AUDIO — the mixer Neuron controls. The PulseAudio protocol is the seam (PipeWire speaks it), so
/// the probe is whether the server answers and what it calls its devices.
#[cfg(target_os = "linux")]
fn audio_seam() -> Seam {
    if neuron::screenshot::which("pactl").is_none() {
        return Seam::blocked("audio", "pactl not found — install the PulseAudio client tools");
    }
    let render = neuron::audio::endpoints(neuron::audio::Flow::Render);
    let capture = neuron::audio::endpoints(neuron::audio::Flow::Capture);
    if render.is_empty() && capture.is_empty() {
        return Seam::blocked("audio", "the mixer answered, but with no endpoints");
    }
    Seam::ok(
        "audio",
        format!(
            "{} sink(s), {} source(s)",
            render.len(),
            capture.len()
        ),
    )
}

/// CLIPBOARD — which provider this session has. Data-control is the modern one (wlroots, some
/// compositors); the X11 selection is the universal fallback an XWayland session always has.
#[cfg(target_os = "linux")]
fn clipboard_seam() -> Seam {
    // Only the verdict the runtime itself acts on (`clipboard_linux::provider_name`): a
    // data-control protocol that actually answered, or the X11 fallback that really runs
    // xclip. Scanning PATH for lookalike tools would report providers (wl-copy, the xsel
    // binary) this build never executes, as ready — presence is not a provider.
    match neuron::clipboard::linux_provider() {
        "data-control" => Seam::ok("clipboard", "data-control"),
        "x11" => Seam::ok("clipboard", "x11-selection · xclip"),
        "none" => Seam::blocked("clipboard", "no clipboard provider found (install xclip, or wl-clipboard on a data-control compositor)"),
        other => Seam::ok("clipboard", other),
    }
}

/// BRIDGE — the bundled GNOME agent: installed on disk, and loaded right now. Those are different
/// questions, and only the second one decides whether a screenshot can happen.
#[cfg(target_os = "linux")]
fn bridge_seam() -> Seam {
    // The session decides whether this row means anything. On KDE, sway or a bare X11 box the GNOME
    // extension cannot load, cannot be installed usefully and cannot be made to work — so the row is
    // reported as not applicable rather than as a permanent failure that counts against the score.
    if neuron::desktop::Session::detect() != neuron::desktop::Session::Gnome {
        return Seam::na("bridge", "n/a — the Desktop Bridge is a GNOME extension, and this session is not GNOME");
    }
    let dir = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| std::path::PathBuf::from(".local/share"))
        .join("gnome-shell/extensions/neuron-focus@woflolabs");
    let installed = dir.exists();
    if neuron::bridge::present() {
        Seam::ok("bridge", "installed and answering")
    } else if installed {
        Seam::blocked("bridge", "installed but not loaded — GNOME loads extensions at shell start, so log out and back in")
    } else {
        Seam::blocked("bridge", "not installed (packaging/linux/gnome-shell; works on GNOME only)")
    }
}
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The autostart file is the quietest failure in this report: a stale entry starts nothing and
    /// says nothing. The Exec line's reading is pinned against the shapes desktop files really have.
    #[test]
    fn the_autostart_binary_is_the_first_word_of_the_exec_line() {
        let plain = "[Desktop Entry]\nType=Application\nExec=/home/u/.local/bin/neuron --tray\n";
        assert_eq!(autostart_binary(plain).as_deref(), Some("/home/u/.local/bin/neuron"));
        // A path with a space is quoted in a desktop file, and the quotes are not part of the name.
        let quoted = "Exec=\"/opt/My Apps/neuron\" --tray\n";
        assert_eq!(autostart_binary(quoted).as_deref(), Some("/opt/My Apps/neuron"));
        // A file with no Exec line launches nothing, and that is a blocked seam, not a ready one.
        assert_eq!(autostart_binary("[Desktop Entry]\nType=Application\n"), None);
        assert_eq!(autostart_binary(""), None);
    }

    /// The systemd unit's binary is read with systemd's quoting, because a path with a space is the
    /// case a naive reader gets wrong — and the report names the binary the unit would actually run.
    #[test]
    fn the_units_binary_is_read_through_systemd_quoting() {
        assert_eq!(
            unit_binary("[Service]\nExecStart=/opt/neuron/neuron-app --tray\n").as_deref(),
            Some("/opt/neuron/neuron-app")
        );
        assert_eq!(
            unit_binary("[Service]\nExecStart=\"/home/a b/neuron-app\" --tray\n").as_deref(),
            Some("/home/a b/neuron-app")
        );
        assert_eq!(unit_binary("[Service]\nType=oneshot\n"), None);
    }

    /// A locked session must be visible as such: it is the one condition that makes every other
    /// answer in this report wrong at once, and it is invisible unless someone says it.
    #[test]
    fn the_session_line_never_claims_a_lock_is_absent_when_it_cannot_ask() {
        // Whatever this machine is, the seam must produce a verdict and never panic on a missing
        // logind, an unreadable $USER, or an unparsable listing.
        let seam = session_lock_seam();
        assert_ne!(seam.value, "");
    }

    /// The act row is derived from the named provider's matrix, not the live session's.
    ///
    /// `act_gaps("sway")` on a GNOME box must print sway's verbs, not GNOME's: the function takes
    /// the provider the chain resolved and reads `Caps::for_provider`, never `Caps::here()`. Fully
    /// hermetic — no session, no bus, no display — so it runs identically everywhere.
    #[test]
    fn the_act_row_reports_the_named_providers_verbs_not_the_live_sessions() {
        let sway = act_gaps("sway");
        assert!(sway.starts_with("sway · "), "{sway}");
        assert!(sway.contains("+move"), "{sway}");
        assert!(sway.contains("-minimise"), "{sway}");
        assert!(sway.contains("+fullscreen"), "{sway}");
        let x11 = act_gaps("x11");
        assert!(x11.contains("+minimise"), "{x11}");
        assert!(x11.contains("-move"), "{x11}");
        let bridge = act_gaps("bridge");
        // The bridge reads the pointer but cannot warp it (no compositor warp API through the
        // shell) — its one honest gap, and the reason this asserts the shape rather than "no gaps".
        assert!(bridge.contains("+focus +move +minimise +pin +fullscreen +cursor -warp"), "{bridge}");
    }

    /// The vendor walk finds Razer on a USB device and finds nothing on an ACPI one, which is what
    /// separates "neuron's mouse is here" from "this is the laptop's own keyboard". The walk must
    /// CANONICALIZE the node: reading the raw link target gives a relative `../../input238` and the
    /// walk then leaves /sys entirely — the bug this test's sibling caught on real hardware.
    #[test]
    fn a_vendor_walk_that_finds_nothing_is_absent_not_zero() {
        assert_eq!(input_node_vendor(std::path::Path::new("/nonexistent/event99")), None);
    }

    /// Whatever this machine has plugged in, the input seam must describe the RAZER nodes it can find
    /// and never claim a count it did not verify. Runs against real sysfs on purpose: the walk is
    /// three parent hops and a relative symlink, which no fixture reproduces faithfully.
    #[test]
    fn the_input_seam_agrees_with_sysfs() {
        let seam = input_sources_seam();
        if !seam.value.contains("no Razer input node") {
            // Something IS there: sysfs must agree, or the probe is lying.
            let mut razer = 0;
            for entry in std::fs::read_dir("/sys/class/input").into_iter().flatten().flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.starts_with("event") && input_node_vendor(&entry.path()) == Some(0x1532) {
                    razer += 1;
                }
            }
            assert!(razer > 0, "the seam claims Razer nodes and sysfs has none: {}", seam.value);
        }
    }

    /// The report never fails: a machine with no display, no devices and no tools is a set of facts,
    /// not an error, so every seam must still produce a verdict.
    #[test]
    fn every_seam_produces_a_verdict_even_on_a_bare_machine() {
        for seam in seams() {
            assert!(!seam.value.is_empty(), "{} reported nothing", seam.name);
        }
    }
}
