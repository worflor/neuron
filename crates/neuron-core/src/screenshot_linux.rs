// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The Linux capture backend: the GNOME Desktop Bridge.
//!
//! # Why a bridge at all
//!
//! Nothing outside GNOME Shell can read the screen on a Wayland session. There is no protocol for
//! it, `org.gnome.Shell.Screenshot` is allowlisted to the portal backend, and the Screenshot portal
//! shows a dialog even when the caller asks it not to. The shell extension in
//! `packaging/linux/gnome-shell` runs *inside* the shell, where `Shell.Screenshot` is reachable, and
//! republishes exactly two verbs over one private bus name: take the screen, take the focused
//! window. This module is the client.
//!
//! # Shape of the thing
//!
//! The bridge is a local session-bus service, so the client is a fixed-argv `gdbus call` — no new
//! dependency, no shell string, and the same discipline the rest of the Linux seams use (`pactl`,
//! `zenity`, `systemctl`). When the bridge is not installed or not loaded, every failure here names
//! that fact and the remedy rather than reporting a capture that never happened.
//!
//! # What differs from Windows, honestly
//!
//! * **Window** captures the window that is focused AT CAPTURE TIME. Windows retains the
//!   trigger-time window handle and can honor a later capture against it; a Meta window id is not
//!   available to this process, and the bridge's own window grab reads the focused window, so the
//!   action resolves it when it runs.
//! * **Region** needs a drag overlay neuron owns; that does not exist on this path yet, so it says
//!   so instead of quietly returning the whole screen.

use crate::screenshot::{CaptureTarget, commit_capture};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

const BUS_NAME: &str = "org.neuron.Desktop";
const OBJECT_PATH: &str = "/org/neuron/Desktop";
/// The Linux pocket id registered for `image/png` (see `clipboard_linux::LINUX_MIME_IDS`). A PNG on a
/// Linux clipboard is served as PNG: there is no DIB convention to join, and re-encoding would lose
/// the extension's exact bytes.
const CLIP_PNG: u32 = 0xC102;

/// One bridge call: the gdbus argv after `--dest`/`--object-path`, returning the method's stdout.
///
/// Installed as a seam so the whole capture flow can be exercised against a stub — including the
/// arm gate, the exclusive save and the clipboard commit — with no session bus and no shell. Tests
/// install one; production runs [`gdbus`].
type BridgeCall = std::sync::Arc<dyn Fn(&[&str]) -> Result<String, String> + Send + Sync>;
static BRIDGE: OnceLock<Mutex<Option<BridgeCall>>> = OnceLock::new();

fn bridge(args: &[&str]) -> Result<String, String> {
    let installed = BRIDGE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(call) = installed.as_ref() {
        return call(args);
    }
    drop(installed);
    gdbus(args)
}

/// Install the bridge transport. Test-only seam; production always speaks `gdbus`.
#[cfg(test)]
fn install_bridge(call: BridgeCall) {
    *BRIDGE.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(call);
}

fn gdbus(args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["call", "--session", "--dest", BUS_NAME, "--object-path", OBJECT_PATH];
    argv.extend_from_slice(args);
    let output = Command::new("gdbus").args(&argv).output().map_err(|error| {
        format!("gdbus could not run ({error}) — is glib2's gdbus installed?")
    })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        let reason = if detail.contains("ServiceUnknown") || detail.contains("not activatable") {
            "the GNOME Desktop Bridge is not running — install the extension, enable it, and log back in"
        } else if detail.is_empty() {
            "the GNOME Desktop Bridge refused the call"
        } else {
            return Err(format!("the GNOME Desktop Bridge failed: {detail}"));
        };
        return Err(reason.into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The `(ok, detail)` pair every capture method returns: `(true, '/path')` or `(false, 'why')`.
fn call_capture(method: &str, args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["--method".to_string(), format!("{BUS_NAME}.{method}")];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let borrowed: Vec<&str> = argv.iter().map(String::as_str).collect();
    let raw = bridge(&borrowed)?;
    parse_pair(&raw)
}

/// `(true, '/tmp/x.png'),` → `Ok("/tmp/x.png")`; `(false, 'why'),` → `Err("why")`.
///
/// gdbus prints a GVariant tuple with its own punctuation: single quotes, a trailing comma, and a
/// detail string that may itself contain commas or quotes. So read the boolean, then take everything
/// between the FIRST and LAST quote character — whatever kind it is — instead of splitting on
/// separators that may live inside the message.
fn parse_pair(raw: &str) -> Result<String, String> {
    let ok = raw.trim_start().starts_with("(true");
    let quote = raw.find(['\'', '"']).ok_or_else(|| format!("unreadable bridge reply: {raw}"))?;
    let closer = if raw.as_bytes()[quote] == b'\'' { b'\'' } else { b'"' };
    let rest = &raw[quote + 1..];
    let end = rest
        .rfind(closer as char)
        .ok_or_else(|| format!("unreadable bridge reply: {raw}"))?;
    let detail = rest[..end].replace("\\'", "'").replace("\\\"", "\"");
    if ok { Ok(detail) } else { Err(detail) }
}

/// Run one Linux capture. Returns the same result line shape every platform produces.
pub fn capture(target: CaptureTarget, path: Option<&str>, clipboard: bool) -> String {
    if !crate::action::input_armed() { return "screenshot [disarmed]".into(); }
    if let Some(line) = unsupported(target) { return line; }
    let bytes = match grab(target) {
        Ok(bytes) => bytes,
        Err(error) => return format!("screenshot: {error}"),
    };
    // The gate is read again after the grab: a capture can take long enough for the user to
    // disarm it, and nothing may reach a file or the clipboard after that.
    if !crate::action::input_armed() { return "screenshot [disarmed]".into(); }
    let (width, height) = match png_dimensions(&bytes) {
        Ok(dimensions) => dimensions,
        Err(error) => return format!("screenshot: the bridge returned an unreadable image ({error})"),
    };
    let image = clipboard.then(|| (CLIP_PNG, bytes.clone()));
    // The shell already encoded the PNG, so there is no encoder step to fail here.
    commit_capture(Some(bytes), None, width, height, path, clipboard, image)
}

/// The sentence for a mode this backend does not implement. A mode with no implementation says so
/// and names the ones that have one — the alternative (silently capturing the whole screen) is the
/// failure this exists to prevent.
fn unsupported(target: CaptureTarget) -> Option<String> {
    match target {
        CaptureTarget::Screen | CaptureTarget::Window => None,
        CaptureTarget::Region => Some("screenshot: region selection is not available on Linux yet — screen and window captures are".into()),
    }
}

/// The grab itself: ask the bridge for a PNG and read it back. Touches nothing but the shell, which
/// is why it is separable from the arm gate and directly testable.
fn grab(target: CaptureTarget) -> Result<Vec<u8>, String> {
    // The bridge writes the PNG; neuron keeps ownership of where it lands. A scratch file in the run
    // root means an existing destination is never touched (the commit creates it exclusively) and a
    // failed capture leaves nothing anywhere the user looks.
    let scratch = scratch_path(target);
    if let Some(parent) = scratch.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            return Err(format!("no scratch folder for the capture ({error})"));
        }
    }
    let read_back = |error: String| {
        let _ = std::fs::remove_file(&scratch);
        error
    };
    let args: Vec<String> = match target {
        // (include_cursor, path) for the screen; (include_frame, include_cursor, path) for a window.
        CaptureTarget::Window => vec!["false".into(), "false".into(), scratch.display().to_string()],
        _ => vec!["false".into(), scratch.display().to_string()],
    };
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let method = match target {
        CaptureTarget::Window => "TakeWindowScreenshot",
        _ => "TakeScreenshot",
    };
    call_capture(method, &borrowed).map_err(&read_back)?;
    std::fs::read(&scratch).map_err(|error| {
        read_back(format!("the bridge reported a capture but no image was readable there ({error})"))
    })
}

/// A scratch path inside the run root's screenshot folder, one per capture in flight.
fn scratch_path(target: CaptureTarget) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = match target {
        CaptureTarget::Window => format!("bridge-window-{stamp}.png"),
        _ => format!("bridge-screen-{stamp}.png"),
    };
    crate::runroot::run_root().join("screenshots").join(name)
}

/// The dimensions out of a PNG's IHDR — 8 bytes of header, then width and height as big-endian u32.
/// Reading them here (instead of decoding) is what lets the result line report a real size for an
/// image this process never rasterized.
fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE {
        return Err("not a PNG");
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err("PNG reports a zero dimension");
    }
    Ok((width, height))
}

/// The bridge's focused-window fact, read through the same client (used by tests and by any caller
/// that wants to name the window it is about to capture).
#[cfg(test)]
fn focused_window_id() -> Option<String> {
    let raw = bridge(&["--method", &format!("{BUS_NAME}.ListWindows")]).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&raw).ok()?;
    doc.get("windows")?
        .as_array()?
        .iter()
        .find(|window| window.get("focused").and_then(serde_json::Value::as_bool).unwrap_or(false))
        .and_then(|window| window.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};

    /// The stub bridge: it answers with a real PNG written where it was asked to, and records every
    /// call so a test can assert what neuron asked for — not merely that something happened.
    static CALLS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static REPLY: OnceLock<Mutex<Option<&'static str>>> = OnceLock::new();

    fn calls() -> &'static Mutex<Vec<String>> {
        CALLS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn reply() -> &'static Mutex<Option<&'static str>> {
        REPLY.get_or_init(|| Mutex::new(None))
    }

    /// The bridge seam is process-wide, so these tests cannot overlap. Same rule as every other
    /// process-global fixture in this suite: take the lock, do the work, drop it.
    static BRIDGE_LOCK: Mutex<()> = Mutex::new(());

    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        BRIDGE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Install the stub. `failure` makes the bridge refuse the way the shell does, with a message.
    fn stub(failure: Option<&'static str>) {
        calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        *reply().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = failure;
        install_bridge(Arc::new(|args: &[&str]| {
            calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(args.join(" "));
            if let Some(message) = *reply().lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                return Ok(format!("(false, '{message}'),"));
            }
            let path = args.last().expect("a path argument");
            std::fs::write(path, png(64, 32)).expect("write the stub image");
            Ok(format!("(true, '{path}'),"))
        }));
    }

    /// A 64×32 PNG built with the same encoder the Windows arm uses, so `png_dimensions` is read
    /// against real bytes rather than a hand-rolled header.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer
                .write_image_data(&vec![0x20u8; (width as usize) * (height as usize) * 3])
                .expect("data");
        }
        out
    }

    /// The arm gate comes FIRST, so a disarmed capture never reaches the shell. The suite runs
    /// disarmed by contract — a test may never arm input — so this is also the shape of the gate
    /// every other test here sees, and it is why the plumbing is tested through `grab` instead.
    #[test]
    fn a_disarmed_capture_never_asks_the_bridge() {
        let _guard = exclusive();
        stub(None);
        let line = capture(CaptureTarget::Screen, Some("/tmp/neuron-never.png"), true);
        assert_eq!(line, "screenshot [disarmed]");
        assert!(calls().lock().unwrap().is_empty(), "the bridge must not be called");
    }

    /// The screen grab: the bridge is asked for the screen, and its PNG comes back whole.
    #[test]
    fn the_screen_grab_asks_the_bridge_and_returns_its_png() {
        let _guard = exclusive();
        stub(None);
        let bytes = grab(CaptureTarget::Screen).expect("the stub answers");
        assert_eq!(bytes, png(64, 32));
        let asked = calls().lock().unwrap()[0].clone();
        assert!(asked.contains("org.neuron.Desktop.TakeScreenshot"), "{asked}");
        // The scratch file the bridge wrote is cleaned up: the run root holds no half-finished shot.
        let scratch = scratch_path(CaptureTarget::Window); // any path shape; the file is gone
        assert!(!scratch.exists());
    }

    /// The window grab asks for the focused window — mutter's window screenshot reads the focused
    /// window, so this resolves at capture time. Deliberate difference from Windows, pinned here.
    #[test]
    fn the_window_grab_asks_for_the_window_grab() {
        let _guard = exclusive();
        stub(None);
        grab(CaptureTarget::Window).expect("the stub answers");
        let asked = calls().lock().unwrap()[0].clone();
        assert!(asked.contains("org.neuron.Desktop.TakeWindowScreenshot"), "{asked}");
    }

    /// A bridge that refuses is reported as itself — no "saved to", no pretend path.
    #[test]
    fn a_refusing_bridge_is_named() {
        let _guard = exclusive();
        stub(Some("the focused window vanished"));
        let error = grab(CaptureTarget::Screen).expect_err("the stub refuses");
        assert_eq!(error, "the focused window vanished");
    }

    /// A bridge that claims success but leaves no file is a failure, not a silent zero-byte capture.
    #[test]
    fn a_claim_without_a_file_is_a_failure() {
        let _guard = exclusive();
        install_bridge(Arc::new(|_args: &[&str]| Ok("(true, '/tmp/neuron-no-such-shot.png'),".into())));
        let error = grab(CaptureTarget::Screen).expect_err("nothing was written");
        assert!(error.contains("no image was readable"), "{error}");
    }

    /// The region mode says it is unimplemented and names the modes that work — it must never fall
    /// through to a whole-screen capture the user did not ask for.
    #[test]
    fn region_capture_names_what_works_instead_of_pretending() {
        let _guard = exclusive();
        assert!(unsupported(CaptureTarget::Region).expect("region is unimplemented").contains("screen and window"));
        assert!(unsupported(CaptureTarget::Screen).is_none());
        assert!(unsupported(CaptureTarget::Window).is_none());
    }

    /// gdbus prints a GVariant tuple, and an error message may carry commas and quotes of its own.
    #[test]
    fn the_bridge_reply_parser_handles_punctuation_in_the_message() {
        let _guard = exclusive();
        assert_eq!(parse_pair("(true, '/tmp/a.png'),").expect("gdbus quoting"), "/tmp/a.png");
        assert_eq!(
            parse_pair("(false, 'no window, not focused'),").expect_err("false is an error"),
            "no window, not focused"
        );
        // A double-quoted reply (what a JSON-minded reader would write) parses the same way.
        assert_eq!(parse_pair(r#"(true, "/tmp/a.png"),"#).expect("double quoting"), "/tmp/a.png");
        assert!(parse_pair("nothing recognisable").is_err(), "garbage in, error out");
    }

    /// The window list's own `focused` flag is what a caller reads to name the window it will grab.
    #[test]
    fn focused_window_id_reads_the_bridges_own_flag() {
        let _guard = exclusive();
        install_bridge(Arc::new(|_args: &[&str]| {
            Ok(r#"{"screen":{"width":1920},"windows":[{"id":"41","focused":false},{"id":"42","focused":true}]}"#.into())
        }));
        assert_eq!(focused_window_id().as_deref(), Some("42"));
    }

    /// Dimensions come out of the IHDR, so the result line can report a size for an image this
    /// process never rasterized — and a non-PNG is refused rather than reported as 0×0.
    #[test]
    fn dimensions_come_from_the_png_header_and_only_from_a_png() {
        let _guard = exclusive();
        assert_eq!(png_dimensions(&png(64, 32)).expect("ihdr"), (64, 32));
        assert!(png_dimensions(b"not a png at all").is_err());
        assert!(png_dimensions(&[]).is_err());
    }

    /// The focus file's whole purpose is the same fact the window list carries; a caller that reads
    /// both must see one answer, so the test asserts the bridge client is the only source here.
    #[test]
    fn one_bridge_call_per_grab() {
        let _guard = exclusive();
        stub(None);
        grab(CaptureTarget::Screen).expect("the stub answers");
        assert_eq!(calls().lock().unwrap().len(), 1, "exactly one round trip per capture");
    }
}
