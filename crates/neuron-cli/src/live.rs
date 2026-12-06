// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Telling a running neuron app about an edit. Every verb that writes config calls [`reload`] once
//! it has written; the app re-reads its files on the next UI tick (see `neuron::livesync`). With no
//! app running nothing waits: the edit is on disk and the next launch reads it.

use neuron::livesync::{self, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static SKIP: AtomicBool = AtomicBool::new(false);

/// `--no-live`: never signal the app (batch scripts that signal once at the end).
pub fn set_skip(on: bool) {
    SKIP.store(on, Ordering::Relaxed);
}

/// Is a neuron app running in this session? Opening its presence event changes no state.
/// The legacy event is checked too for apps released before presence and shutdown were separated.
#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)] // one signature with the non-Windows stub, which answers None
pub fn app_running() -> Option<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE};
    for event in [r"Local\WofloLabs.Neuron.Present", r"Local\WofloLabs.Neuron.Shutdown"] {
        let name: Vec<u16> = std::ffi::OsStr::new(event)
            .encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: name is NUL-terminated UTF-16; opening the event does not signal it.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if !handle.is_null() {
            // SAFETY: this closes the event handle opened above exactly once.
            unsafe { CloseHandle(handle) };
            return Some(true);
        }
    }
    Some(false)
}

/// Linux twin of the Windows presence event: ping the app's shutdown datagram socket
/// (`$XDG_RUNTIME_DIR/neuron/shutdown.sock`, the same endpoint its startup probe uses)
/// and report whether anything answers `pong`. No socket path (no session runtime dir)
/// stays `None` — unknown, not "no app".
#[cfg(target_os = "linux")]
pub fn app_running() -> Option<bool> {
    use std::os::unix::net::UnixDatagram;
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| std::path::PathBuf::from(dir).join("neuron/shutdown.sock"))?;
    if !path.exists() {
        return Some(false);
    }
    // Bound first (like the app's own probe): an unbound socket has no address for the
    // pong to come back to, so the reply would time out even from a live resident.
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let probe_path = std::env::temp_dir().join(format!(
        "neuron-probe-{}-{}.sock",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&probe_path);
    let Ok(socket) = UnixDatagram::bind(&probe_path) else {
        return None;
    };
    if socket.connect(&path).is_err() {
        let _ = std::fs::remove_file(&probe_path);
        return Some(false);
    }
    // Same patience as the app's own startup probe (1500 ms): a wedged or busy resident
    // under load must not read as absent — `presence()` short-circuits to No on false.
    let _ = socket.set_read_timeout(Some(Duration::from_millis(1500)));
    let sent = socket.send(b"ping").is_ok();
    let mut buf = [0u8; 16];
    let answer = sent && matches!(socket.recv(&mut buf), Ok(n) if &buf[..n] == b"pong");
    let _ = std::fs::remove_file(&probe_path);
    Some(answer)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn app_running() -> Option<bool> {
    None
}

/// Where a running app stands relative to this process's run root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    No,
    /// An app that published this run root is alive.
    Here,
    /// An app runs, but this root is not its own (or, with `NEURON_RUN_DIR` set, it cannot be
    /// shown to be).
    Elsewhere,
    Unknown,
}

pub fn presence() -> Presence {
    let running = app_running();
    if running == Some(false) {
        return Presence::No;
    }
    if neuron::livesync::app_on_this_root().is_some() {
        return Presence::Here;
    }
    let pinned = std::env::var_os("NEURON_RUN_DIR").is_some_and(|d| !d.is_empty());
    match (running, pinned) {
        (Some(true), true) => Presence::Elsewhere,
        (Some(true), false) => Presence::Here, // an app build that predates the published root
        (_, true) => Presence::No,
        _ => Presence::Unknown,
    }
}

/// What happened to an app notification, as the word a script can branch on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Live {
    Skipped,
    Reloaded,
    NoApp,
    /// An app is running, but on a different run root: nothing was sent.
    OtherRoot,
    Failed,
}

impl Live {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Live::Skipped => "skipped",
            Live::Reloaded => "reloaded",
            Live::NoApp => "no-app",
            Live::OtherRoot => "other-root",
            Live::Failed => "failed",
        }
    }

    /// Text appended to a human status line.
    #[must_use]
    pub fn suffix(self) -> &'static str {
        match self {
            Live::Skipped => "",
            Live::Reloaded => "  (live: the running app reloaded it)",
            Live::NoApp => "  (no app picked it up: it takes effect when the app starts, or `neuron reload`)",
            Live::OtherRoot => "  (an app is running on another run root; it was not signalled)",
            Live::Failed => "  (could not signal the app; it will read this on its next start)",
        }
    }
}

/// Send `cmd` to a running app and wait briefly for it to be claimed.
pub fn notify(cmd: &Command) -> Live {
    if SKIP.load(Ordering::Relaxed) {
        return Live::Skipped;
    }
    match presence() {
        Presence::No => return Live::NoApp,
        Presence::Elsewhere => return Live::OtherRoot,
        Presence::Here | Presence::Unknown => {}
    }
    match livesync::notify_app(cmd, Duration::from_millis(2500)) {
        Ok(true) => Live::Reloaded,
        Ok(false) => Live::NoApp,
        Err(_) => Live::Failed,
    }
}

/// Signal a config reload.
pub fn reload() -> Live {
    notify(&Command::Reload)
}

/// Finish a config-writing verb: signal the app, then print `value` (with a `live` field) as JSON
/// or `line` (with the live status) as text.
pub fn finish(mut value: serde_json::Value, line: impl AsRef<str>) {
    let live = reload();
    if let Some(o) = value.as_object_mut() {
        o.insert("live".into(), live.word().into());
    }
    crate::out::done(value, format!("{}{}", line.as_ref(), live.suffix()));
}
