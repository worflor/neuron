// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The Linux clipboard: one provider chain, two consumers.
//!
//! Consumers: plain TEXT (macro `ctx.clipboard`, ghost-paste, `Action::Clipboard` reads) and the
//! full MULTI-FORMAT pocket snapshot/restore. Both go through here, so they share the process-wide
//! clipboard lock with the same discipline the Win32 arm has (`clipboard::clipboard_guard`).
//!
//! Providers, in order:
//! 1. **Wayland `ext`/`wlr`-data-control** (Sway, Hyprland, KDE…) — spoken natively through
//!    `wl-clipboard-rs` (pure-Rust wire client, no system libraries), the only Wayland-native
//!    clipboard channel a windowless process may use. Multiple MIME offers per snapshot, multi-type
//!    restore, no subprocess.
//! 2. **X selections through XWayland / X11 sessions** — `xclip` against the X server's
//!    `CLIPBOARD` selection, which mutter (and every X11 WM) bridges into the Wayland clipboard.
//!    This is the GNOME path: mutter ships no data-control, but its selection bridge is complete
//!    for text and images. Fixed argv only — never a shell string.
//!
//! Both providers can be absent (a bare wlroots box with no XWayland, or a headless daemon host);
//! every read then honestly reports empty/unavailable and every write reports `false`, so the
//! pocket machinery degrades exactly the way a busy Win32 clipboard would.
//!
//! ## Pocket format ids — the Linux mapping
//! Pocket bytes carry Windows `CF_*` ids (13 text, 8 DIB, 15 drop-list) so a pocket stashed on one
//! OS restores on the other. Linux MIME types map onto those where a real equivalent exists, and
//! the Linux-only formats that matter get fixed ids in the `0xC1xx` band (Windows' *registered*
//! range floor) — documented in [`LINUX_MIME_IDS`] — so a `.pocket` file stays readable across
//! versions.

use crate::pocket::{ClipFormat, ClipState, Pocket};

// The pocket's Windows ids, reused verbatim where Linux has a true equivalent.
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

/// Linux MIME types with stable pocket ids, outside the common `CF_*` set. The `0xC1xx` band is
/// deliberately above Windows' registered-format floor; a Windows pocket whose registered id
/// happens to collide is the (documented) one way this mapping can misread foreign data.
const LINUX_MIME_IDS: &[(&str, u32)] = &[
    ("text/html", 0xC100),
    ("text/rtf", 0xC101),
    ("image/png", 0xC102),
];

// Text targets in priority order: the first present wins. UTF8_STRING is what GTK/GNOME offer;
// text/plain;charset=utf-8 and friends are the freedesktop spellings.
const TEXT_TARGETS: &[&str] =
    &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING", "TEXT", "COMPOUND_TEXT"];
const BMP_TARGETS: &[&str] = &["image/bmp", "image/x-bmp", "image/x-ms-bmp"];
const FILE_TARGETS: &[&str] = &["x-special/gnome-copied-files", "text/uri-list"];

// ── provider 1: Wayland data-control ─────────────────────────────────────────────────────────

mod data_control {
    use crate::clipboard_linux::read_bounded;
    use wl_clipboard_rs::copy::{self, MimeSource, MimeType as CopyMime, Options, ServeRequests, Source};
    use wl_clipboard_rs::paste::{get_contents, get_mime_types, ClipboardType, MimeType, Seat};

    /// True when this compositor speaks ext/wlr-data-control at all. An empty clipboard is still
    /// "available" (the protocol answered); only a missing protocol (GNOME) or a seat-less
    /// connection demotes us to the X provider.
    pub fn available() -> bool {
        // Available means THE PROTOCOL ANSWERED. The test used to deny-list two specific errors and treat
        // everything else as yes — so a stale `WAYLAND_DISPLAY`, a missing `XDG_RUNTIME_DIR`, a compositor
        // that died, or a seat that is not there all read as "data-control available": the X11 fallback was
        // never consulted even on a session with a perfectly good XWayland, every read came back empty, every
        // write failed, and `neuron seams` printed the provider as working. The library has several more
        // error variants than the two this named, and each one means the same thing here.
        get_mime_types(ClipboardType::Regular, Seat::Unspecified).is_ok()
    }

    /// The offered MIME type list, or an empty list for an empty clipboard.
    pub fn mime_types() -> Vec<String> {
        get_mime_types(ClipboardType::Regular, Seat::Unspecified).unwrap_or_default().into_iter().collect()
    }

    /// Read one offered MIME type's bytes (None = not offered / no protocol).
    pub fn bytes(mime: &str) -> Option<Vec<u8>> {
        let (mut pipe, _) = get_contents(
            ClipboardType::Regular,
            Seat::Unspecified,
            MimeType::Specific(mime),
        )
        .ok()?;
        // BOUNDED, which is the whole point of reading it this way. `get_contents` returns a pipe the
        // OWNING APPLICATION still has to write to: it answers with data and closes, or it does neither.
        // `read_to_end` waits for the second case forever, and this runs while the process-wide clipboard
        // lock is held, on whatever thread ran the action — so one application that pasted something large
        // and then stopped responding froze every clipboard consumer in neuron, including the binds.
        read_bounded(&mut pipe, PASTE_BUDGET).ok()
    }

    /// How long one clipboard read may wait for the owning application to answer its pipe.
    const PASTE_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);

    /// Offer the whole (mime, bytes) set as one selection; the crate's `copy_multi` serves every
    /// type from one source list, so a pocket restore is a single atomic clipboard swap.
    pub fn serve(types: Vec<(String, Vec<u8>)>) -> bool {
        // A new selection replaces whatever was there — that IS the clear. Background mode lets
        // the crate's helper process hold the selection after we return.
        let mut options = Options::new();
        options.foreground(false).serve_requests(ServeRequests::Unlimited);
        let sources = types
            .into_iter()
            .map(|(mime, bytes)| {
                MimeSource { source: Source::Bytes(bytes.into()), mime_type: CopyMime::Specific(mime) }
            })
            .collect();
        copy::copy_multi(options, sources).is_ok()
    }
}

// ── provider 2: X selections via xclip ───────────────────────────────────────────────────────

mod xsel {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// One xclip query with a hard timeout — an X server hiccup must not hang a macro press.
    fn run(args: &[&str], stdin: Option<&[u8]>, wait: Duration) -> Option<Vec<u8>> {
        use std::sync::atomic::{AtomicI32, Ordering};
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel();
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        let feeder = stdin.map(<[u8]>::to_vec);
        // The child's pid, shared so the TIMEOUT path can kill what the worker is waiting on. Without
        // this, a wedged X server left a live xclip process AND a live worker thread behind on every
        // timed-out call — the same leak `ipc` exists to prevent, reproduced one crate over.
        let pid = std::sync::Arc::new(AtomicI32::new(0));
        let worker_pid = std::sync::Arc::clone(&pid);
        let handle = crate::worker::spawn_detached("neuron-xclip", move || {
            let mut cmd = Command::new("xclip");
            cmd.args(&args);
            if let Some(bytes) = feeder {
                    // Writes: stdin is the payload; stdout must NOT be piped — xclip forks a
                    // child that inherits stdout and holds it open until the selection is
                    // replaced, which would turn our wait into a hang.
                    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
                    let Ok(mut child) = cmd.spawn() else {
                        let _ = tx.send(None);
                        return;
                    };
                    worker_pid.store(child.id() as i32, Ordering::Release);
                    if let Some(pipe) = child.stdin.as_mut() {
                        let _ = pipe.write_all(&bytes);
                    }
                    // Close stdin so xclip sees EOF and takes ownership of the selection;
                    // `take()` alone would keep the pipe handle (and the selection read)
                    // open until after we wait on the process — a deadlock its timeout
                    // would report as "unavailable".
                    drop(child.stdin.take());
                    let status = child.wait().ok();
                    let _ = tx.send(
                        status.filter(std::process::ExitStatus::success).map(|_| Vec::new()),
                    );
                } else {
                    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
                    let Ok(child) = cmd.spawn() else {
                        let _ = tx.send(None);
                        return;
                    };
                    worker_pid.store(child.id() as i32, Ordering::Release);
                    let out = child.wait_with_output().ok();
                    let _ = tx.send(out.filter(|o| o.status.success()).map(|o| o.stdout));
                }
            worker_pid.store(0, Ordering::Release);
        });
        if !handle {
            return None;
        }
        if let Ok(result) = rx.recv_timeout(wait) {
            result
        } else {
            // The deadline fired with no answer: kill the child so the wedged X server costs ONE
            // lost query rather than a leaked process per call. `wait()` in the worker reaps it
            // and the worker exits; pid 0 means it already finished on its own.
            let running = pid.load(Ordering::Acquire);
            if running > 0 {
                // SAFETY: `running` is a pid this process spawned and still owns; SIGKILL is the
                // one signal a wedged xclip cannot handle or ignore.
                unsafe { libc::kill(running, libc::SIGKILL) };
            }
            None
        }
    }

    /// Is an X server reachable at all (X11 session or XWayland under Wayland)?
    /// Is the X11 fallback actually usable?
    ///
    /// The question this is asked is "can this session's clipboard be served over X11", and answering it
    /// from `DISPLAY` alone answers a different one: a stale `DISPLAY` over ssh, a session with XWayland
    /// disabled, or a box without `xclip` installed all have `DISPLAY` set and no working provider — and
    /// `neuron seams` printed `clipboard  x11-selection` as **ok** on every one of them. So the tool has to
    /// be there, not just the display.
    pub fn available() -> bool {
        if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
            return false;
        }
        let Some(xclip) = crate::screenshot::which("xclip") else {
            return false;
        };
        // DISPLAY + a binary on PATH is presence, not reachability: a stale DISPLAY (ssh
        // session, XWayland disabled) passes both and every xclip call then times out.
        // Probe for real, bounded: ask for TARGETS. A completed run (any exit but the
        // display-open failure) means an X server answered; empty selection is an error
        // exit too, and still proves reachability. Cached briefly like the bridge's
        // presence answer, because `provider_name` is asked on hot paths.
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};
        static CACHE: OnceLock<Mutex<Option<(Instant, bool, String)>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(None));
        // The verdict is about THIS display + THIS xclip: a DISPLAY change (ssh in/out,
        // XWayland toggling) must re-probe, not inherit the old answer for its TTL.
        let cache_key = format!(
            "{}|{}",
            std::env::var("DISPLAY").unwrap_or_default(),
            xclip.display()
        );
        if let Ok(guard) = cache.lock() {
            if let Some((when, answer, key)) = &*guard {
                if *key == cache_key && when.elapsed() < Duration::from_secs(5) {
                    return *answer;
                }
            }
        }
        let probe = crate::ipc::run(
            &xclip.display().to_string(),
            &[
                "-selection".to_string(),
                "clipboard".to_string(),
                "-o".to_string(),
                "-t".to_string(),
                "TARGETS".to_string(),
            ],
            Duration::from_millis(800),
        );
        let answer = match &probe {
            Ok(_) => true,
            Err(why) => {
                !(why.contains("Can't open display")
                    || why.contains("cannot open display")
                    || why.contains("Unable to open display")
                    || why.contains("did not answer within")
                    || why.contains("could not run"))
            }
        };
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((Instant::now(), answer, cache_key));
        }
        answer
    }

    /// The offered X targets (`xclip -o -t TARGETS`).
    pub fn targets() -> Vec<String> {
        let Some(out) = run(&["-selection", "clipboard", "-o", "-t", "TARGETS"], None, Duration::from_secs(3)) else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out)
            .lines()
            .filter(|l| !l.is_empty() && *l != "TARGETS")
            .map(str::to_string)
            .collect()
    }

    /// One target's bytes.
    pub fn bytes(target: &str) -> Option<Vec<u8>> {
        run(
            &["-selection", "clipboard", "-o", "-t", target],
            None,
            Duration::from_secs(3),
        )
    }

    /// Offer one target (xclip serves exactly one type per invocation; the daemon it forks
    /// holds the selection until something else claims it).
    pub fn serve(target: &str, bytes: &[u8]) -> bool {
        run(
            &["-selection", "clipboard", "-i", "-t", target],
            Some(bytes),
            Duration::from_secs(3),
        )
        .is_some()
    }
}

// ── the provider facade ──────────────────────────────────────────────────────────────────────

/// Offered "targets" unified across providers (mime types on Wayland, X atoms as strings on X).
fn offered() -> Vec<String> {
    if data_control::available() {
        data_control::mime_types()
    } else if xsel::available() {
        xsel::targets()
    } else {
        Vec::new()
    }
}

fn read_bytes(target: &str) -> Option<Vec<u8>> {
    if data_control::available() {
        data_control::bytes(target)
    } else {
        xsel::bytes(target)
    }
}

fn serve_all(types: Vec<(String, Vec<u8>)>) -> bool {
    if types.is_empty() {
        return false;
    }
    // Collapse duplicate offers (same MIME twice — e.g. two text formats a pocket carried
    // before snapshot dedup existed): they are one offer, not two formats.
    let mut seen = std::collections::HashSet::new();
    let types: Vec<(String, Vec<u8>)> = types
        .into_iter()
        .filter(|(mime, _)| seen.insert(mime.clone()))
        .collect();
    if types.is_empty() {
        return false;
    }
    if data_control::available() {
        data_control::serve(types)
    } else {
        // xclip: one target per daemon; offering the list leaves only the last standing. A
        // multi-format pocket therefore CANNOT land whole here — refuse it (the caller rolls
        // back to the original clipboard) rather than silently keeping one format and
        // reporting the restore complete.
        if types.len() > 1 {
            return false;
        }
        let (mime, bytes) = &types[0];
        xsel::serve(mime, bytes)
    }
}

// ── text reads/writes (ctx.clipboard, ghost-paste, macro_clipboard_get) ──────────────────────

/// Plain-text read: the first text target, decoded as UTF-8 (Wayland) or the X atom's own
/// convention (UTF8_STRING / COMPOUND_TEXT are byte-compatible with UTF-8 for practical content).
/// Which provider this session's clipboard reads and writes through, named for the interface and
/// for a seam report: `data-control` (a compositor speaking ext/wlr-data-control), `x11` (the
/// X11 selection, which any XWayland session has), or `none` (no provider answered). A read-only
/// question — it asks whether the protocol or the tool is reachable, and never touches the
/// clipboard's contents.
#[must_use]
pub fn provider_name() -> &'static str {
    if data_control::available() {
        "data-control"
    } else if xsel::available() {
        "x11"
    } else {
        "none"
    }
}

pub fn read_text() -> Option<String> {
    let _guard = crate::clipboard::clipboard_guard();
    // Fast path: paste UTF8_STRING directly. A successful paste IS the proof the target is
    // offered, so the common case (text on the clipboard — virtually every text owner serves
    // UTF8_STRING) costs ONE subprocess instead of two: the offer enumeration below is itself a
    // full round trip (~4 ms over XWayland), and this runs on the dispatch thread per macro press
    // that needs context (measured 9.2 ms per capture, ~9 ms of it clipboard).
    //
    // Deliberately ONE target, not all six in order: each miss costs a full failed spawn (~4 ms),
    // so trying the list would spend ~24 ms on an image-only or empty clipboard to save 4 ms on a
    // text one. And deliberately stateless (no "last success" cache): the clipboard changes under
    // us, and any cached answer is a staleness class. On a miss the slow path runs exactly as before.
    if let Some(text) = read_bytes("UTF8_STRING").and_then(|bytes| decode_text(&bytes)) {
        return Some(text);
    }
    // Slow path: UTF8_STRING did not paste (empty clipboard, image-only, or an owner serving only
    // exotic targets). Enumerate the offers to distinguish "no text offered" (honest None, no
    // further spawns) from "offered but unreadable", in the full `TEXT_TARGETS` priority order.
    let offered = offered();
    let target = TEXT_TARGETS.iter().find(|t| offered.iter().any(|o| o == *t))?;
    read_bytes(target).and_then(|bytes| decode_text(&bytes))
}

/// The bytes-to-Option<text> tail shared by both read paths: UTF-8 lossy, NUL-trimmed, empty→None.
fn decode_text(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes).trim_end_matches('\0').to_string();
    if text.is_empty() { None } else { Some(text) }
}

// ── pocket snapshot/restore ──────────────────────────────────────────────────────────────────

/// Carry one target into a pocket format. Text is stored as UTF-16LE under `CF_UNICODETEXT` (the
/// shape every other platform's pocket reader expects); BMP files lose their 14-byte file header
/// to become `CF_DIB`; the freedesktop file-list becomes a synthesized `CF_HDROP`.
fn carry(target: &str, bytes: &[u8]) -> Option<ClipFormat> {
    let id = if TEXT_TARGETS.contains(&target) {
        CF_UNICODETEXT
    } else if BMP_TARGETS.contains(&target) {
        CF_DIB
    } else if FILE_TARGETS.contains(&target) {
        CF_HDROP
    } else if let Some((_, id)) = LINUX_MIME_IDS.iter().find(|(m, _)| *m == target) {
        *id
    } else {
        return None; // a format we can't restore byte-identically is not carried
    };
    let bytes = match id {
        CF_UNICODETEXT => utf16le_null(bytes),
        CF_DIB => dib_from_bmp(bytes)?,
        CF_HDROP => hdrop_from_uri_list(bytes, target)?,
        _ => bytes.to_vec(),
    };
    Some(ClipFormat { id, bytes })
}

fn utf16le_null(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut out: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Strip a BMP file's 14-byte header → the DIB bytes `CF_DIB` holds. Validates the "BM" magic so a
/// mislabeled offer is refused rather than carried as garbage.
fn dib_from_bmp(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 15 || &bytes[..2] != b"BM" {
        return None;
    }
    Some(bytes[14..].to_vec())
}

/// Rebuild a BMP file header around DIB bytes so the `image/bmp` offer is a real file.
fn bmp_from_dib(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let size = (14 + dib.len()) as u32;
    let mut out = Vec::with_capacity(14 + dib.len());
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&14u32.to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

/// Parse the freedesktop file lists into a synthesized `CF_HDROP` (double-null-terminated
/// UTF-16 wide list), the pocket's portable file-list form.
fn hdrop_from_uri_list(bytes: &[u8], target: &str) -> Option<Vec<u8>> {
    let body = String::from_utf8_lossy(bytes);
    let uris: Vec<&str> = body
        .lines()
        .skip_while(|l| target == "x-special/gnome-copied-files" && l.trim() == "copy")
        .map(str::trim)
        .filter(|l| l.starts_with("file://"))
        .collect();
    if uris.is_empty() {
        return None;
    }
    let paths: Vec<String> = uris
        .iter()
        .filter_map(|u| percent_decode_path(u.trim_start_matches("file://")))
        .collect();
    if paths.is_empty() {
        return None;
    }
    // CF_HDROP layout: u32 count, u32 total-bytes, wide paths each NUL-terminated, final extra NUL.
    let wide: Vec<Vec<u16>> = paths.iter().map(|p| p.encode_utf16().chain(std::iter::once(0)).collect()).collect();
    let total = 6 + wide.iter().map(|w| w.len() * 2).sum::<usize>() + 2;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    for w in &wide {
        for u in w {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Some(out)
}

/// Rebuild the freedesktop `x-special/gnome-copied-files` body ("copy\n" + file URIs) from a
/// synthesized `CF_HDROP`.
fn uri_list_from_hdrop(bytes: &[u8]) -> Option<Vec<u8>> {
    // CF_HDROP header is 8 bytes: [count u32][total u32], then UTF-16 strings
    if bytes.len() < 8 {
        return None;
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    // total_size = u32::from_le_bytes(bytes[4..8].try_into().ok()?); // reserved for validation
    let mut wide = Vec::new();
    for unit in bytes[8..].as_chunks::<2>().0 {
        wide.push(u16::from_le_bytes([unit[0], unit[1]]));
        if wide.last() == Some(&0) && wide.len() > 1 && wide[wide.len() - 2] == 0 {
            break; // the double terminator
        }
    }
    let mut text = String::from("copy\n");
    let mut units: Vec<u16> = Vec::new();
    let mut written = 0;
    for &u in &wide {
        if u == 0 {
            if !units.is_empty() {
                // Whole-string decode: per-unit `char::from_u32` turns surrogate pairs
                // (non-BMP filename characters) into replacement chars and corrupts the path.
                let current = String::from_utf16_lossy(&units);
                text.push_str(&percent_encode_path(&current));
                text.push('\n');
                written += 1;
            }
            units.clear();
        } else {
            units.push(u);
        }
    }
    (written == count && count > 0).then(|| text.into_bytes())
}

/// Percent-decode a `file://` path body (the freedesktop form may percent-escape UTF-8 bytes).
fn percent_decode_path(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            let hi = hex.first().and_then(|c| (*c as char).to_digit(16));
            let lo = hex.get(1).and_then(|c| (*c as char).to_digit(16));
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn percent_encode_path(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("file://");
    for byte in s.as_bytes() {
        match byte {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'/' | b'.' | b'_' | b'-' | b'~' | b'!' |
            b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'@' => {
                out.push(*byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            },
        }
    }
    out
}

/// Read a pipe to EOF within `budget`, without blocking forever.
///
/// Non-blocking, polled, and deadline-driven: a pipe whose other end is held open by an application that
/// has stopped answering yields a `TimedOut` error instead of parking the caller — never the partial
/// prefix as if it were whole. Truncated bytes read back as a complete format would pocket half an
/// image under a success verdict, so incompleteness is an error, not a short `Ok`.
fn read_bounded(pipe: &mut (impl std::io::Read + std::os::fd::AsRawFd), budget: std::time::Duration) -> std::io::Result<Vec<u8>> {
    let fd = pipe.as_raw_fd();
    // SAFETY: `fd` is the pipe's own read end, live for this call, and O_NONBLOCK is a per-descriptor flag
    // on an fd we own. Restored before returning so the caller's pipe is as it was found.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let restore = || {
        // SAFETY: as above — the same live descriptor.
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
    };

    let deadline = std::time::Instant::now() + budget;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => out.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    restore();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "clipboard owner did not finish answering within the read budget",
                    ));
                }
                // Wait for the owner to write or close, bounded by what is left of the budget.
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let mut wait = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: one pollfd, borrowed for the call.
                let ready = unsafe {
                    libc::poll(&raw mut wait, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32)
                };
                if ready > 0 && wait.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                    restore();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "clipboard pipe failed mid-read",
                    ));
                }
                if ready <= 0 {
                    // Poll ran out the budget (or was interrupted past it): the owner never
                    // finished answering, which is the TimedOut case above, not a short Ok.
                    if std::time::Instant::now() >= deadline {
                        restore();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "clipboard owner did not finish answering within the read budget",
                        ));
                    }
                    continue;
                }
            }
            // A broken pipe means the owner closed without finishing, which is EOF as far as we are concerned.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(error) => {
                restore();
                return Err(error);
            }
        }
    }
    restore();
    Ok(out)
}

/// The full multi-format snapshot for pockets. Carries the formats it can restore byte-identically
/// (text, BMP-as-DIB, file lists, plus the documented Linux MIME band); anything else reads as
/// `Uncarryable` when it was the only thing there — the same refusal the Win32 arm gives a
/// handle-only clipboard, never a silent drop.
pub fn read_clip_state() -> ClipState {
    // The clipboard lock is deliberately NOT taken here. This function does nothing but READ, and each read
    // waits on another application to answer a pipe — so holding a process-wide lock across it meant one
    // unresponsive clipboard owner froze every other clipboard consumer in neuron, not just this call. The
    // lock exists to serialise clipboard MUTATIONS (a restore's offer-then-commit, a carry-then-clear);
    // taking it for a snapshot bought nothing, because the snapshot mutates nothing.
    let offered = offered();
    if offered.is_empty() {
        return ClipState::Empty;
    }
    // Text targets in TEXT_TARGETS priority order FIRST (UTF8_STRING before STRING/
    // COMPOUND_TEXT): the dedup below keeps the first format per pocket id, so the
    // owner's listing order must not lock in a lossy Latin-1 decode when UTF-8 was offered.
    let mut ordered: Vec<&String> = TEXT_TARGETS
        .iter()
        .filter_map(|want| offered.iter().find(|have| have.as_str() == *want))
        .collect();
    ordered.extend(offered.iter().filter(|have| !TEXT_TARGETS.contains(&have.as_str())));
    let mut formats = Vec::new();
    for target in &ordered {
        if let Some(bytes) = read_bytes(target) {
            if let Some(carried) = carry(target, &bytes) {
                // Several offered targets carry the SAME pocket format (every text target
                // maps to CF_UNICODETEXT): keep the first only. Duplicates would make the
                // pocket multi-format on paper — and un-restorable on the single-target
                // X11 provider below, refusing even ordinary text copies.
                if !carried.bytes.is_empty() && !formats.iter().any(|f: &ClipFormat| f.id == carried.id) {
                    formats.push(carried);
                }
            }
        }
    }
    if formats.is_empty() {
        ClipState::Uncarryable
    } else {
        ClipState::Carryable(Pocket { formats })
    }
}

/// Restore a pocket: rebuild each carried format into its Linux offer, in one selection on
/// Wayland (multi-MIME) or the best single type on X. An EMPTY pocket clears the clipboard —
/// the exchange semantics (live content moves into the slot, the slot's emptiness moves out)
/// need the write to succeed even when "what moves out" is nothing.
pub fn set_clipboard(pocket: &Pocket) -> bool {
    // (duplicate offers are collapsed in `serve_all` below)
    let _guard = crate::clipboard::clipboard_guard();
    let mut types = Vec::new();
    for format in &pocket.formats {
        let (mime, bytes) = match format.id {
            CF_UNICODETEXT => {
                // Pockets carry UTF-16; Linux offers are UTF-8.
                let units: Vec<u16> = format
                    .bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let text: String = String::from_utf16_lossy(&units);
                ("text/plain;charset=utf-8".to_string(), text.into_bytes())
            }
            // A format that cannot be rebuilt byte-identically is DROPPED, not served as-is. The fallback
            // this replaces was the asymmetry that cost the user their clipboard on the next paste: a DIB
            // that does not decode was offered as `image/bmp` (a headerless blob), an HDROP that does not
            // decode was offered as `x-special/gnome-copied-files` (a raw count-and-offsets blob), and
            // `serve_all` reported success. `carry` already refuses to take such a format in the other
            // direction; this is the same rule applied here.
            CF_DIB => match bmp_from_dib(&format.bytes) {
                Some(bmp) => ("image/bmp".to_string(), bmp),
                None => continue,
            },
            CF_HDROP => match uri_list_from_hdrop(&format.bytes) {
                Some(uris) => ("x-special/gnome-copied-files".to_string(), uris),
                None => continue,
            },
            id => {
                let Some((mime, _)) = LINUX_MIME_IDS.iter().find(|(_, i)| *i == id) else {
                    continue;
                };
                (mime.to_string(), format.bytes.clone())
            }
        };
        types.push((mime, bytes));
    }
    if types.is_empty() {
        // A CLEAR is only a clear when the pocket is genuinely empty. The two cases used to be the same
        // branch, so a pocket holding only formats this platform cannot represent — a Windows CF_BITMAP, a
        // CF_LOCALE, any registered id above 0xC200 — wiped the user's live clipboard and reported success,
        // on the one path whose contract is "never destroy what you did not ask to destroy".
        if !clear_is_honest(pocket) {
            return false;
        }
        // Clear: an empty offer list is the "the pocket holds nothing" restore. On data-control
        // a real clear exists; on X an offered empty text reads as an empty clipboard.
        if data_control::available() {
            use wl_clipboard_rs::copy::{clear, ClipboardType, Seat};
            return clear(ClipboardType::Regular, Seat::All).is_ok();
        }
        return xsel::available() && xsel::serve("UTF8_STRING", b"");
    }
    serve_all(types)
}

/// Is clearing the clipboard the honest response to this pocket?
///
/// Pure, and the whole of the decision the restore path makes. `pocket.formats.is_empty()` is a pocket that
/// holds nothing; a pocket that holds only formats this platform cannot represent is a pocket we cannot
/// restore, and answering "clear" to it destroys what the user actually had — the one thing this path must
/// never do. Refusing instead lets the caller's rollback put the real clipboard back.
#[must_use]
fn clear_is_honest(pocket: &Pocket) -> bool {
    pocket.formats.is_empty()
}

#[cfg(test)]
mod tests {
    /// A clipboard read must not be able to park its caller forever. The reader is exercised against a
    /// real pipe — one that is closed (EOF at once) and one held open by a writer that never writes — which
    /// is the case that froze every clipboard consumer in neuron while it held the process-wide lock.
    #[test]
    fn a_clipboard_read_ends_at_its_deadline() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::time::Duration;

        // A pipe whose write end this process still holds, and writes nothing: the owner that stopped
        // answering.
        let (mut reader, _writer) = std::io::pipe().expect("a pipe");
        let started = std::time::Instant::now();
        let got = read_bounded(&mut reader, Duration::from_millis(120));
        // A never-answering owner is an ERROR, not an empty read: partial bytes must never
        // pass as a complete format (see read_bounded's contract).
        assert_eq!(got.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the read must end at its deadline, not at the writer's convenience ({:?})",
            started.elapsed()
        );

        // And the ordinary case still works: data arrives and the pipe closes.
        let (mut reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(b"clipboard").expect("write");
        drop(writer);
        assert_eq!(
            read_bounded(&mut reader, Duration::from_millis(500)).expect("eof"),
            b"clipboard".to_vec(),
            "a normal paste is unaffected by the bound"
        );
        // The descriptor is handed back as it was found — a non-blocking pipe would break a later blocking
        // read by anything that shares it.
        let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_NONBLOCK, 0, "the non-blocking flag is restored");
    }


    /// A restore must never destroy what it could not reproduce. This is the one rule the pocket write path
    /// exists to keep, and it was decided by "did I end up with anything to offer" — so a pocket holding
    /// only formats Linux cannot represent (a Windows CF_BITMAP, a CF_LOCALE, any id above 0xC200) cleared
    /// the user's live clipboard and returned true.
    #[test]
    fn only_a_genuinely_empty_pocket_may_clear_the_clipboard() {
        use crate::pocket::{ClipFormat, Pocket};
        let empty = Pocket::default();
        assert!(clear_is_honest(&empty), "a pocket that holds nothing restores as a clear");

        for &unmappable in &[0x0002u32, 0x0001, 0x0400, 0xC201] {
            let pocket = Pocket {
                formats: vec![ClipFormat { id: unmappable, bytes: vec![0, 1, 2, 3] }],
            };
            assert!(
                !clear_is_honest(&pocket),
                "a pocket holding only format {unmappable:#06x} cannot be restored here, so clearing would \
                 destroy the clipboard instead"
            );
        }
    }

    use super::*;

    #[test]
    fn bmp_round_trips_through_dib() {
        // 14-byte BMP file header + a minimal 40-byte DIB header + payload
        let mut bmp = vec![b'B', b'M', 0, 0, 0, 0, 0, 0, 0, 0, 14, 0, 0, 0];
        bmp.extend_from_slice(&[40u8; 40]);
        bmp.extend_from_slice(&[1, 2, 3]);
        let dib = dib_from_bmp(&bmp).expect("BM magic strips to DIB");
        assert_eq!(dib, &bmp[14..]);
        let mut expected = bmp.clone();
        expected[2..6].copy_from_slice(&(bmp.len() as u32).to_le_bytes());
        let rebuilt = bmp_from_dib(&dib).expect("header rebuilds");
        assert_eq!(rebuilt, expected);
        // Not a BMP: refused, never carried as garbage.
        assert!(dib_from_bmp(b"PNG data").is_none());
        assert!(dib_from_bmp(b"BM").is_none());
    }

    #[test]
    fn uri_lists_round_trip_into_hdrop() {
        let body = b"copy\nfile:///home/a%20b/one.txt\nfile:///tmp/two.png\n";
        let hdrop = hdrop_from_uri_list(body, "x-special/gnome-copied-files").expect("parse");
        let back = uri_list_from_hdrop(&hdrop).expect("rebuild");
        assert_eq!(
            String::from_utf8_lossy(&back),
            "copy\nfile:///home/a%20b/one.txt\nfile:///tmp/two.png\n"
        );
        // nothing file-shaped: refused
        assert!(hdrop_from_uri_list(b"hello", "x-special/gnome-copied-files").is_none());
    }

    #[test]
    fn text_carries_as_utf16_with_nul() {
        let carried = carry("UTF8_STRING", b"hi").expect("text target carried");
        assert_eq!(carried.id, CF_UNICODETEXT);
        assert_eq!(carried.bytes, [104, 0, 105, 0, 0, 0]);
    }

    #[test]
    fn pocket_ids_are_stable_and_documented() {
        // The band must stay above Windows' registered floor and never collide the CF_* set.
        for &(_, id) in LINUX_MIME_IDS {
            assert!(id >= 0xC000, "linux mime ids stay in the registered band");
            assert!(!matches!(id, 1 | 8 | 13 | 15 | 17));
        }
    }

    /// MANUAL live probe — needs a desktop session with a clipboard (any Wayland compositor with
    /// data-control, or an X11/XWayland reachable with xclip installed). Set text on the
    /// clipboard first (e.g. `echo hello | xclip -selection clipboard -i`), then run:
    /// `cargo test -p neuron --lib linux_live_clipboard -- --ignored --nocapture`
    #[test]
    #[ignore = "live clipboard probe — run manually with text on the clipboard"]
    fn linux_live_clipboard_probe() {
        let text = read_text().expect("text placed on the clipboard before the run should read back");
        println!("read from the live clipboard: {text:?}");
        let state = read_clip_state();
        let carried = match state {
            ClipState::Carryable(p) => p,
            ClipState::Empty => panic!("clipboard holds text yet read as empty"),
            // This provider never reports contention (a selection has no "busy" state), so a Busy
            // here would mean the read path changed under the probe — worth failing loudly.
            ClipState::Busy => panic!("clipboard reads as busy on this provider"),
            ClipState::Uncarryable => panic!("clipboard holds text yet read as uncarryable"),
        };
        println!("carried {} format(s)", carried.formats.len());
        assert!(carried.formats.iter().any(|f| f.id == CF_UNICODETEXT), "text carried as CF_UNICODETEXT");
        // The write half is the pocket restore below — the same provider write path the product
        // uses, rather than a helper nothing calls.
        let restored = set_clipboard(&carried);
        println!("pocket restore: {restored}");
        assert!(restored, "the multi-format restore should land");
        let back = read_text().expect("restore round-trips text");
        assert_eq!(back.trim_end_matches('\0'), text.trim_end_matches('\0'));
    }
}
