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
    "PointerPosition",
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
#[cfg(test)]
static TRANSPORT: OnceLock<Mutex<Option<Transport>>> = OnceLock::new();

/// Install the transport. Leaf lock: released before the callable runs, never held across a callback.
///
/// Test-only, and it DROPS the [`present`] cache: a cache that survives a new transport is a cache
/// holding the previous one's answer, so a test that installed a stub without noticing that something had
/// already asked would be measuring the other test's bridge — a flake wearing the costume of a product
/// bug. Shipped in the release binary only behind `#[cfg(test)]`: `pub(crate)` is unreachable from an
/// integration test in `tests/`, so a `#[allow(dead_code)]` justification naming one would be fiction.
#[cfg(test)]
pub(crate) fn install(transport: Transport) {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(transport);
    forget_presence();
}

/// Put the real `gdbus` transport back. See [`install`].
#[cfg(test)]
pub(crate) fn clear() {
    *TRANSPORT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    forget_presence();
}

#[cfg(test)]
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

/// Deadline for the screenshot methods: the shell encodes a full PNG before answering, which
/// under load takes longer than a window verb's round trip. Timing one of those out and
/// reporting the bridge absent would be exactly backwards.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a `present()` answer is reused. The provider chains ask "can this session act?" on every
/// button press, and the answer only changes when the extension is enabled — which needs a log-out.
/// Caching it turns a `gdbus` spawn per press into one per [`PRESENT_TTL`].
const PRESENT_TTL: Duration = Duration::from_secs(5);

/// One call's outcome, with silence and refusal kept apart.
///
/// They are different facts and collapsing them is how a working bridge reads as an absent one: a
/// `(false, 'the focused window vanished')` reply MEANS the extension is loaded and answering, while a
/// `ServiceUnknown` bus error means it is not. Both surface as an `Err(String)` through [`call`], which
/// is right for a caller that wants the message and wrong for one that wants to know whether the bridge
/// is there at all.
pub enum Reply {
    /// The bridge answered, classified honestly (see [`Outcome`]).
    Answer(Outcome),
    /// Nothing answered: no transport, no bus, no such name.
    Unreachable(String),
}

/// One bridge answer, in three honest shapes. The third exists because `present()` must not
/// count a reply this client cannot parse as the bridge being there: `(uint32 2,)` from some
/// other object on the bus is not this extension answering.
pub enum Outcome {
    /// `(true, '…')` — the shell said yes.
    Yes(String),
    /// `(false, '…')` — the shell is there and refused, in its own words. Presence, yes;
    /// success, no.
    No(String),
    /// Bytes arrived that are not one `(ok, detail)` pair.
    Unreadable(String),
}

/// Ask one method, keeping the two failures apart.
pub fn call_raw(method: &str, args: &[&str]) -> Reply {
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
    // Screenshot methods encode a PNG inside the shell; 400 ms is a hot-path budget for
    // verbs, not for a 4K encode under load. Capture class gets its own, longer deadline.
    let timeout = if method.contains("Screenshot") { CAPTURE_TIMEOUT } else { CALL_TIMEOUT };
    // The installed transport exists only under test; in a shipped build this is the one real path.
    #[cfg(test)]
    let raw = match installed() {
        Some(call) => match call(&argv) {
            Ok(raw) => raw,
            Err(why) => return Reply::Unreachable(why),
        },
        None => match crate::ipc::run("gdbus", &argv, timeout) {
            Ok(raw) => raw,
            Err(why) => return Reply::Unreachable(why),
        },
    };
    #[cfg(not(test))]
    let raw = match crate::ipc::run("gdbus", &argv, timeout) {
        Ok(raw) => raw,
        Err(why) => return Reply::Unreachable(why),
    };
    Reply::Answer(parse_outcome(&raw))
}

/// Call one bridge method and return its `detail`: `Ok(detail)` when the shell said yes, `Err(detail)`
/// when it said no or could not be reached. The detail is the shell's own wording.
pub fn call(method: &str, args: &[&str]) -> Result<String, String> {
    match call_raw(method, args) {
        Reply::Answer(Outcome::Yes(detail)) => Ok(detail),
        Reply::Answer(Outcome::No(detail) | Outcome::Unreadable(detail)) => Err(detail),
        Reply::Unreachable(why) => Err(why),
    }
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
    // "Present" means ANSWERING, not "said yes". A bridge that replies `(false, …)` is loaded and
    // loaded is the whole question; treating a refusal as absence is how the report tells a user to
    // log out on a session where their extension is already running.
    // A parseable pair (yes OR a refusal in the shell's own words) means the extension is
    // there. Unreadable bytes mean something answered that is not this bridge speaking our
    // protocol — counting that as presence would claim act-capability for a name collision.
    let answer = matches!(call_raw("Ping", &[]), Reply::Answer(Outcome::Yes(_) | Outcome::No(_)));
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
    match parse_outcome(raw) {
        Outcome::Yes(detail) => Ok(detail),
        Outcome::No(detail) | Outcome::Unreadable(detail) => Err(detail),
    }
}

/// [`parse_pair`] with the three outcomes kept apart, for callers (presence) that must tell
/// "the shell refused" from "something answered in a shape we do not speak".
pub fn parse_outcome(raw: &str) -> Outcome {
    let trimmed = raw.trim_start();
    // The comma is part of the shape: `(truex, '…')` from some other object is not our pair.
    let ok = if trimmed.starts_with("(true,") {
        Some(true)
    } else if trimmed.starts_with("(false,") {
        Some(false)
    } else {
        None
    };
    let Some(quote) = raw.find(['\'', '"']) else {
        return Outcome::Unreadable(format!(
            "unreadable bridge reply (this build expects one (ok, detail) pair): {raw}"
        ));
    };
    let closer = if raw.as_bytes()[quote] == b'\'' { b'\'' } else { b'"' };
    let rest = &raw[quote + 1..];
    let Some(end) = rest.rfind(closer as char) else {
        return Outcome::Unreadable(format!("unreadable bridge reply: {raw}"));
    };
    let detail = rest[..end].replace("\\'", "'").replace("\\\"", "\"");
    match ok {
        Some(true) => Outcome::Yes(detail),
        // A `(false, '…')` pair is the shell refusing, and its reason is the most useful thing here.
        Some(false) => Outcome::No(detail),
        None => Outcome::Unreadable(format!("unreadable bridge reply: {raw}")),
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

    /// `ToggleAbove` answers (ok, now_above) — and `ok` is whether the TOGGLE succeeded, not the new
    /// state.
    ///
    /// Putting the new state in the ok slot makes unpinning — a successful toggle to "not above" —
    /// come back as `(false, 'false')`, which the client reads as "the shell refused" (`parse_pair`
    /// maps `(false, …)` to `Err`): every unpin errors and a pin preview can never be taken down. A
    /// pin-only test passes under both readings, since pinning answers `(true, 'true')` — the shape
    /// only differs on the way back down, which is what this pins.
    #[test]
    fn toggle_above_answers_the_toggles_success_not_the_new_state() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/linux/gnome-shell/neuron-focus@woflolabs/extension.js"
        ))
        .expect("the bundled extension source");
        let body: String = source
            .lines()
            .map(|line| match line.find("//") {
                Some(at) => line[..at].to_string(),
                None => line.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("const ok = now != was;"),
            "ToggleAbove must answer with the toggle's SUCCESS in the ok slot. Answering with the new \
             state makes every unpin read as a refusal, because the client maps (false, …) to Err."
        );
        assert!(
            body.contains("[ok, now ? 'true' : 'false']"),
            "the second element must be the state the window is in AFTER the toggle"
        );
    }

    /// The enumeration the shipped extension performs must be an API the shell actually exposes.
    ///
    /// The method-list test above is self-referential by construction: it checks the client against the
    /// extension's own XML, so a JS body that calls a method GNOME Shell does not have sails through it
    /// while every window verb dies on a real session with a raw GJS error. This reads the BODY of the
    /// shipped file and pins the calls that matter:
    ///
    /// - `Shell.WindowTracker` has no `get_window_list` — verified against the Shell 51 introspection
    ///   data (the C class is the same from 45 to 51); the enumeration is
    ///   `global.display.get_tab_list(Meta.TabList.NORMAL, null)`, which is what GNOME's own altTab and
    ///   the window-calls extension use.
    /// - `Shell.Global` has no `primary_monitor` property (read out of shell-global.c's property list);
    ///   it lives on `Main.layoutManager`.
    ///
    /// A test cannot run GJS, so the enforcement is the shipped artifact's own text — which is where a
    /// reintroduced imagined API shows up first, before any session is logged into.
    #[test]
    fn the_extension_enumerates_windows_through_the_api_the_shell_exposes() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packaging/linux/gnome-shell/neuron-focus@woflolabs/extension.js"
        ))
        .expect("the bundled extension source");
        let code_only = |line: &str| -> String {
            // Same comment-blind rule the testsupport conventions use: a gate that can match a doc
            // comment proves only that somebody wrote about the fix.
            match line.find("//") {
                Some(at) => line[..at].to_string(),
                None => line.to_string(),
            }
        };
        let body: String = source.lines().map(code_only).collect::<Vec<_>>().join("\n");
        assert!(
            !body.contains("get_window_list"),
            "the extension calls Shell.WindowTracker.get_window_list(), which does not exist on any \
             supported shell — every window verb would throw TypeError on a real session while Ping \
             answers, so the chain would resolve act = BRIDGE and surface raw GJS errors. Enumerate \
             through global.display.get_tab_list(Meta.TabList.NORMAL, null)."
        );
        assert!(
            body.contains("global.display.get_tab_list(Meta.TabList.NORMAL, null)"),
            "the enumeration must be the display's tab list, with a null workspace — the call GNOME's \
             own altTab uses, and the one that reaches every window on the display"
        );
        assert!(
            !body.contains("global.primary_monitor"),
            "Shell.Global has no primary_monitor property (see shell-global.c's property list); the \
             primary monitor is Main.layoutManager.primaryMonitor"
        );
        assert!(
            body.contains("Main.layoutManager.primaryMonitor"),
            "the screen block needs the primary monitor index, which lives on Main.layoutManager"
        );
    }

    /// `present` means ANSWERING, which is not the same as "said yes". A bridge that replies
    /// `(false, 'no window')` is loaded and running — reporting it absent sends the user to log out on
    /// a session where their extension is already up, which is the worst kind of wrong.
    #[test]
    fn presence_means_answering_not_agreeing() {
        let _guard = exclusive();
        forget_presence();
        install(Arc::new(|_| Ok("(false, 'no window with that id'),".into())));
        assert!(present(), "a refusal is an ANSWER: the bridge is up and said no");
        install(Arc::new(|_| Err("ServiceUnknown: the name is not activatable".into())));
        forget_presence();
        assert!(!present(), "silence is absence");
        clear();
    }

    /// `present` follows the bridge, with the cache: a change in the answer is picked up, a repeated
    /// question inside the TTL is not asked again (which is what keeps it off the hot path).
    #[test]
    fn presence_is_cached_inside_its_window() {
        let _guard = exclusive();
        forget_presence();
        install(Arc::new(|_| Ok("(true, '2'),".into())));
        assert!(present(), "a real (ok, detail) reply is presence");
        // Cached: a transport that would now refuse is not consulted inside the TTL.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = asked.clone();
        install(Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("(true, '2'),".into())
        }));
        assert!(present(), "installing a transport re-asks it rather than serving the old answer");
        assert!(present(), "and the new answer is then cached");
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second question inside the TTL did not reach the transport"
        );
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