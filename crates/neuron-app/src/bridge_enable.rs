// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Keeping the bundled GNOME Desktop Bridge ENABLED, so a user never has to think about it.
//!
//! # The problem
//!
//! The bridge is a gnome-shell extension, and GNOME loads extensions at shell start only: install
//! it, enable it, log out, log in. Two of those three steps are neuron's to get right, and the one
//! that is not (the re-login) is the one nobody can automate. So the app enables it on every start —
//! which is what the bridge README has always claimed, and what no code did.
//!
//! # Why it is safe to do silently
//!
//! It only ever turns ON the one extension neuron itself ships, identified by its own UUID, and only
//! when the extension directory is already on disk — which means the user installed it (or a package
//! did). It never disables anything, never touches another extension, and never asks: `EnableExtension`
//! is a call on the shell's own interface with no consent prompt.
//!
//! # Why it is bounded
//!
//! One `gdbus call` through the shared IPC policy ([`neuron::ipc`]): no spawn without a deadline, no
//! pipe left unread. And the extension's *loaded* state is a separate fact this cannot and does not
//! fake — a session that has not re-logged-in still reports the bridge as absent, because it is.

/// The extension's UUID, matching the shipped `metadata.json` and the packaged directory name.
pub const EXTENSION: &str = "neuron-focus@woflolabs";

/// Enable the bridge if it is installed and not already on. Returns whether it is enabled NOW —
/// which is not the same as loaded, and the caller must not claim it is.
pub fn ensure_enabled() -> bool {
    if !installed() {
        return false;
    }
    if enabled() {
        return true;
    }
    // One call, the shell's own interface, no prompt. `gdbus` because that is the seam the rest of
    // the Linux bridge client already uses (see `neuron::bridge`).
    let result = neuron::ipc::ask(
        "gdbus",
        &[
            "call".into(),
            "--session".into(),
            "--dest".into(),
            "org.gnome.Shell.Extensions".into(),
            "--object-path".into(),
            "/org/gnome/Shell/Extensions".into(),
            "--method".into(),
            "org.gnome.Shell.Extensions.EnableExtension".into(),
            EXTENSION.into(),
        ],
    );
    match result {
        Ok(_) => {
            eprintln!("[neuron] enabled the GNOME Desktop Bridge ({EXTENSION}); log out and back in for it to load");
            enabled()
        }
        Err(why) => {
            // A GNOME without the extensions D-Bus interface (a minimal session, an old shell) is a
            // normal state, not an error worth a line every start.
            if !why.contains("not activatable") && !why.contains("ServiceUnknown") {
                eprintln!("[neuron] could not enable the GNOME Desktop Bridge: {why}");
            }
            false
        }
    }
}

/// Is the extension directory on disk? That is the test for "the user installed it", and the only
/// precondition for touching its state.
fn installed() -> bool {
    extensions_dir().is_some_and(|dir| dir.join(EXTENSION).exists())
}

/// Is it already enabled? `gnome-extensions` is the interface of record; when it is absent, the
/// extension list comes from the shell itself, which is the same answer without the extra tool.
fn enabled() -> bool {
    if let Some(tools) = neuron::screenshot::which("gnome-extensions") {
        if let Ok(out) = std::process::Command::new(tools)
            .args(["info", EXTENSION])
            .stdin(std::process::Stdio::null())
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            return text.lines().any(|line| {
                let line = line.trim();
                line == "State: enabled" || line == "State: active"
            });
        }
    }
    let args = vec![
        "call".to_string(),
        "--session".to_string(),
        "--dest".to_string(),
        "org.gnome.Shell".to_string(),
        "--object-path".to_string(),
        "/org/gnome/Shell/Extensions".to_string(),
        "--method".to_string(),
        format!("org.gnome.Shell.Extensions.GetExtensionInfo({EXTENSION})"),
    ];
    let Ok(answer) = neuron::ipc::ask("gdbus", &args) else { return false };
    // `GetExtensionInfo` answers a `(sa{sv})` tuple; the state is the string field, and
    // `GetExtensionInfo` on an unknown UUID errors rather than answering.
    answer.contains("'enabled'") || answer.contains("'active'")
}

fn extensions_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share")))
        .map(|base| base.join("gnome-shell/extensions"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The UUID is the contract with the packaged directory and `metadata.json`; a mismatch means
    /// the app would try to enable an extension that does not exist, forever, silently.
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
        assert!(installed_path_matches_the_package().is_some());
    }

    /// The directory the app looks in must be the one the packager writes into, which is
    /// `$XDG_DATA_HOME/gnome-shell/extensions` by the freedesktop standard.
    fn installed_path_matches_the_package() -> Option<()> {
        let dir = extensions_dir()?;
        assert!(dir.ends_with("gnome-shell/extensions"), "{}", dir.display());
        Some(())
    }
}