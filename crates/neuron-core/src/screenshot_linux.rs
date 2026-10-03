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
use std::path::PathBuf;

/// The Linux pocket id registered for `image/png` (see `clipboard_linux::LINUX_MIME_IDS`). A PNG on a
/// Linux clipboard is served as PNG: there is no DIB convention to join, and re-encoding would lose
/// the extension's exact bytes.
const CLIP_PNG: u32 = 0xC102;

/// Ask the bridge for one capture and get its PNG back. The client itself — the bus name, the gdbus
/// transport, the `(ok, detail)` parsing — lives in [`crate::bridge`], shared with every other seam.
fn call_capture(method: &str, args: &[&str]) -> Result<String, String> {
    crate::bridge::call(method, args)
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

/// The grab itself, through whichever backend this session has: the GNOME Desktop Bridge, or the
/// desktop's own screenshot tool. Touches nothing but the shell or a screenshot program, which is why
/// it is separable from the arm gate and directly testable.
fn grab(target: CaptureTarget) -> Result<Vec<u8>, String> {
    if !crate::bridge::present() {
        return tool_capture(target);
    }
    bridge_capture(target)
}

/// The compositor's own screenshot tool. Separate from [`bridge_capture`] because the two have different
/// contracts: the bridge answers with a PNG it has already written, while a tool is a program that
/// writes a file and exits — and this is the path every desktop without a shell agent takes.
fn tool_capture(target: CaptureTarget) -> Result<Vec<u8>, String> {
    let scratch = Scratch::new(target)?;
    let pixels = crate::screenshot_tools::capture(target, scratch.path())?;
    // The tool wrote a PNG; neuron owns where the bytes go from here, and the scratch copy does not
    // outlive this function.
    crate::screenshot::encode_png(&pixels)
}

/// The bridge's own capture: it writes the PNG and we read it back.
///
/// A scratch file in the run root means an existing destination is never touched (the commit creates it
/// exclusively) and nothing half-finished is left anywhere the user looks — on either outcome, because
/// the [`Scratch`] guard removes the file as it goes out of scope rather than on the paths someone
/// remembered to write.
fn bridge_capture(target: CaptureTarget) -> Result<Vec<u8>, String> {
    let scratch = Scratch::new(target)?;
    let args: Vec<String> = match target {
        // (include_cursor, path) for the screen; (include_frame, include_cursor, path) for a window.
        CaptureTarget::Window => vec!["false".into(), "false".into(), scratch.path().display().to_string()],
        _ => vec!["false".into(), scratch.path().display().to_string()],
    };
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let method = match target {
        CaptureTarget::Window => "TakeWindowScreenshot",
        _ => "TakeScreenshot",
    };
    call_capture(method, &borrowed)?;
    scratch.read()
}

/// A scratch file inside the run root's screenshot folder, removed when it goes out of scope.
///
/// A guard rather than a removal on each error path, because the success path is the one that is easy to
/// forget and did: every bridge capture left a `bridge-screen-<nanos>.png` in the user's run root,
/// unbounded, in the same directory real saves go to. Attached to the SCOPE, both cases are correct
/// without either being remembered.
struct Scratch(PathBuf);

impl Scratch {
    /// A fresh scratch file for this capture, with its folder created.
    fn new(target: CaptureTarget) -> Result<Self, String> {
        let path = scratch_path(target);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("no scratch folder for the capture ({error})"))?;
        }
        Ok(Scratch(path))
    }

    /// The path to hand the tool that writes the capture.
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    /// The bytes, which removes the file on the way out whatever happens to them. `self` is consumed
    /// rather than borrowed so the read cannot happen after the removal.
    fn read(self) -> Result<Vec<u8>, String> {
        let path = &self.0;
        std::fs::read(path).map_err(|error| {
            format!(
                "the capture tool reported success but no image was readable at {} ({error})",
                path.display()
            )
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How many capture scratch files the run root is holding right now. The only honest way to ask "did the
/// scratch file get cleaned up": the path is minted per capture, so the only stable question is about the
/// directory it lands in.
fn scratch_files() -> usize {
    std::fs::read_dir(scratch_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with("bridge-") || name.starts_with("tool-"))
                })
                .count()
        })
        .unwrap_or(0)
}

/// The folder [`scratch_path`] mints into.
fn scratch_dir() -> PathBuf {
    scratch_path(CaptureTarget::Screen)
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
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

/// The bridge's focused-window fact, read through the shared client — the same answer a caller gets
/// from [`crate::bridge::call`], with the window's own id attached.
pub fn focused_window_id() -> Option<String> {
    let raw = crate::bridge::call("ListWindows", &[]).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&raw).ok()?;
    doc.get("windows")?
        .as_array()?
        .iter()
        .find(|window| {
            window
                .get("focused")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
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
    fn calls() -> &'static Mutex<Vec<String>> {
        static CALLS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        CALLS.get_or_init(|| Mutex::new(Vec::new()))
    }

    /// Install the stub: it writes a real PNG where asked and replies `(true, '<path>')`. `failure`
    /// makes it refuse the way the shell does, with a message.
    ///
    /// The presence cache is dropped on the way in: a capture now ASKS whether the bridge is up before
    /// choosing a backend, and a cached `false` from an earlier test would send it to the tool arms.
    fn stub(failure: Option<String>) {
        crate::bridge::forget_presence();
        calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        crate::bridge::install(Arc::new(move |args: &[String]| {
            calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(args.join(" "));
            if let Some(message) = failure.clone() {
                return Ok(format!("(false, '{message}'),"));
            }
            let path = args.last().expect("a path argument");
            crate::bridge::forget_presence();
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

    /// The bridge transport is process-wide and shared with `bridge`'s own tests, so these take
    /// the ONE lock that guards it — two locks guarding one seam is a flake waiting to happen, and a
    /// test that runs against the wrong stub is how a broken reply parser stayed green.
    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        crate::testkit::seam_lock()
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
        assert!(
            calls().lock().unwrap().is_empty(),
            "not even the presence Ping: a disarmed capture touches nothing"
        );
    }

    /// The screen grab: the bridge is asked for the screen, and its PNG comes back whole.
    #[test]
    fn the_screen_grab_asks_the_bridge_and_returns_its_png() {
        let _guard = exclusive();
        let before = scratch_files();
        stub(None);
        let bytes = grab(CaptureTarget::Screen).expect("the stub answers");
        assert_eq!(bytes, png(64, 32));
        // Two calls: the Ping that chose this backend, then the capture itself. Asserting the second
        // alone would miss a capture that asked a tool first and then the bridge.
        let asked = calls().lock().unwrap().clone();
        assert!(asked[0].contains("org.neuron.Desktop.Ping"), "{asked:?}");
        assert!(asked[1].contains("org.neuron.Desktop.TakeScreenshot"), "{asked:?}");
        // The run root holds no half-finished shot — asserted through the DIRECTORY, not through a
        // recomputed path. `scratch_path` mints a fresh nanosecond name on every call, so checking one
        // after the fact is vacuously true whether or not the file the capture actually used leaked.
        assert_eq!(scratch_files(), before, "a scratch capture file was left behind");
    }

    /// The window grab asks for the focused window — mutter's window screenshot reads the focused
    /// window, so this resolves at capture time. Deliberate difference from Windows, pinned here.
    #[test]
    fn the_window_grab_asks_for_the_window_grab() {
        let _guard = exclusive();
        stub(None);
        grab(CaptureTarget::Window).expect("the stub answers");
        let asked = calls().lock().unwrap().clone();
        assert!(asked[0].contains("org.neuron.Desktop.Ping"), "{asked:?}");
        assert!(asked[1].contains("org.neuron.Desktop.TakeWindowScreenshot"), "{asked:?}");
    }

    /// Temporary: the directory count has to actually SEE a leaked file, or the assertion above is
    /// decorative again. Left in the tree only if it earns its place.
    #[test]
    fn the_scratch_count_sees_a_leaked_file() {
        let _guard = exclusive();
        let before = scratch_files();
        let leak = scratch_dir().join("bridge-screen-9999999999999999999.png");
        std::fs::write(&leak, b"not really a png").expect("write");
        assert_eq!(scratch_files(), before + 1, "the count must see a file that is really there");
        let _ = std::fs::remove_file(&leak);
        assert_eq!(scratch_files(), before, "and see it gone again");
    }

    /// A bridge that refuses is reported as itself — no "saved to", no pretend path.
    #[test]
    fn a_refusing_bridge_is_named() {
        let _guard = exclusive();
        stub(Some("the focused window vanished".into()));
        let error = grab(CaptureTarget::Screen).expect_err("the stub refuses");
        assert_eq!(error, "the focused window vanished");
    }

    /// A bridge that claims success but leaves no file is a failure, not a silent zero-byte capture.
    #[test]
    fn a_claim_without_a_file_is_a_failure() {
        let _guard = exclusive();
        crate::bridge::install(Arc::new(|_args: &[String]| {
            Ok("(true, '/tmp/neuron-no-such-shot.png'),".into())
        }));
        let error = grab(CaptureTarget::Screen).expect_err("nothing was written");
        assert!(error.contains("no image was readable"), "{error}");
    }

    /// The region mode says it is unimplemented and names the modes that work — it must never fall
    /// through to a whole-screen capture the user did not ask for.
    #[test]
    fn region_capture_names_what_works_instead_of_pretending() {
        assert!(unsupported(CaptureTarget::Region).expect("region is unimplemented").contains("screen and window"));
        assert!(unsupported(CaptureTarget::Screen).is_none());
        assert!(unsupported(CaptureTarget::Window).is_none());
    }

    /// Dimensions come out of the IHDR, so the result line can report a size for an image this
    /// process never rasterized — and a non-PNG is refused rather than reported as 0×0.
    #[test]
    fn dimensions_come_from_the_png_header_and_only_from_a_png() {
        assert_eq!(png_dimensions(&png(64, 32)).expect("ihdr"), (64, 32));
        assert!(png_dimensions(b"not a png at all").is_err());
        assert!(png_dimensions(&[]).is_err());
    }

    /// One round trip per capture: the grab is not allowed to become a conversation.
    #[test]
    fn one_bridge_call_per_grab() {
        let _guard = exclusive();
        stub(None);
        grab(CaptureTarget::Screen).expect("the stub answers");
        assert_eq!(
            calls().lock().unwrap().len(),
            2,
            "one Ping to choose the backend and one capture, and no more"
        );
    }
}
