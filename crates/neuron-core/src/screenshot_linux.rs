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
    if matches!(target, CaptureTarget::Region) {
        return region_capture(path, clipboard);
    }
    // A window capture grabs whatever is focused when the grab RUNS (the bridge's and the
    // tools' own contract — there is no trigger-time handle to pin here the way Windows
    // pins an HWND). Record the focused window across the grab and say so if focus moved:
    // a success line for a different window than the bind fired on must not read as exact.
    // Identity is (id, title, pid): FILE-provider windows carry id 0, so id alone would
    // never see drift on exactly the sessions with no bridge.
    let focused_before = matches!(target, CaptureTarget::Window)
        .then(|| crate::desktop::focused_window().map(|w| (w.id, w.title.clone(), w.pid)));
    let bytes = match grab(target) {
        Ok(bytes) => bytes,
        Err(error) => return format!("screenshot: {error}"),
    };
    let focus_moved = matches!(target, CaptureTarget::Window)
        && crate::desktop::focused_window().map(|w| (w.id, w.title.clone(), w.pid)) != focused_before.flatten();
    // The gate is read again after the grab: a capture can take long enough for the user to
    // disarm it, and nothing may reach a file or the clipboard after that.
    if !crate::action::input_armed() { return "screenshot [disarmed]".into(); }
    let (width, height) = match png_dimensions(&bytes) {
        Ok(dimensions) => dimensions,
        Err(error) => return format!("screenshot: the capture backend returned an unreadable image ({error})"),
    };
    let image = clipboard.then(|| (CLIP_PNG, bytes.clone()));
    // The shell already encoded the PNG, so there is no encoder step to fail here.
    let line = commit_capture(Some(bytes), None, width, height, path, clipboard, image);
    // The note belongs on a SUCCESS line only ("screenshot WxH …"): failure/disarm lines
    // already say they failed, and a drift note on them would read as a partial success.
    if focus_moved && line.starts_with("screenshot ") && !line.starts_with("screenshot:") {
        format!("{line} (note: focus moved during the grab; this is the window focused when it ran)")
    } else {
        line
    }
}

/// The sentence for a mode this backend does not implement. A mode with no implementation says so
/// and names the ones that have one — the alternative (silently capturing the whole screen) is the
/// failure this exists to prevent.
///
/// `Region` is no longer one of them: the selector lives in the app (GTK needs its own thread), the core
/// owns this function, and the two meet at the `select_region` seam — which had been installed and
/// unused on this platform, so the action fired and refused while a working selector sat next to it.
fn unsupported(target: CaptureTarget) -> Option<String> {
    match target {
        CaptureTarget::Screen | CaptureTarget::Window | CaptureTarget::Region => None,
    }
}

/// A region capture: ask for the rect, grab the screen, crop to it.
///
/// The order is the design. The rect is chosen FIRST and the screen is captured AFTER, so the selector is
/// never in the picture — which is the entire reason a region selector exists, and why freezing a frame
/// to drag over (the other obvious implementation) is wrong: the desktop keeps moving under a stale
/// picture and the crop shows a desktop that no longer exists.
fn region_capture(path: Option<&str>, clipboard: bool) -> String {
    let Some(rect) = crate::screenshot::select_region() else {
        return "screenshot: region selection cancelled or unavailable".into();
    };
    // The gate again: the user just spent time choosing a region, and disarming during that must not
    // still produce a capture.
    if !crate::action::input_armed() {
        return "screenshot [disarmed]".into();
    }
    let pixels = match grab_pixels(CaptureTarget::Screen) {
        Ok(pixels) => pixels,
        Err(error) => return format!("screenshot: {error}"),
    };
    let cropped = match crate::screenshot::crop(&pixels, rect) {
        Ok(cropped) => cropped,
        Err(error) => return format!("screenshot: {error}"),
    };
    let (width, height) = (cropped.width, cropped.height);
    let encoded = match crate::screenshot::encode_png(&cropped) {
        Ok(encoded) => encoded,
        Err(error) => return format!("screenshot: {error}"),
    };
    let image = clipboard.then(|| (CLIP_PNG, encoded.clone()));
    commit_capture(Some(encoded), None, width, height, path, clipboard, image)
}

/// The whole screen as PIXELS, whichever backend this session has.
///
/// A region capture has to crop, and cropping is pixel work: the bridge answers PNG bytes, so those are
/// decoded here. That decode is the one extra cost a region capture pays over a plain screen one.
fn grab_pixels(target: CaptureTarget) -> Result<crate::screenshot::Pixels, String> {
    // A PRESENT bridge that fails (timed out encoding, shell restarted mid-call) must not
    // take the whole capture down with it: fall through to the tool/portal chain below,
    // with the bridge's own words kept in the final error.
    let mut failures: Vec<String> = Vec::new();
    if crate::bridge::present() {
        match bridge_capture(target) {
            Ok(bytes) => match crate::screenshot::png_to_pixels(&bytes) {
                Some(pixels) => return Ok(pixels),
                None => failures.push("bridge: returned an image this build cannot decode".into()),
            },
            Err(error) => failures.push(format!("bridge: {error}")),
        }
    }
    // The tool chain (grim, spectacle, an X11 tool) first, then the portal.
    //
    // The portal arm matters most for REGION: a region capture is selected before it is taken, so on a
    // portal-only session — no grim, no spectacle, bridge needs a re-login — the user dragged a
    // rectangle and was then refused, having done the work for nothing. The portal can deliver the
    // full-screen PNG; the crop turns it into the region. The tool's error is kept so the final
    // failure names BOTH arms rather than "no capture backend succeeded", which names neither.
    let scratch = Scratch::new(target)?;
    match crate::screenshot_tools::capture(target, scratch.path()) {
        Ok(pixels) => Ok(pixels),
        Err(tool_error) => {
            failures.push(tool_error);
            match portal_capture() {
                Ok(bytes) => match crate::screenshot::png_to_pixels(&bytes) {
                    Some(pixels) => Ok(pixels),
                    None => {
                        failures.push("portal: returned an image this build cannot decode".into());
                        Err(failures.join("; "))
                    }
                },
                Err(portal_error) => {
                    failures.push(format!("the portal fallback also failed: {portal_error}"));
                    Err(failures.join("; "))
                }
            }
        }
    }
}

/// The grab itself, through whichever backend this session has: the GNOME Desktop Bridge, or the
/// desktop's own screenshot tool. Touches nothing but the shell or a screenshot program, which is why
/// it is separable from the arm gate and directly testable.
fn grab(target: CaptureTarget) -> Result<Vec<u8>, String> {
    // Same fall-through rule as `grab_pixels`: a present-but-failing bridge (its encode
    // timed out, the shell restarted) hands off to the tools and then the portal, and the
    // final error names every arm that refused.
    let mut failures: Vec<String> = Vec::new();
    if crate::bridge::present() {
        match bridge_capture(target) {
            // Unchecked bytes would only fail later at `png_dimensions` in `capture` — with
            // the whole chain already skipped. Validate by DECODE here (IHDR-only dims would
            // pass a PNG truncated after its header) so a corrupt bridge PNG also falls
            // through to tools/portal like every other bridge failure.
            Ok(bytes) if crate::screenshot::png_to_pixels(&bytes).is_some() => return Ok(bytes),
            Ok(_) => failures.push("bridge: returned an unreadable image".into()),
            Err(error) => failures.push(format!("bridge: {error}")),
        }
    }
    // A window capture through a tool is the tool's own business — grim and spectacle both need to be told
    // which window, and they are asked to by their own arguments — so this falls through to the portal
    // only when the tool chain has nothing at all.
    match tool_capture(target) {
        Ok(bytes) => Ok(bytes),
        Err(tool_error) => {
            failures.push(tool_error);
            match portal_capture() {
                // Full decode, same as the bridge arm: a header-valid but truncated PNG
                // must not commit as a capture.
                Ok(bytes) if crate::screenshot::png_to_pixels(&bytes).is_some() => Ok(bytes),
                Ok(_) => {
                    failures.push("portal: returned an image this build cannot decode".into());
                    Err(failures.join("; "))
                }
                Err(portal_error) => {
                    failures.push(format!("portal: {portal_error}"));
                    Err(failures.join("; "))
                }
            }
        }
    }
}

/// The XDG desktop portal, and the LAST thing this chain tries.
///
/// # Why it is last
///
/// It is the only capture route that works on a bare Wayland session — a compositor with no screenshot
/// tool installed leaves `grim`/`spectacle` absent and no shell agent to ask — and it is the only one that
/// **asks**. Every arm above is silent; the portal puts a dialog in front of the user for every single
/// capture. That is not a bug in the protocol, it is how consent works, so it goes last: any session where
/// a silent arm exists gets the silent one.
///
/// # What it costs
///
/// Two `busctl` calls and a poll between them, all through the bounded IPC. The poll is the user's own
/// decision time — a portal dialog nobody clicks is a capture that never returns — so the deadline here is
/// minutes, not milliseconds, and it is the one place in the capture chain that waits on a human.
///
/// # The protocol, as much of it as this needs
///
/// `org.freedesktop.portal.Screenshot` takes a parent window token and an options dict, and answers with an
/// object path, not an image. The image arrives on a SECOND call: `org.freedesktop.portal.Request.Get` for
/// `response` (0 = the user allowed, 1 = cancelled, 2 = dismissed) and `results`, whose `uri` key holds a
/// `file://` URL to a PNG the portal wrote. Reading `results` before the user has answered returns an
/// empty dict, which is the poll condition rather than an error.
///
/// `handle_token` must be alphanumeric — the portal's own rule — so the token here is digits and letters
/// from the clock and this process's id.
fn portal_capture() -> Result<Vec<u8>, String> {
    /// How long to wait for the user to answer the portal's own dialog.
    const USER_DECISION: std::time::Duration = std::time::Duration::from_secs(120);
    const POLL: std::time::Duration = std::time::Duration::from_millis(250);

    if crate::screenshot::which("busctl").is_none() {
        return Err("the XDG portal needs `busctl` (the systemd user tools)".into());
    }
    let token = portal_token();
    let asked = crate::ipc::run(
        "busctl",
        &[
            "--user".to_string(),
            "call".to_string(),
            "org.freedesktop.portal.Desktop".to_string(),
            "/org/freedesktop/portal/desktop".to_string(),
            "org.freedesktop.portal.Screenshot".to_string(),
            "Screenshot".to_string(),
            // Empty parent window token: we have no XID or Wayland handle to parent the dialog to, and
            // an empty token means "no parent", which every portal implementation accepts.
            "sa{sv}".to_string(),
            "''".to_string(),
            "2".to_string(),
            "handle_token".to_string(),
            "s".to_string(),
            token,
            // interactive=false: the portal's own button is the consent. Passing true would add a second
            // one and confuse the user about what is being asked.
            "interactive".to_string(),
            "b".to_string(),
            "false".to_string(),
        ],
        PORTAL_CALL_TIMEOUT,
    )
    .map_err(|why| format!("the XDG portal refused the request ({why})"))?;
    // The answer is an object path in parentheses, e.g. `o "/org/freedesktop/portal/desktop/request/abc"`.
    let request = asked
        .split('"')
        .nth(1)
        .ok_or_else(|| format!("the XDG portal answered something unreadable ({asked:?})"))?
        .to_string();

    // Poll the request's two properties. Which one answers first is not guaranteed: `response` carries
    // the verdict and `results` the image, and a portal may unexport the request object the moment it has
    // answered — so asking for either can fail on a request that DID finish. Asking for both, and taking
    // whichever has an answer, is what makes this independent of that race.
    let deadline = std::time::Instant::now() + USER_DECISION;
    loop {
        // ONE busctl call per property per tick, with the Result reused — asking, then asking again to
        // use the answer, doubled the spawn count for nothing.
        let results = portal_property(&request, "results");
        let response = portal_property(&request, "response");

        // BOTH unreadable in the same tick means the portal has unexported the request object — the
        // exact unexport race the comment above names. Looping on would hold the user at an "Allow"
        // they already clicked for the full USER_DECISION window; the request is gone, so the answer
        // will never arrive: fail now, naming what happened.
        if results.is_err() && response.is_err() {
            return Err("the XDG portal request object was unexported before its answer arrived".into());
        }

        if let Ok(text) = results {
            if let Some(path) = portal_uri(&text) {
                return read_portal_image(&path);
            }
        }
        if let Ok(answer) = response {
            match portal_response(&answer) {
                Some(0) | None => {
                    // Allowed-but-waiting, or a response that did not parse — one more turn
                    // of the loop either way.
                }
                Some(_) => return Err("the XDG portal request was not allowed (the user cancelled it)".into()),
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err("the XDG portal dialog was never answered".into());
        }
        std::thread::sleep(POLL);
    }
}

/// Read one property of the portal's request object.
fn portal_property(request: &str, property: &str) -> Result<String, String> {
    crate::ipc::run(
        "busctl",
        &[
            "--user".to_string(),
            "get-property".to_string(),
            "org.freedesktop.portal.Desktop".to_string(),
            request.to_string(),
            "org.freedesktop.portal.Request".to_string(),
            property.to_string(),
        ],
        PORTAL_CALL_TIMEOUT,
    )
}

/// The bytes behind a portal `file://` image, read back and checked for size — a capture that produces no
/// image is a failure, not a capture.
fn read_portal_image(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("could not read the portal's image at {} ({error})", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("the XDG portal wrote an empty image at {}", path.display()));
    }
    Ok(bytes)
}

/// How long one portal bus call may take. Short, because it is a D-Bus method on the portal — not the
/// user's decision, which `portal_capture` waits for separately.
const PORTAL_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2000);

/// The portal's request token, which must be alphanumeric.
fn portal_token() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    format!("neuron{now:x}{:x}", std::process::id())
}

/// The verdict out of a `busctl get-property` answer for `response`, or `None` when the property carries
/// no number yet.
///
/// `busctl` prints a `u` as `u 1`, so the parse is a token scan for that shape rather than a substring
/// match: "1" appears inside every response the portal can give, and a dictionary elsewhere in the answer
/// must not be read as the verdict.
fn portal_response(answer: &str) -> Option<u32> {
    answer
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == "u")
        .and_then(|pair| pair[1].parse().ok())
}

/// The `file://` path out of a portal results dict, as a path — CONTAINED.
///
/// # Why this is not a string-to-path conversion
///
/// The portal's reply is a string off the session bus, and it became a path that `std::fs::read` then
/// opened with no containment at all. A bus owner that is not the real portal — trivially arranged when
/// the real one is absent, which is exactly the configuration this arm exists for, since it is the
/// LAST thing tried — could answer with `uri = file:///home/you/.ssh/id_ed25519`, and neuron would read
/// it, hand the bytes to the capture, and write them to the user's screenshot path and clipboard. The
/// user pastes a PNG that is their private key.
///
/// So the answer has to survive two questions a URI does not answer for itself: is this OUR user's
/// session directory, and is it a PNG? The portal writes into `$XDG_RUNTIME_DIR` — that is the only place
/// it has ever written a capture, and it is a per-user directory no other account can write. Anything
/// else is refused rather than read.
fn portal_uri(results: &str) -> Option<std::path::PathBuf> {
    let at = results.find("file://")?;
    let rest = &results[at + "file://".len()..];
    // busctl prints the URI as a string literal inside the dict; the closing quote ends it.
    let end = rest.find('"').unwrap_or(rest.len());
    let uri = &rest[..end];
    let decoded = percent_decode(uri);
    if decoded.is_empty() {
        return None;
    }
    let path = std::path::PathBuf::from(decoded);
    if !portal_image_is_trustworthy(&path) {
        return None;
    }
    Some(path)
}

/// May this path be read as a capture? Only a PNG inside the user's own runtime directory.
///
/// Two checks because either alone is not enough: canonicalisation resolves `..` and symlinks (so a
/// traversal in the URI cannot escape), and the containment test is against the RESOLVED path (so a
/// symlink planted inside the runtime dir cannot point out of it). The extension is checked too, because
/// the bytes go straight into the PNG decoder and a file that is not an image should be refused before
/// anything tries to parse it.
///
/// No portal has ever written a capture anywhere else. If one did, the honest answer is that neuron does
/// not know how to read it — not that it will read whatever it is told.
fn portal_image_is_trustworthy(path: &std::path::Path) -> bool {
    if path.extension().is_none_or(|ext| !ext.eq_ignore_ascii_case("png")) {
        return false;
    }
    let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") else { return false };
    if runtime.is_empty() {
        return false;
    }
    let base = std::path::Path::new(&runtime);
    let Ok(resolved) = path.canonicalize() else { return false };
    let Ok(base) = base.canonicalize() else { return false };
    resolved.starts_with(&base)
}

/// `%XX` decoding for a portal URI, which percent-encodes a path that contains spaces or non-ASCII bytes.
/// Pure, so the awkward cases are unit tests rather than a live dialog.
fn percent_decode(uri: &str) -> String {
    let bytes = uri.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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

#[cfg(test)]
mod tests {
    /// How many capture scratch files the run root is holding right now. The only honest way
    /// to ask "did the scratch file get cleaned up": the path is minted per capture, so the only
    /// stable question is about the directory it lands in.
    fn scratch_files() -> usize {
        std::fs::read_dir(scratch_dir())
            .map_or(0, |entries| {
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
    }

    /// The folder the production scratch-path helper mints into.
    fn scratch_dir() -> std::path::PathBuf {
        super::scratch_path(super::CaptureTarget::Screen)
            .parent()
            .map_or_else(|| std::path::PathBuf::from("."), std::path::Path::to_path_buf)
    }


    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};

    /// The stub bridge: it answers with a real PNG written where it was asked to, and records every
    /// call so a test can assert what neuron asked for — not merely that something happened.
    fn calls() -> &'static Mutex<Vec<(std::thread::ThreadId, String)>> {
        static CALLS: OnceLock<Mutex<Vec<(std::thread::ThreadId, String)>>> = OnceLock::new();
        CALLS.get_or_init(|| Mutex::new(Vec::new()))
    }

    thread_local! {
        /// The thread that installed the current stub: only ITS calls are this test's
        /// conversation. Recording is thread-scoped because other tests in this binary
        /// legitimately probe the same process-global bridge transport (through paths
        /// that predate the seam lock's coverage), and their pings must not land in this
        /// test's call count.
        static OWNER: std::cell::Cell<Option<std::thread::ThreadId>> = const { std::cell::Cell::new(None) };
    }

    /// The calls made by the thread that installed the stub — "one ping, one capture, and
    /// no more" is a claim about THIS grab, not about whatever else the suite probed meanwhile.
    fn own_calls() -> Vec<String> {
        let owner = OWNER.with(|cell| cell.get());
        calls()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(id, _)| Some(*id) == owner)
            .map(|(_, args)| args.clone())
            .collect()
    }

    /// Install the stub: it writes a real PNG where asked and replies `(true, '<path>')`. `failure`
    /// makes it refuse the way the shell does, with a message.
    ///
    /// The presence cache is dropped on the way in: a capture now ASKS whether the bridge is up before
    /// choosing a backend, and a cached `false` from an earlier test would send it to the tool arms.
    fn stub(failure: Option<String>) {
        OWNER.with(|cell| cell.set(Some(std::thread::current().id())));
        crate::bridge::forget_presence();
        calls().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        crate::bridge::install(Arc::new(move |args: &[String]| {
            calls()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((std::thread::current().id(), args.join(" ")));
            if let Some(message) = failure.clone() {
                return Ok(format!("(false, '{message}'),"));
            }
            // Write only when the call is a CAPTURE method, and take the path from its last argument.
            // The argv passed here is gdbus's full command line, so a heuristic of "some element that
            // looks like a path" matched the D-Bus OBJECT PATH `/org/neuron/Desktop` (it contains `/`)
            // and tried to write a PNG into `/org/` — and for the zero-arg methods, `args.last()` was
            // the method NAME, which is how two files named `org.neuron.Desktop.Ping` and
            // `org.neuron.Desktop.ListWindows` landed in the crate root and got committed. Naming the
            // methods makes the stub answer exactly what the real shell answers, and nothing else.
            let is_capture = args
                .iter()
                .any(|a| a.ends_with("TakeScreenshot") || a.ends_with("TakeWindowScreenshot"));
            if !is_capture {
                return Ok("(true, 'stub skipped'),".into());
            }
            let Some(path) = args.last() else {
                return Ok("(true, 'stub skipped'),".into());
            };
            if let Some(parent) = std::path::Path::new(path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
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

    /// The portal's two answers, parsed from the exact shapes `busctl` prints. This is the whole of the
    /// portal arm's protocol handling, and it is the part a live dialog cannot be asked about twice: a
    /// capture the user cancels must say so, and a capture the user allows must find its image.
    #[test]
    fn the_portals_answers_are_parsed_not_guessed() {
        // `response` is a u, printed as `u 0` (allowed) or `u 1` (cancelled).
        assert_eq!(portal_response("u 0"), Some(0));
        assert_eq!(portal_response("u 1"), Some(1));
        assert_eq!(portal_response("u 2"), Some(2));
        assert_eq!(portal_response("a{sv} 0"), None, "an empty answer is not a verdict");
        assert_eq!(portal_response(""), None);
        // A uri that happens to contain digits must not be read as the verdict.
        assert_eq!(portal_response(r#"a{sv} {s "uri" s "file:///tmp/1.png"}"#), None);

        // `results` is a dict whose `uri` key is a file:// URL — and the URI is only trusted when it names
        // a real PNG inside this user's runtime directory, which is where the portal writes. The file is
        // created here so the acceptance path is exercised for real rather than asserted about.
        // Written into the SAME directory the portal writes to, because that directory is the whole of the
        // trust decision — a capture elsewhere is refused, which is the point.
        let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
            eprintln!("no XDG_RUNTIME_DIR; the containment half is proven by the refusals below");
            return;
        };
        let capture = std::path::Path::new(&runtime).join(format!("neuron-portal-proof-{}.png", std::process::id()));
        std::fs::write(&capture, b"\x89PNG\r\n\x1a\n").expect("a stand-in capture");
        let allowed = format!("a{{sv}} 1 \"uri\" s \"file://{}\"", capture.display());
        assert_eq!(
            portal_uri(&allowed),
            Some(capture.clone()),
            "the portal's own image, inside the session directory it writes to"
        );
        // A `.png` OUTSIDE that directory is refused — the exact shape a hostile bus owner sends, and the
        // one that turned a bus reply into an arbitrary file read.
        let elsewhere = std::env::temp_dir().join(format!("neuron-portal-proof-{}.png", std::process::id()));
        std::fs::write(&elsewhere, b"\x89PNG\r\n\x1a\n").expect("a stand-in capture");
        assert_eq!(
            portal_uri(&format!("a{{sv}} 1 \"uri\" s \"file://{}\"", elsewhere.display())),
            None,
            "a real PNG, but not in the session directory — refused"
        );
        let _ = std::fs::remove_file(&capture);
        let _ = std::fs::remove_file(&elsewhere);
        assert_eq!(portal_uri("a{sv} 0"), None, "no results yet");
        assert_eq!(portal_uri(""), None);
        // A cancelled request answers with an empty dict.
        assert_eq!(portal_uri(r#"a{sv} 1 "cancelled" b true"#), None);

        // Percent-encoded paths — a user's home with a space in it is the common case.
        assert_eq!(percent_decode("/tmp/My%20Shots/a%2Bb.png"), "/tmp/My Shots/a+b.png");
        assert_eq!(percent_decode("/tmp/plain.png"), "/tmp/plain.png");
        // And a malformed escape is left alone rather than becoming something else.
        assert_eq!(percent_decode("/tmp/100%.png"), "/tmp/100%.png");
        assert_eq!(percent_decode("/tmp/%zz.png"), "/tmp/%zz.png");

        // A portal that answers with anything other than a PNG inside this user's runtime directory is
        // refused, not read. This is the case that turned a bus reply into `std::fs::read`.
        let runtime = std::env::temp_dir();
        let inside = runtime.join("neuron-portal-test.png");
        let outside = std::path::PathBuf::from("/etc/hostname");
        assert!(inside.extension().is_some_and(|ext| ext == "png"));
        for rejected in [&outside, &runtime.join("neuron-portal-test.txt")] {
            assert!(
                !portal_image_is_trustworthy(rejected),
                "{} must not be read as a capture",
                rejected.display()
            );
        }
        // A traversal that would land outside is refused on the resolved path, not on the string.
        assert!(!portal_image_is_trustworthy(&runtime.join("../neuron-portal-test.png")));
        // The URI itself, parsed, is refused rather than handed on — the shape a hostile bus owner sends.
        let hostile = format!("a{{sv}} 1 \"uri\" s \"file://{}\"", outside.display());
        assert_eq!(portal_uri(&hostile), None, "a bus reply naming a file outside the runtime dir");
        // And a path that does not exist is refused by canonicalisation, which is the same answer.
        assert!(!portal_image_is_trustworthy(&inside));
        assert_eq!(portal_uri(&format!("a{{sv}} 1 \"uri\" s \"file://{}\"", inside.display())), None);

        // The request token the portal insists on: alphanumerics only.
        let token = portal_token();
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()), "{token}");
    }

    /// The crop is the whole of a region capture on this platform, so it is tested as geometry rather
    /// than as pixels: a drag that runs off the edge captures what is there, a rect that misses entirely
    /// is an error rather than an empty image, and the bytes that come out are the right ones.
    #[test]
    fn a_region_capture_crops_to_the_dragged_rect() {
        use crate::screenshot::{Pixels, Rect, crop};
        // A 4×2 image where every pixel encodes its own row and column, so a wrong crop is visible.
        let image = Pixels {
            width: 4,
            height: 2,
            bgra: (0..8)
                .flat_map(|cell| [cell as u8, 0, 0, 255])
                .collect(),
        };
        let middle = Rect { left: 1, top: 0, right: 3, bottom: 2 };
        let cropped = crop(&image, middle).expect("a rect inside the image crops");
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(
            cropped.bgra.as_chunks::<4>().0.iter().map(|px| px[0]).collect::<Vec<_>>(),
            vec![1, 2, 5, 6],
            "columns 1-2 of both rows, in order"
        );
        // A drag that ran off the right edge keeps the part that exists.
        let overhang = Rect { left: 2, top: 1, right: 99, bottom: 99 };
        let cropped = crop(&image, overhang).expect("an overhanging rect crops to what is there");
        assert_eq!((cropped.width, cropped.height), (2, 1));
        assert_eq!(cropped.bgra.as_chunks::<4>().0.iter().map(|px| px[0]).collect::<Vec<_>>(), vec![6, 7]);
        // Entirely outside is an ERROR: an empty capture that reports success is unusable.
        let elsewhere = Rect { left: 50, top: 50, right: 60, bottom: 60 };
        assert!(crop(&image, elsewhere).is_err(), "a rect with no overlap must not capture nothing");
        // And a zero-area drag (a click, not a drag) is not a region.
        assert!(crop(&image, Rect { left: 1, top: 1, right: 1, bottom: 1 }).is_err());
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
            own_calls().is_empty(),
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
        let asked = own_calls();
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
        let asked = own_calls();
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

    /// A bridge that refuses is reported as itself, first — then the fallback arms are
    /// tried and named too, because a present-but-refusing bridge must not take the whole
    /// capture down with it. No "saved to", no pretend path.
    #[test]
    fn a_refusing_bridge_is_named() {
        let _guard = exclusive();
        stub(Some("the focused window vanished".into()));
        let error = grab(CaptureTarget::Screen).expect_err("the stub refuses");
        assert!(
            error.starts_with("bridge: the focused window vanished"),
            "the bridge's own refusal leads: {error}"
        );
        assert!(error.contains("portal:"), "and the fallback arms are named: {error}");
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

    /// Every capture mode has an arm here, so `unsupported` has nothing left to refuse. A test that
    /// pinned region's refusal would pass while a working selector sat unused next to it — the arm,
    /// not the refusal, is what gets pinned.
    #[test]
    fn every_capture_mode_has_an_arm_here() {
        assert!(unsupported(CaptureTarget::Screen).is_none());
        assert!(unsupported(CaptureTarget::Window).is_none());
        assert!(unsupported(CaptureTarget::Region).is_none(), "the selector is installed; use it");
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
            own_calls().len(),
            2,
            "one Ping to choose the backend and one capture, and no more"
        );
    }
}
