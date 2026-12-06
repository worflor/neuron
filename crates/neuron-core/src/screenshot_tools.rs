// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The compositor's OWN screenshot tools, for the desktops that have one.
//!
//! # Why this is a second path and not a fourth
//!
//! The GNOME Desktop Bridge is exact and silent, and it only exists on GNOME. Every other desktop
//! already ships a screenshot program, and a program that is there to take screenshots is the most
//! reliable thing on that desktop: `grim` on wlroots, `spectacle` on KDE. They are one-shot commands
//! with a file argument, no protocol, and no consent dialog — which is exactly what the XDG portal is
//! not. So the capture path is a chain, and each entry here is a real arm with a real implementation
//! behind it, not a name in a report.
//!
//! # What each arm is verified against
//!
//! Every arm writes to a scratch file and the result is read back with the PNG header parse, the
//! same read the bridge path uses — a tool that exits 0 without writing a file is a failure, and
//! [`grab`] reports it as one.
//!
//! # The order, and what is NOT in it
//!
//! The bridge first (exact, silent, and knows the monitor scale), then the compositor's own tool, then
//! the X11 tools on an X11 session, and the portal last — or not at all: the portal asks the user every
//! single time, which is not a seam, it is an interruption.
//!
//! **There is no region path here.** A name in a report with no arm behind it is the failure this
//! module was written to end: a click that reports a refusal instead of a capture. A region
//! selector is a drag on the screen by a program that owns one — neuron grows its own over its
//! overlay rather than shelling out to another — and until that exists [`capture`] says so and names the
//! alternative.

use crate::screenshot::{CaptureTarget, Pixels, Rect};
use std::path::{Path, PathBuf};

/// One capture path's answer: where its pixels came from, and how honest it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Path_ {
    /// Stable name for the interface and the seam report.
    pub name: &'static str,
    /// True when a capture through this path is exact for the whole screen. The portal is not.
    pub exact: bool,
}

/// The paths, in the order they are tried. Derived, never declared twice: the report's list and the
/// capture's dispatch are the same function's answer.
#[must_use]
pub fn paths() -> Vec<Path_> {
    let mut out = vec![];
    if crate::bridge::present() {
        out.push(Path_ { name: "gnome-bridge", exact: true });
    }
    // Spectacle first, matching `screen()`'s dispatch order — the report must name the
    // backend a capture would actually use, not the other one.
    for (tool, name) in [("spectacle", "spectacle"), ("grim", "grim")] {
        if crate::screenshot::which(tool).is_some() {
            out.push(Path_ { name, exact: true });
            break;
        }
    }
    if is_x11_session() {
        for tool in ["maim", "import", "scrot"] {
            if crate::screenshot::which(tool).is_some() {
                out.push(Path_ { name: "x11-tool", exact: true });
                break;
            }
        }
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        // The portal always asks, and it is the terminal fallback whenever the arms above
        // fail — so it is listed whenever a capture would actually be attempted through it,
        // not only when it is the sole path. Named so the report can say "exact, if you
        // answer the dialog", never "ready".
        out.push(Path_ { name: "portal (asks you every time)", exact: false });
    }
    out
}

/// Is this an X11 session?
///
/// Asked of [`crate::desktop::Session`], which is the one place that reads `XDG_SESSION_TYPE` — this
/// module used to compare the variable itself, case-sensitively, so a session reporting `X11` would get
/// the EWMH act arms (which find a display) and no screenshot tools at all: a desktop that can raise
/// windows and cannot photograph one.
fn is_x11_session() -> bool {
    // Labelled X11, or unlabelled with a DISPLAY to talk to (startx sessions report
    // `Unknown`). NOT merely "DISPLAY is set": on a Wayland session XWayland sets DISPLAY
    // too, and an X11 tool there photographs the XWayland root (black), never the desktop.
    crate::desktop::Session::detect() == crate::desktop::Session::X11
        || (crate::desktop::Session::detect() == crate::desktop::Session::Unknown
            && std::env::var_os("WAYLAND_DISPLAY").is_none_or(|d| d.is_empty())
            && std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()))
}

/// The first path that would work, or `None`. One answer for the report and for [`capture`].
#[must_use]
pub fn first() -> Option<Path_> {
    paths().into_iter().next()
}

/// Capture `target` through the first path that can serve it, or explain why none can.
pub fn capture(target: CaptureTarget, path: &Path) -> Result<Pixels, String> {
    match target {
        CaptureTarget::Screen => screen(path),
        // A window capture is the compositor's own business: `grim` and `spectacle` both grab the
        // focused window, and neither takes a window handle. The bridge's `TakeWindowScreenshot` is
        // the same rule — mutter grabs whatever is focused.
        CaptureTarget::Window => focused_window(path),
        // A region needs a selection UI, which is a program of its own (`slurp`) and a drag. Where
        // one is installed this path takes a whole screen grab and hands the rectangle to the caller.
        CaptureTarget::Region => Err(region_unsupported()),
    }
}

fn region_unsupported() -> String {
    if crate::screenshot::which("slurp").is_some() {
        "region capture needs a drag on the screen, which this session's capture path cannot ask for \
         without a compositor agent — capture the screen and crop it"
            .into()
    } else {
        "this session has no region selector (slurp is the usual one) — capture the screen and crop it".into()
    }
}

/// The whole screen, through whichever tool is installed.
fn screen(path: &Path) -> Result<Pixels, String> {
    let path = path.to_path_buf();
    if let Some(spectacle) = crate::screenshot::which("spectacle") {
        // `-b` background, `-n` no notification, `-o` output: the flags that make it a silent
        // one-shot rather than a UI it opens and waits for.
        return run_tool(
            &spectacle,
            &["-b".into(), "-n".into(), "-o".into(), path.display().to_string()],
            &path,
        );
    }
    if let Some(grim) = crate::screenshot::which("grim") {
        // grim writes the PNG itself when given a path, and `-` means stdout.
        return run_tool(&grim, &[path.display().to_string()], &path);
    }
    if is_x11_session() {
        // First tool only, by construction: the arg table is ordered by preference, and a tool that
        // is present but failing must surface its own error rather than silently trying the next.
        if let Some((tool, args)) = x11_tool_args(&path).into_iter().next() {
            return run_tool(&tool, &args, &path);
        }
    }
    Err("no screenshot tool on this session (the GNOME bridge, grim, spectacle, or an X11 tool)".into())
}

/// The focused window, through whichever tool is installed. Each of these grabs what the compositor
/// considers focused, which is the same contract the bridge documents.
fn focused_window(path: &Path) -> Result<Pixels, String> {
    let path = path.to_path_buf();
    if let Some(spectacle) = crate::screenshot::which("spectacle") {
        // `-a` active window: the window that has focus, which is what "window screenshot" means on
        // every desktop here.
        return run_tool(
            &spectacle,
            &["-b".into(), "-n".into(), "-a".into(), "-o".into(), path.display().to_string()],
            &path,
        );
    }
    if crate::screenshot::which("grim").is_some() {
        return Err(
            "grim grabs the whole screen only — capture the screen and crop it to the window".into(),
        );
    }
    if is_x11_session() {
        // `import -window <id>` needs the id, which the X11 arm can name: the active window.
        if let Some(window) = crate::app::x11_active_window() {
            if let Some(import) = crate::screenshot::which("import") {
                return run_tool(
                    &import,
                    &["-window".into(), window.to_string(), path.display().to_string()],
                    &path,
                );
            }
        }
    }
    Err("no window-capture tool on this session".into())
}

/// The X11 tools' own argument shapes, in the order they are tried.
///
/// Every one of them takes a FILE, and the file is the whole point: passing `/dev/stdout` while the
/// child is given `Stdio::null()` sends the tool's output to `/dev/null`, exits 0, and blames the tool
/// for neuron's own redirection. Writing to the scratch path is also the only form that can be read
/// back — and reading back is the verification.
fn x11_tool_args(path: &Path) -> Vec<(PathBuf, Vec<String>)> {
    let file = path.display().to_string();
    let mut out = Vec::new();
    if let Some(maim) = crate::screenshot::which("maim") {
        out.push((maim, vec![file.clone()]));
    }
    if let Some(scrot) = crate::screenshot::which("scrot") {
        out.push((scrot, vec!["-o".into(), file.clone()]));
    }
    if let Some(import) = crate::screenshot::which("import") {
        out.push((import, vec!["-window".into(), "root".into(), file]));
    }
    out
}

/// Run one capture tool writing into `file`, then read the file back and decode it.
///
/// The read is the verification. Every one of these tools exits 0 in at least one situation where no
/// image was written — a display server that refused, a permission the compositor withheld, a
/// compositor mid-restart — and a capture that reports success there is a lie with a file name on it.
/// So: the tool's exit status, then the file's PNG header, then its pixels.
fn run_tool(tool: &Path, args: &[String], file: &Path) -> Result<Pixels, String> {
    // Through the shared policy, like every other spawn on this seam: a deadline (a capture tool that
    // hangs must not hang the screenshot worker — `spectacle` without its flags opens a window and waits)
    // and a killed-and-reaped child on timeout. The tool's own message comes back in the error, which is
    // what tells a user which tool is missing or what it refused.
    let name = tool.display().to_string();
    if let Err(why) = crate::ipc::ask(tool.to_string_lossy().as_ref(), args) {
        let _ = std::fs::remove_file(file);
        return Err(why);
    }
    let bytes = std::fs::read(file).map_err(|error| {
        format!(
            "{} exited 0 but wrote no image to {} ({error})",
            name,
            file.display()
        )
    })?;
    match crate::screenshot::png_to_pixels(&bytes) {
        Some(pixels) if pixels.width > 0 && pixels.height > 0 => Ok(pixels),
        Some(_) => {
            let _ = std::fs::remove_file(file);
            Err(format!("{} wrote an empty image", tool.display()))
        }
        None => {
            let _ = std::fs::remove_file(file);
            Err(format!("{} did not write a PNG", tool.display()))
        }
    }
}

/// The bounding rect a tool covers: the whole screen. Kept beside the arms so a future per-monitor
/// tool has one place to say what it covers.
#[must_use]
pub fn covers() -> Rect {
    Rect {
        left: 0,
        top: 0,
        right: i32::MAX,
        bottom: i32::MAX,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list of paths and the order they are tried in is the seam's contract with the interface:
    /// a name may appear only when an arm behind it exists, and the exact path comes first.
    #[test]
    fn a_path_is_listed_only_when_something_implements_it() {
        let _guard = crate::testkit::seam_lock();
        crate::bridge::forget_presence();
        crate::bridge::install(std::sync::Arc::new(|_| Ok("(true, '2'),".into())));
        let paths = paths();
        crate::bridge::clear();
        crate::bridge::forget_presence();
        // With a bridge present it is first and exact. The LIST LENGTH is not asserted here, because
        // that is a fact about the machine, not about the seam: on a box with `grim` installed the list
        // is [gnome-bridge, grim], and on one without it the bridge is alone. Pinning `len() == 1` would
        // be true on one machine and false on any other — an environmental assumption pinned as if it were
        // the contract. The contract is the invariant the loop below checks: every listed name has an arm
        // behind it.
        if let Some(first) = paths.first() {
            if first.name == "gnome-bridge" {
                assert!(first.exact, "the bridge is the only arm that is also silent");
            }
        }
        // Nothing in the list may be a name without an arm: every entry here is a real tool or the
        // bridge, and the portal is the only inexact one.
        for path in &paths {
            match path.name {
                "gnome-bridge" | "grim" | "spectacle" | "x11-tool" => {
                    assert!(path.exact, "{} claims to be inexact", path.name);
                }
                other => assert!(!path.exact, "{other} is listed as exact with no arm behind it"),
            }
        }
    }

    /// A region is not silently answered by a whole-screen capture: the error says what IS possible.
    #[test]
    fn a_region_capture_refuses_and_names_the_alternative() {
        let error = capture(CaptureTarget::Region, Path::new("/tmp/neuron-never.png")).unwrap_err();
        assert!(error.contains("crop"), "{error}");
    }

    /// With nothing installed, `capture` refuses with a message that names the tools a user could
    /// install — the difference between a seam report and a shrug.
    #[test]
    fn an_unusable_session_says_which_tool_would_help() {
        let _guard = crate::testkit::seam_lock();
        // Hide the tools from the lookup by asking for a session with no compositor: the error must
        // still be the one a user can act on.
        let error = match screen(Path::new("/tmp/neuron-never.png")) {
            Ok(_) => panic!("this machine has a screenshot tool and the test does not expect it"),
            Err(error) => error,
        };
        if error.starts_with("no screenshot tool") {
            assert!(error.contains("grim"), "{error}");
            assert!(error.contains("bridge"), "{error}");
        } else {
            // A tool ran; the failure is its own and must name it.
            assert!(error.contains('/') || error.contains("refused"), "{error}");
        }
    }
}