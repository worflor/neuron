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
//! no shell string, and the same bounded-subprocess discipline as every other Linux seam ([`crate::ipc`],
//! which owns the deadline and the pipe draining).
//!
//! # One reply shape, on purpose
//!
//! Every method returns `(ok, detail)`: a boolean and a string. gdbus prints that as
//! `(true, '/tmp/shot.png'),`. A client that has to cope with three reply shapes — one per method —
//! has three ways to be wrong, and the shape it cannot parse is the one nobody tests; a bridge whose
//! `Ping` answers `(uint32 2)` is a bridge whose `present()` is permanently false, which reads as
//! "the extension is not installed" on a session where it is installed, enabled and answering. So the
//! extension's exported signatures are asserted against this shape by a test that parses the
//! extension source, and one parser serves every method.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The bus name the bridge owns, and the object it exports.
pub const BUS_NAME: &str = "org.neuron.Desktop";
pub const OBJECT_PATH: &str = "/org/neuron/Desktop";

/// Every method the client can call, and the shape its answer takes. The extension's XML declares the
/// same list; a test parses that file and asserts the two agree, so a method added on one side and
/// forgotten on the other is a failing test rather than a runtime `UnknownMethod`.
pub const METHODS: &[&str] = &[
    "Ping",
    "ApplyWindow",
    "ToggleAbove",
    "WindowState",
    "ListWindows",
    "TakeScreenshot",
    "TakeWindowScreenshot",
];

/// One call: the gdbus argv after `--dest`/`--object-path`, returning the method's stdout.
///
/// Installed as a seam so a caller can drive the whole path in a test; production asks [`crate::ipc`],
/// which carries the deadline. `pub(crate)` rather than `#[cfg(test)]`: the act layer's tests drive
/// the GNOME arm through this same seam, and an integration test in `tests/` needs it too.
pub type Transport = std::sync::Arc<dyn Fn(&[String]) -> Result<String, String> + Send + Sync>;
static TRANSPORT: OnceLock<Mutex<Option<Transport>>> = OnceLock::new();

/// Install the transport. Leaf lock: released before the callable runs, never held across a callback.
///
/// Compiled into the shipped binary on purpose: an integration test in `tests/` drives the same
/// bridge paths, and a seam that only exists under `cfg(test)` is a seam those tests cannot install —
/// which is how a reply parser stays broken while every unit test passes.
#[allow(dead_code)]
pub(crate) fn install(transport: Transport) {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(transport);
}

/// Put the real `gdbus` transport back. See [`install`] on why this is not `cfg(test)`.
#[allow(dead_code)]
pub(crate) fn clear() {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn installed() -> Option<Transport> {
    TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// How long one bridge call may take. Tighter than the general IPC deadline: the bridge is asked on
/// hot paths (a window verb resolves the provider, a screenshot resolves its path), and a call that
/// is still running after this is a shell that has stopped answering its own bus.
const CALL_TIMEOUT: Duration = Duration::from_millis(400);

/// How long a `present()` answer is reused. The provider chains ask "can this session act?" on every
/// button press, and the answer only changes when the extension is enabled — which needs a log-out.
/// Caching it turns a `gdbus` spawn per press into one per [`PRESENT_TTL`].
const PRESENT_TTL: Duration = Duration::from_secs(5);

/// Call one bridge method and return its `detail`: `Ok(detail)` when the shell said yes, `Err(detail)`
/// when it said no or could not be reached. The detail is the shell's own wording.
pub fn call(method: &str, args: &[&str]) -> Result<String, String> {
    let mut argv = vec![
        "call".to_string(),
        "--session".to_string(),
        "--dest".to_string(),
        BUS_NAME.to_string(),
        "--object-path".to_string(),
        OBJECT_PATH.to_string(),
        "--method".to_string(),
        format!("{BUS_NAME}.{method}"),
    ];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let raw = match installed() {
        Some(call) => call(&argv)?,
        None => crate::ipc::run("gdbus", &argv, CALL_TIMEOUT)?,
    };
    parse_pair(&raw)
}

/// The [`present`] cache: when the answer was measured, and what it was.
static PRESENCE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();

fn presence_cache() -> &'static Mutex<Option<(Instant, bool)>> {
    PRESENCE.get_or_init(|| Mutex::new(None))
}

/// Is the bridge up? A cheap, honest "can this session ask anything at all" — one call with no
/// arguments, which every seam report and every capability gate uses before promising anything.
///
/// Cached for [`PRESENT_TTL`] because it is on the button-press path and its answer is stable: the
/// extension can only start or stop at a log-out, which no `Ping` inside a session would ever see.
/// The cache is what keeps one window verb from spawning `gdbus` three times in a single press.
#[must_use]
pub fn present() -> bool {
    if let Ok(guard) = presence_cache().lock() {
        if let Some((when, answer)) = *guard {
            if when.elapsed() < PRESENT_TTL {
                return answer;
            }
        }
    }
    let answer = call("Ping", &[]).is_ok();
    if let Ok(mut guard) = presence_cache().lock() {
        *guard = Some((Instant::now(), answer));
    }
    answer
}

/// Forget the [`present`] cache, so the next question is asked again. For a seam report that must
/// reflect a just-enabled extension, and for a test that installs a transport after something has
/// already asked.
pub fn forget_presence() {
    if let Ok(mut guard) = presence_cache().lock() {
        *guard = None;
    }
}

/// `(true, '/tmp/x.png'),` → `Ok("/tmp/x.png")`; `(false, 'why'),` → `Err("why")`.
///
/// gdbus prints a GVariant tuple with its own punctuation: single quotes, a trailing comma, and a
/// detail string that may itself contain commas or quotes. So read the boolean, then take everything
/// between the FIRST and LAST quote character — whatever kind it is — instead of splitting on
/// separators that may live inside the message. A reply with no quotes at all is a shape this client
/// does not speak, and it says so instead of guessing.
pub fn parse_pair(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim_start();
    let ok = if trimmed.starts_with("(true") {
        Some(true)
    } else if trimmed.starts_with("(false") {
        Some(false)
    } else {
        None
    };
    let quote = raw.find(['\'', '"']).ok_or_else(|| {
        format!(
            "unreadable bridge reply (this build expects one (ok, detail) pair): {raw}"
        )
    })?;
    let closer = if raw.as_bytes()[quote] == b'\'' { b'\'' } else { b'"' };
    let rest = &raw[quote + 1..];
    let end = rest
        .rfind(closer as char)
        .ok_or_else(|| format!("unreadable bridge reply: {raw}"))?;
    let detail = rest[..end].replace("\\'", "'").replace("\\\"", "\"");
    match ok {
        Some(true) => Ok(detail),
        // A `(false, '…')` pair is the shell refusing, and its reason is the most useful thing here.
        Some(false) => Err(detail),
        None => Err(format!("unreadable bridge reply: {raw}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        crate::testkit::seam_lock()
    }

    /// The reply parser, against the exact strings `gdbus call` prints — captured, not imagined. The
    /// `(uint32 2,)` case is the one that made `present()` permanently false: the extension's `Ping`
    /// really does answer with a bare integer, so the shape is now `(ok, detail)` on both sides and
    /// this test pins what that looks like on the wire.
    #[test]
    fn the_reply_parser_reads_gdbus_punctuation() {
        assert_eq!(parse_pair("(true, '/tmp/a.png'),").expect("ok"), "/tmp/a.png");
        assert_eq!(
            parse_pair("(false, 'no window, not focused'),").expect_err("false"),
            "no window, not focused"
        );
        // A double-quoted reply (what a JSON-minded reader would write) parses the same way.
        assert_eq!(parse_pair("(true, \"/tmp/a.png\"),").expect("double quoting"), "/tmp/a.png");
        // A detail containing a comma and a quote must survive: the parser takes the LAST closer.
        assert_eq!(
            parse_pair("(true, 'a, b \\'c\\''),").expect("awkward detail"),
            "a, b 'c'"
        );
        // A shape this client does not speak is refused loudly, not guessed at.
        let error = parse_pair("(uint32 2,)").expect_err("a bare integer is not a pair");
        assert!(error.contains("(ok, detail)"), "{error}");
        assert!(parse_pair("nothing recognisable").is_err(), "garbage in, error out");
    }

    /// The extension and the client must agree on the method list. Parsing the extension's own XML is
    /// the only way this stays true: a method added in JS and forgotten here is a runtime
    /// `UnknownMethod` on a user's session, and the list is short enough to assert by reading it.
    #[test]
    fn the_extension_exports_exactly_the_methods_this_client_calls() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/linux/gnome-shell/neuron-focus@woflolabs/extension.js"
        ))
        .expect("the bundled extension source");
        let exported: Vec<&str> = source
            .match_indices("<method name=\"")
            .map(|(at, hit)| {
                let rest = &source[at + hit.len()..];
                let end = rest.find('"').expect("a closing quote");
                &rest[..end]
            })
            .collect();
        assert!(!exported.is_empty(), "no methods parsed from the extension source");
        for method in METHODS {
            assert!(
                exported.contains(method),
                "the client calls {method}, which the extension does not export (it exports {exported:?})"
            );
        }
        for method in &exported {
            assert!(
                METHODS.contains(method),
                "the extension exports {method}, which no caller in this client calls"
            );
        }
    }

    /// `present` follows the bridge, with the cache: a change in the answer is picked up, a repeated
    /// question inside the TTL is not asked again (which is what keeps it off the hot path).
    #[test]
    fn presence_follows_the_bridge_and_is_cached() {
        let _guard = exclusive();
        forget_presence();
        install(Arc::new(|_| Ok("(false, 'the bridge is not running'),".into())));
        assert!(!present(), "a refusal is not presence");
        install(Arc::new(|_| Ok("(true, '2'),".into())));
        forget_presence();
        assert!(present(), "a real (ok, detail) reply is presence");
        // Cached: a transport that would now refuse is not consulted inside the TTL.
        install(Arc::new(|_| panic!("asked again inside the cache window")));
        assert!(present());
        forget_presence();
        clear();
    }

    /// The call builds the method name and its arguments the way gdbus wants them: `call --session
    /// --dest … --object-path … --method bus.Interface.Method` then the values in order.
    #[test]
    fn a_call_passes_its_method_and_arguments_in_order() {
        let _guard = exclusive();
        forget_presence();
        install(Arc::new(|argv: &[String]| {
            assert_eq!(
                argv,
                [
                    "call",
                    "--session",
                    "--dest",
                    BUS_NAME,
                    "--object-path",
                    OBJECT_PATH,
                    "--method",
                    "org.neuron.Desktop.TakeScreenshot",
                    "false",
                    "/tmp/s.png",
                ]
            );
            Ok("(true, '/tmp/s.png'),".into())
        }));
        assert_eq!(call("TakeScreenshot", &["false", "/tmp/s.png"]).expect("ok"), "/tmp/s.png");
        forget_presence();
        clear();
    }
}