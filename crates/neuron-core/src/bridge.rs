// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The one client for the GNOME Desktop Bridge, shared by every seam that needs the shell's view.
//!
//! A Wayland desktop shows an application nothing about other clients' windows or the screen. The
//! bridge is the bundled agent that runs *inside* the shell and republishes what the shell alone can
//! read (see `packaging/linux/gnome-shell`). This module is how neuron asks it.
//!
//! Deliberately plain: a fixed-argv `gdbus call` against one session-bus name. No D-Bus dependency,
//! no shell string, and the same discipline the rest of the Linux seams use (`pactl`, `zenity`,
//! `systemctl`). The transport is injectable, so every caller above it is testable against a stub
//! with no session bus in sight — which is the only way these paths can be tested on a build
//! machine.

use std::process::Command;
use std::sync::{Mutex, OnceLock};

/// The bus name the bridge owns, and the object it exports.
pub const BUS_NAME: &str = "org.neuron.Desktop";
pub const OBJECT_PATH: &str = "/org/neuron/Desktop";

/// One call: the gdbus argv after `--dest`/`--object-path`, returning the method's stdout.
///
/// Installed as a seam so a caller can drive the whole path in a test; production runs [`gdbus`].
pub type Transport = std::sync::Arc<dyn Fn(&[&str]) -> Result<String, String> + Send + Sync>;
static TRANSPORT: OnceLock<Mutex<Option<Transport>>> = OnceLock::new();

/// Install the transport (test seam; production always speaks `gdbus`).
#[cfg(test)]
pub(crate) fn install(transport: Transport) {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(transport);
}

/// Call one bridge method and return its `(ok, detail)` pair: `Ok(detail)` when the shell said yes,
/// `Err(detail)` when it said no or could not be reached. The detail is the shell's own wording.
pub fn call(method: &str, args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["--method".to_string(), format!("{BUS_NAME}.{method}")];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let borrowed: Vec<&str> = argv.iter().map(String::as_str).collect();
    let raw = match installed_transport() {
        Some(call) => call(&borrowed)?,
        None => gdbus(&borrowed)?,
    };
    parse_pair(&raw)
}

/// Is the bridge up? A cheap, honest "can this session ask anything at all" — one call with no
/// arguments, which every seam report and every gate uses before promising a capability.
#[must_use]
pub fn present() -> bool {
    call("Ping", &[]).is_ok()
}

fn installed_transport() -> Option<Transport> {
    TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn gdbus(args: &[&str]) -> Result<String, String> {
    let mut argv = vec![
        "call".to_string(),
        "--session".to_string(),
        "--dest".to_string(),
        BUS_NAME.to_string(),
        "--object-path".to_string(),
        OBJECT_PATH.to_string(),
    ];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let output = Command::new("gdbus")
        .args(&argv)
        .output()
        .map_err(|error| format!("gdbus could not run ({error}) — is glib2's gdbus installed?"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.contains("ServiceUnknown") || detail.contains("not activatable") {
            "the GNOME Desktop Bridge is not running — install the extension, enable it, and log back in".into()
        } else if detail.is_empty() {
            "the GNOME Desktop Bridge refused the call".into()
        } else {
            format!("the GNOME Desktop Bridge failed: {detail}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `(true, '/tmp/x.png'),` → `Ok("/tmp/x.png")`; `(false, 'why'),` → `Err("why")`.
///
/// gdbus prints a GVariant tuple with its own punctuation: single quotes, a trailing comma, and a
/// detail string that may itself contain commas or quotes. So read the boolean, then take everything
/// between the FIRST and LAST quote character — whatever kind it is — instead of splitting on
/// separators that may live inside the message.
pub fn parse_pair(raw: &str) -> Result<String, String> {
    let ok = raw.trim_start().starts_with("(true");
    let quote = raw
        .find(['\'', '"'])
        .ok_or_else(|| format!("unreadable bridge reply: {raw}"))?;
    let closer = if raw.as_bytes()[quote] == b'\'' { b'\'' } else { b'"' };
    let rest = &raw[quote + 1..];
    let end = rest
        .rfind(closer as char)
        .ok_or_else(|| format!("unreadable bridge reply: {raw}"))?;
    let detail = rest[..end].replace("\\'", "'").replace("\\\"", "\"");
    if ok { Ok(detail) } else { Err(detail) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The stub seam is global, so these tests take the lock — the same discipline as every other
    /// process-global fixture in this suite.
    static BRIDGE_LOCK: Mutex<()> = Mutex::new(());

    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        BRIDGE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The methods every seam depends on are `(b, s)` pairs, and the client must read what gdbus
    /// prints — single quotes, trailing comma — rather than what a JSON-minded reader imagines.
    #[test]
    fn the_reply_parser_reads_gdbus_punctuation() {
        assert_eq!(parse_pair("(true, '/tmp/a.png'),").expect("ok"), "/tmp/a.png");
        assert_eq!(
            parse_pair("(false, 'no window, not focused'),").expect_err("false"),
            "no window, not focused"
        );
        // A double-quoted reply (what a JSON-minded reader would write) parses the same way.
        assert_eq!(parse_pair("(true, \"/tmp/a.png\"),").expect("double quoting"), "/tmp/a.png");
        assert!(parse_pair("nothing recognisable").is_err(), "garbage in, error out");
    }

    /// `present` is the gate every seam checks before promising a capability, so it must be false
    /// when the bridge refuses and true when it answers.
    #[test]
    fn presence_follows_the_bridge_not_the_transport() {
        let _guard = exclusive();
        install(Arc::new(|_| Ok("(false, 'the bridge is not running'),".into())));
        assert!(!present(), "a refusal is not presence");
        install(Arc::new(|_| Ok("(true, '2'),".into())));
        assert!(present());
    }

    /// The call builds the method name and its arguments the way gdbus wants them: `--method`,
    /// then `bus.Interface.Method`, then the values in order.
    #[test]
    fn a_call_passes_its_method_and_arguments_in_order() {
        let _guard = exclusive();
        install(Arc::new(|args: &[&str]| {
            assert_eq!(args, ["--method", "org.neuron.Desktop.TakeScreenshot", "false", "/tmp/s.png"]);
            Ok("(true, '/tmp/s.png'),".into())
        }));
        assert_eq!(call("TakeScreenshot", &["false", "/tmp/s.png"]).expect("ok"), "/tmp/s.png");
    }
}