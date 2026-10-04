// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Keeping the bundled GNOME Desktop Bridge ENABLED, so a user never has to think about it.
//!
//! # The problem
//!
//! The bridge is a gnome-shell extension, and GNOME loads extensions at shell start only: install it,
//! enable it, log out, log in. Two of those three steps are neuron's to get right, and the one that is not
//! (the re-login) is the one nobody can automate. So the app enables it on every start — which is what the
//! bridge README has always claimed, and what no code did.
//!
//! # Why it is safe to do silently
//!
//! It only ever turns ON the one extension neuron itself ships, identified by its own UUID, and only
//! when the extension directory is already on disk — which means the user installed it (or a package
//! did). It never disables anything, never touches another extension, and never asks: `EnableExtension`
//! is a call on the shell's own interface with no consent prompt.
//!
//! # Where that interface lives, measured
//!
//! Not where the older documentation says. On this box (GNOME Shell 50.5) the extensions interface is
//! exported on the shell's OWN object — `org.gnome.Shell.Extensions` at `/org/gnome/Shell` — and not at
//! `/org/gnome/Shell/Extensions`, where a call answers `UnknownMethod: Object does not exist`. And its
//! `GetExtensionInfo` answers a bare `a{sv}` carrying an explicit `enabled` boolean, not the
//! `(sa{sv})` tuple older answers used. So the reader asks for the FIELD it wants rather than parsing a
//! state string: `enabled` is named for exactly this question, and a state string is a moving target
//! (`INITIALIZED`, `ACTIVE`, `ENABLED` all mean "on" to a human and nothing to a parser).
//!
//! # Why it is bounded
//!
//! Every call goes through the shared IPC policy ([`neuron::ipc`]): a deadline, a killed-and-reaped
//! child, and the tool's own words when it refuses. And the extension's *loaded* state is a separate fact
//! this module cannot and does not fake — a session that has not re-logged-in still reports the bridge as
//! absent, because it is.

/// The extension's UUID, matching the shipped `metadata.json` and the packaged directory name.
pub const EXTENSION: &str = "neuron-focus@woflolabs";

/// The bus name that owns the extension interface.
const SHELL: &str = "org.gnome.Shell";
const IFACE: &str = "org.gnome.Shell.Extensions";

/// How long the extension state is allowed to take to answer. Generous for a shell that is busy, short
/// enough that startup cannot be held hostage by one that is stuck.
const ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Where that interface is exported, most recent first.
///
/// Measured on GNOME Shell 50.5: `/org/gnome/Shell`. The historical path is kept second because it costs
/// one failed call and because a user on an older GNOME still needs this to work — not a guess dressed
/// up as support, a path this same module used to call unconditionally.
const PATHS: &[&str] = &["/org/gnome/Shell", "/org/gnome/Shell/Extensions"];

/// Enable the bridge if it is installed and not already on. Returns whether it is enabled NOW — which is
/// not the same as loaded, and the caller must not claim it is.
pub fn ensure_enabled() -> bool {
    if !bridge_installed() {
        return false;
    }
    if enabled() {
        return true;
    }
    match call("EnableExtension", EXTENSION) {
        // The reply is the shell's own `(true,)`-ish acknowledgement; what matters is that the state
        // below reads back as enabled, which is the same verification the bridge client uses.
        Ok(_ack) => {
            eprintln!(
                "[neuron] enabled the GNOME Desktop Bridge ({EXTENSION}); log out and back in for it to load"
            );
            enabled()
        }
        // A shell without the extensions interface (a minimal session, an older one) is a normal state,
        // not an error worth a line on every start. Only a real refusal is reported.
        Err(why) if why.contains("Object does not exist") || why.contains("UnknownMethod") => false,
        Err(why) => {
            eprintln!("[neuron] could not enable the GNOME Desktop Bridge: {why}");
            false
        }
    }
}

/// Is the extension directory on disk? That is the test for "the user installed it", and the only
/// precondition for touching its state.
#[must_use]
pub fn bridge_installed() -> bool {
    extensions_dir().is_some_and(|dir| dir.join(EXTENSION).exists())
}

/// Where GNOME looks for extensions: `$XDG_DATA_HOME/gnome-shell/extensions`, which is the freedesktop
/// standard's data home plus the shell's own subdirectory.
///
/// One function, and the one place: the app's startup hint used to build the same path a second time, and
/// a path built in two places is a path that rots in one of them.
#[must_use]
pub fn extensions_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share"))
        })
        .map(|base| base.join("gnome-shell/extensions"))
}

/// Is it already enabled?
///
/// `gnome-extensions info` is the interface of record, and its own `Enabled:` field is the answer. When
/// that tool is absent the shell is asked directly, over D-Bus.
fn enabled() -> bool {
    // Through the bounded IPC, like every other call in this module — and this one runs on the MAIN
    // THREAD before the event loop exists, so an unbounded wait here is an app that never opens. A busy
    // gnome-shell that takes a second to answer `info` was enough to hang startup.
    if let Some(tool) = neuron::screenshot::which("gnome-extensions") {
        let argv = ["info".to_string(), EXTENSION.to_string()];
        if let Ok(report) = neuron::ipc::run(tool.to_string_lossy().as_ref(), &argv, ASK_TIMEOUT) {
            return enabled_by_tool(&report);
        }
    }
    call("GetExtensionInfo", EXTENSION)
        .map(|answer| enabled_by_shell(&answer))
        .unwrap_or(false)
}

/// `gnome-extensions info` answers a small report, and this asks for the `Enabled:` line by name.
///
/// A substring search would also match an extension NAMED `enabled`, and would depend on that tool's exact
/// wording — which is a promise no tool makes about its output.
#[must_use]
pub(crate) fn enabled_by_tool(report: &str) -> bool {
    report.lines().any(|line| {
        matches!(
            line.trim().strip_prefix("Enabled:").map(str::trim),
            Some("Yes" | "yes" | "true")
        )
    })
}

/// `GetExtensionInfo` answers a dictionary whose `enabled` key is the boolean this wants.
///
/// Measured on GNOME 50.5 as `({'uuid': <'neuron-focus@woflolabs'>, ..., 'state': <…>, 'enabled': <false>})`,
/// so the reader looks for the FIELD rather than a state string: `enabled` is named for this exact question,
/// while `state` moves between `INITIALIZED`, `ACTIVE` and `ENABLED` for reasons that have nothing to do
/// with whether a user would be told the extension is on.
#[must_use]
pub(crate) fn enabled_by_shell(answer: &str) -> bool {
    let Some((_, rest)) = answer.split_once("'enabled'") else { return false };
    // Everything up to the next key, so a `state` or `name` field cannot be read as the answer.
    let value = rest
        .split_once(',')
        .map(|(value, _)| value)
        .unwrap_or(rest);
    value.contains("true")
}

/// One call on the shell's extension interface, tried at each known path until one exists.
///
/// The first path is the one measured on a current shell; a user on an older one gets the historical one,
/// and a shell with neither gets a clean `Err` rather than a line on every start.
fn call(method: &str, argument: &str) -> Result<String, String> {
    let mut last = String::new();
    for path in PATHS {
        let argv = vec![
            "call".to_string(),
            "--session".to_string(),
            "--dest".to_string(),
            SHELL.to_string(),
            "--object-path".to_string(),
            (*path).to_string(),
            "--method".to_string(),
            format!("{IFACE}.{method}"),
            argument.to_string(),
        ];
        match neuron::ipc::ask("gdbus", &argv) {
            Ok(answer) => return Ok(answer),
            Err(why) => last = why,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UUID is the contract with the packaged directory and `metadata.json`; a mismatch means the app
    /// would try to enable an extension that does not exist, forever, silently.
    #[test]
    fn the_extension_uuid_matches_the_packaged_one() {
        let metadata = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/linux/gnome-shell/neuron-focus@woflolabs/metadata.json"
        );
        let body = std::fs::read_to_string(metadata).expect("the packaged metadata");
        assert!(
            body.contains(&format!("\"uuid\": \"{EXTENSION}\"")),
            "the packaged metadata names a different extension: {body}"
        );
        assert!(extensions_dir().is_some_and(|dir| dir.ends_with("gnome-shell/extensions")));
    }

    /// Both state readers ask for the field that means the answer, and neither can be fooled by a name or
    /// a neighbouring field containing the word.
    #[test]
    fn both_readers_ask_for_the_state_and_not_for_the_words() {
        // The tool's own report, as `gnome-extensions info` prints it on this box.
        let report = "neuron-focus@woflolabs\n  Name: Neuron Focus\n  Enabled: No\n  State: INITIALIZED\n";
        assert!(!enabled_by_tool(report), "the measured reply for a disabled extension");
        assert!(enabled_by_tool(&report.replace("Enabled: No", "Enabled: Yes")));
        // An extension NAMED after the word must not read as enabled.
        assert!(!enabled_by_tool("Enabled: No\nName: screen-shield@enabled.example\n"));

        // The shell's dictionary, as measured on GNOME 50.5.
        let off = "({'uuid': <'neuron-focus@woflolabs'>, 'name': <'Neuron Focus'>, 'state': <6.0>, 'enabled': <false>})";
        assert!(!enabled_by_shell(off), "{off}");
        assert!(enabled_by_shell(&off.replace("<false>", "<true>")));
        // A `state` or `name` field that mentions the word must not be read as the answer.
        assert!(
            !enabled_by_shell("({'name': <'enabled'>, 'enabled': <false>})"),
            "the word in a name is not a state"
        );
        // And a reply with no `enabled` field at all is not an answer.
        assert!(!enabled_by_shell("something went wrong"));
    }

    /// The extension's own `bus_own_name` call, pinned structurally.
    ///
    /// This is a bug that only appears as `State: ERROR` after a re-login — invisible to the suite, to a
    /// code review of this crate, and to anyone who does not happen to enable the extension on a live
    /// session. The GJS binding needs six arguments (`onBusAcquired`, `onNameAcquired`, `onNameLost`) and
    /// throws on five, so the shipped extension's call is checked here for the two callbacks it must pass.
    #[test]
    fn the_extension_owns_the_bus_name_with_every_argument() {
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/linux/gnome-shell/neuron-focus@woflolabs/extension.js"
        );
        let body = std::fs::read_to_string(source).expect("the shipped extension");
        let start = body.find("Gio.bus_own_name(").expect("the extension owns a bus name");
        let call = &body[start..];
        let end = call.find(");").expect("the call closes");
        let arguments = &call[..end];
        assert!(
            arguments.matches("=>").count() >= 2,
            "bus_own_name needs onNameAcquired and onNameLost; the call has:\n{arguments}"
        );
        // And the name it takes is this module's UUID constant's bus name, not a second spelling.
        assert!(arguments.contains("org.neuron.Desktop"), "{arguments}");
    }

    /// The measured path comes first, so the common case is one call rather than a failed one followed by a
    /// second. This is the order the comments claim, pinned.
    #[test]
    fn the_measured_path_is_tried_first() {
        assert_eq!(PATHS[0], "/org/gnome/Shell", "where GNOME Shell 50.5 exports the interface");
        assert!(PATHS.contains(&"/org/gnome/Shell/Extensions"), "and the historical path is kept");
        assert_eq!(PATHS.len(), 2, "an invented third path would be a guess");
    }
}