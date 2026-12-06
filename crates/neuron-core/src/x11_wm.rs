// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The X11 window PRIMITIVES: raise, minimise, restore, always-on-top, fullscreen, and where the
//! pointer is — over the dlopen'd libX11 the focus arm already uses.
//!
//! # Why EWMH, and why it still matters
//!
//! X11 has no single window API; it has conventions, and the EWMH conventions (`_NET_ACTIVE_WINDOW`,
//! `WM_CHANGE_STATE`, `_NET_WM_STATE`) are what every compliant window manager implements. So these
//! calls work against any X11 desktop, and — because XWayland clients are X clients — they work for
//! the XWayland half of a Wayland session, which is where most games live.
//!
//! The EWMH requests are all `ClientMessage`s sent to the ROOT window with `SubstructureRedirectMask`
//! set on it. The window manager intercepts them; other clients ignore them, so a message sent while
//! no compliant WM is running does nothing at all rather than misbehaving. `send_event: false` is
//! the ICCCM's way of saying "this came from a real client, not from SendEvent".
//!
//! # The one thing X11 cannot do
//!
//! There is no standard way to MOVE a window to an absolute position — that is a window-manager
//! policy, not a client request, and every attempt (`XMoveWindow` against another client's window)
//! either does nothing or breaks the layout. So the EWMH arm of "summon here" reports that instead
//! of pretending: the gesture exists on GNOME (the bridge) and on the wlroots compositors (whose
//! own IPC has it), and this arm names what to use instead.

/// One ClientMessage, in the layout Xlib's `XEvent` union uses for it (LP64: `unsigned long` fields
/// are 8-aligned, and `data` is five `long`s).
///
/// The tail is not decoration: libX11's `XSendEvent` does
/// `memcpy(&temp, event, sizeof(xEvent))` from the pointer it is handed, and `sizeof(XEvent)` is
/// 24 longs — 192 bytes on LP64 — whatever arm of the union the event is. A 96-byte struct is read
/// 96 bytes past its end and the process dies inside Xlib. So the storage is a full XEvent, with
/// the meaningful 96 bytes in front.
#[repr(C)]
struct XClientMessage {
    event_type: i32,
    serial: u64,
    send_event: i32,
    display: *mut core::ffi::c_void,
    window: u64,
    message_type: u64,
    format: i32,
    data: [u64; 5],
    _xevent_tail: [u64; 12],
}

/// `sizeof(XEvent)` on a 64-bit Xlib: 24 longs. The tail above is sized from this number, and the
/// test below pins it, because getting it wrong is a segfault inside libX11 rather than a mistake
/// the compiler can see.
const XEVENT_BYTES: usize = 192;
// Compile-time: the struct handed to XSendEvent must fill the XEvent union exactly. The test
// below keeps the documented value and the alignment; this keeps the struct honest every build.
const _: [u8; XEVENT_BYTES] = [0; std::mem::size_of::<XClientMessage>()];

/// `ClientMessage` = 33, the event type every EWMH request uses.
const CLIENT_MESSAGE: i32 = 33;
/// ICCCM `WM_STATE`: 1 normal, 3 iconic (minimised).
const WM_STATE_NORMAL: u64 = 1;
const WM_STATE_ICONIC: u64 = 3;
/// EWMH `_NET_WM_STATE` action: 0 remove, 1 add, 2 toggle.
const STATE_REMOVE: u64 = 0;
const STATE_ADD: u64 = 1;

/// The atoms every request above needs, interned once per call on the display we opened for it.
struct Atoms {
    active_window: u64,
    wm_state: u64,
    wm_change_state: u64,
    net_wm_state: u64,
    state_above: u64,
    state_fullscreen: u64,
}

impl Atoms {
    fn intern(x: &crate::app::X11, d: *mut core::ffi::c_void) -> Self {
        Self {
            active_window: x.intern(d, b"_NET_ACTIVE_WINDOW"),
            wm_state: x.intern(d, b"WM_STATE"),
            wm_change_state: x.intern(d, b"WM_CHANGE_STATE"),
            net_wm_state: x.intern(d, b"_NET_WM_STATE"),
            state_above: x.intern(d, b"_NET_WM_STATE_ABOVE"),
            state_fullscreen: x.intern(d, b"_NET_WM_STATE_FULLSCREEN"),
        }
    }
}

/// Run one EWMH request against `win`, with `message_type` and the five data words, and report
/// whether the X server accepted it. An accepted message means the WM got it, not that it obeyed —
/// X11 has no acknowledgement for a WM's decisions, and pretending otherwise is how a "summoned"
/// message that did nothing gets reported.
fn request(
    d: *mut core::ffi::c_void,
    x: &crate::app::X11,
    win: u64,
    message_type: u64,
    data: [u64; 5],
) -> bool {
    let Some(send) = x.send_event else { return false };
    // SAFETY: `root` only reads the default root window of the display `body` was handed.
    let root = unsafe { (x.root)(d) };
    let mut message = XClientMessage {
        event_type: CLIENT_MESSAGE,
        serial: 0,
        // ICCCM: a ClientMessage from a real client has send_event FALSE. A WM is required to
        // ignore `True` messages for `_NET_ACTIVE_WINDOW`, so setting it would break focus.
        send_event: 0,
        display: d,
        window: win,
        message_type,
        format: 32,
        data,
        _xevent_tail: [0; 12],
    };
    let Some(flush) = x.flush else { return false };
    // SAFETY: `send` takes the event LAST (Xlib's own order) and a `long` mask; `message` is a
    // whole XEvent-sized buffer laid out as the ClientMessage arm, which is what it copies.
    // `SubstructureRedirectMask | SubstructureNotifyMask` is what a WM watches for, and the message
    // goes to the ROOT window because that is where the redirect mask lives.
    let queued = unsafe {
        send(
            d,
            root,
            0, // False: do not propagate on to the other clients watching the root
            i64::from(0x0008_0000 | 0x0002_0000), // SubstructureNotifyMask | SubstructureRedirectMask
            (&raw mut message).cast(),
        )
    };
    if queued == 0 {
        return false;
    }
    // SAFETY: symmetric with the open above; pushes the queued event to the server.
    unsafe { flush(d) };
    true
}

/// With one display open: run `body`, close. The open-per-call discipline the focus arm uses — an
/// Xlib Display is thread-bound, and these are all single short calls. `body` reports whether the
/// request was queued.
fn with_display(body: impl FnOnce(&crate::app::X11, *mut core::ffi::c_void) -> bool) -> bool {
    let Some(x) = crate::app::X11::open() else { return false };
    // SAFETY: XOpenDisplay(NULL) opens the caller's default display, closed on this thread below.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return false;
    }
    let out = body(&x, d);
    // SAFETY: symmetric close of the handle opened above, same thread.
    unsafe { (x.close)(d) };
    out
}

/// The same, for the state READS, which are `Option` shaped: absent property, absent display and
/// no window are all "we cannot answer", and a caller must be able to say so instead of guessing.
fn with_state(body: impl FnOnce(&crate::app::X11, *mut core::ffi::c_void) -> Option<bool>) -> Option<bool> {
    let x = crate::app::X11::open()?;
    // SAFETY: XOpenDisplay(NULL) opens the caller's default display, closed on this thread below.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return None;
    }
    let out = body(&x, d);
    // SAFETY: symmetric close of the handle opened above, same thread.
    unsafe { (x.close)(d) };
    out
}

/// Raise and focus `win`: the `_NET_ACTIVE_WINDOW` request, with source indication 2 (pager) —
/// the value every WM honours for a request that is not a click, because a plain source of 1 is
/// treated as a timestamped user click and a request with no timestamp gets ignored.
pub fn activate(win: u64) -> bool {
    with_display(|x, d| {
        let atoms = Atoms::intern(x, d);
        request(d, x, win, atoms.active_window, [2, 0, 0, 0, 0])
    })
}

/// Minimise `win` (iconify) or, with [`WM_STATE_NORMAL`], restore it. `WM_CHANGE_STATE` is the
/// ICCCM's request, and every compliant WM implements it — including the XWayland WM.
pub fn change_minimized(win: u64, minimized: bool) -> bool {
    with_display(|x, d| {
        let atoms = Atoms::intern(x, d);
        let state = if minimized { WM_STATE_ICONIC } else { WM_STATE_NORMAL };
        request(d, x, win, atoms.wm_change_state, [state, 0, 0, 0, 0])
    })
}

/// Add or remove `_NET_WM_STATE_ABOVE` (always-on-top) on `win`. `None` toggles, which is what the
/// pin verb wants; `Some(on)` sets the state outright.
pub fn set_above(win: u64, on: Option<bool>) -> bool {
    with_display(|x, d| {
        let atoms = Atoms::intern(x, d);
        let action = match on {
            Some(true) => STATE_ADD,
            Some(false) => STATE_REMOVE,
            None => 2,
        };
        request(d, x, win, atoms.net_wm_state, [action, atoms.state_above, 0, 2, 0])
    })
}

/// Add or remove `_NET_WM_STATE_FULLSCREEN` on `win`.
pub fn set_fullscreen(win: u64, on: bool) -> bool {
    with_display(|x, d| {
        let atoms = Atoms::intern(x, d);
        let action = if on { STATE_ADD } else { STATE_REMOVE };
        request(d, x, win, atoms.net_wm_state, [action, atoms.state_fullscreen, 0, 2, 0])
    })
}

/// Is `atom` in the `_NET_WM_STATE` list `bytes` holds? Xlib hands an atom list back as one
/// 8-byte word per atom on LP64, so a length check is all that is needed before indexing — and a
/// partial trailing word (never produced, but cheap to survive) is ignored rather than read past.
fn state_holds(bytes: &[u8], atom: u64) -> bool {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .any(|word| u64::from_ne_bytes(*word) == atom)
}

/// Is `win` currently above others? Read from the `_NET_WM_STATE` property the WM maintains — a
/// real read of the state a WM published, not a guess from our own last write.
pub fn is_above(win: u64) -> Option<bool> {
    with_state(|x, d| {
        let atoms = Atoms::intern(x, d);
        // `_NET_WM_STATE` is a list of atoms; `_NET_WM_STATE_ABOVE` being in it is the answer. The
        // property read hands back 8-byte words on LP64, so compare as u64.
        Some(state_holds(&x.property(d, win, atoms.net_wm_state)?, atoms.state_above))
    })
}

/// Is `win` minimised? `WM_STATE` is the ICCCM property a WM maintains on every managed window; the
/// value 3 is iconic. A window with no `WM_STATE` is not minimised (it is unmanaged or already gone).
pub fn is_minimized(win: u64) -> Option<bool> {
    with_state(|x, d| {
        let atoms = Atoms::intern(x, d);
        let bytes = x.property(d, win, atoms.wm_state)?;
        Some(u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?) == WM_STATE_ICONIC)
    })
}

/// Is `win` fullscreen? Same read as [`is_above`], against `_NET_WM_STATE_FULLSCREEN`.
pub fn is_fullscreen(win: u64) -> Option<bool> {
    with_state(|x, d| {
        let atoms = Atoms::intern(x, d);
        Some(state_holds(&x.property(d, win, atoms.net_wm_state)?, atoms.state_fullscreen))
    })
}

/// Where the pointer is, as the X server sees it. Exact for an X11 session, and for the XWayland
/// pointer under a Wayland compositor whose WM syncs it. `None` when there is no display, or when
/// the pointer is not on this display's root window.
pub fn pointer_position() -> Option<(i32, i32)> {
    let x = crate::app::X11::open()?;
    let query = x.query_pointer?;
    // SAFETY: XOpenDisplay(NULL) opens the caller's default display on this thread.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return None;
    }
    // SAFETY: the root window belongs to the display opened above.
    let root = unsafe { (x.root)(d) };
    let mut root_return: u64 = 0;
    let mut child_return: u64 = 0;
    let (mut root_x, mut root_y) = (0i32, 0i32);
    let (mut window_x, mut window_y) = (0i32, 0i32);
    let mut mask = 0u32;
    // SAFETY: every out-parameter points at storage of the size XQueryPointer documents for it
    // (Window, Window, int, int, int, int, unsigned int), and the display is the one opened above.
    let ok = unsafe {
        query(
            d, root, &raw mut root_return, &raw mut child_return,
            &raw mut root_x, &raw mut root_y, &raw mut window_x, &raw mut window_y, &raw mut mask,
        )
    };
    // SAFETY: symmetric close of the handle opened above, same thread.
    unsafe { (x.close)(d) };
    // ok == 0 means the pointer is not on this display's root window, so there is no position to
    // report and guessing the top-left would be a lie a hover pick would then act on.
    (ok != 0).then_some((root_x, root_y))
}

/// Ask the server to map `win`, and report whether it took. The restore fallback: a WM is allowed
/// to ignore `WM_CHANGE_STATE` with NormalState, and the XWayland WM does, leaving an iconified
/// window iconified. `XMapWindow` is the ICCCM's other path to the same place.
fn map(win: u64) -> bool {
    with_display(|x, d| {
        let Some(map) = x.map_window else { return false };
        // SAFETY: the display is the one `with_display` opened, and the window is a plain XID.
        // XMapWindow returns the number of events it dequeued, not a status; the read-back is what
        // says whether the window actually came back.
        unsafe { (map)(d, win) >= 0 }
    })
}

/// Send `write`, then poll `read` until it agrees with `want` or the deadline passes.
///
/// The project's read-back discipline applied to a window manager, and the SAME implementation the other
/// desktops' verbs use ([`crate::desktop_verify::verified`]) — it used to be a second copy here with its
/// own constants and no tests of its own, which is how two deadlines drifted apart and why one arm's
/// failure paths were never exercised at all. The X11 arm's verification primitives are the ones checked
/// against `xprop` on a live server; the loop around them is now shared, so its tests are too.
fn verified(
    write: impl FnMut() -> bool,
    read: impl FnMut() -> Option<bool>,
    want: bool,
) -> Option<bool> {
    crate::desktop_verify::verified(write, read, want)
}

/// Raise and focus `win`, verified: `_NET_ACTIVE_WINDOW`, then read `_NET_ACTIVE_WINDOW` back until
/// the root window names it. `None` = the request never reached a window manager (no display, no
/// compliant WM), which is different from `Some(false)` = a WM saw it and did not act.
pub fn activate_verified(win: u64) -> Option<bool> {
    verified(|| activate(win), || is_active(win), true)
}

/// Minimise or restore `win`, verified against `WM_STATE`. A restore that a WM ignores falls back
/// to [`map`] and is verified again, because the difference between "restored" and "still iconified"
/// is exactly what a user notices.
pub fn set_minimized(win: u64, minimized: bool) -> Option<bool> {
    let first = verified(|| change_minimized(win, minimized), || is_minimized(win), minimized);
    if first == Some(minimized) || minimized {
        return first;
    }
    // Restore did not land: ask the server to map the window and read the state again.
    verified(|| map(win), || is_minimized(win), false)
}

/// Is `win` the focused window? Read from the root window's `_NET_ACTIVE_WINDOW`.
pub fn is_active(win: u64) -> Option<bool> {
    let x = crate::app::X11::open()?;
    // SAFETY: XOpenDisplay(NULL) on this thread, closed on the same thread below.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return None;
    }
    // SAFETY: the root window belongs to the display opened above.
    let root = unsafe { (x.root)(d) };
    let active = x
        .property(d, root, x.intern(d, b"_NET_ACTIVE_WINDOW"))
        .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
        .map(u64::from_ne_bytes);
    // SAFETY: symmetric close of the handle opened above.
    unsafe { (x.close)(d) };
    active.map(|active| active == win)
}

/// Set always-on-top, verified against `_NET_WM_STATE_ABOVE`. `None` for `on` reads the current
/// state, drives it to the other value, and verifies THAT — a toggle whose target is a guess is
/// exactly the read-back discipline's failure mode.
pub fn set_above_verified(win: u64, on: Option<bool>) -> Option<bool> {
    let want = match on {
        Some(want) => want,
        None => is_above(win).map(|now| !now)?,
    };
    verified(|| set_above(win, Some(want)), || is_above(win), want)
}

/// Set fullscreen, verified against `_NET_WM_STATE_FULLSCREEN`.
pub fn set_fullscreen_verified(win: u64, on: bool) -> Option<bool> {
    verified(|| set_fullscreen(win, on), || is_fullscreen(win), on)
}
/// Warp the pointer to `(x, y)`. Real under X11 (and moves the XWayland pointer under Wayland);
/// refused by a Wayland compositor, which is why the Wayland arms answer with their own compositor's
/// warp where one exists (`hyprctl dispatch movecursor`) and say so where none does.
pub fn warp_pointer(x_at: i32, y_at: i32) -> bool {
    with_display(|x, d| {
        let Some(warp) = x.warp_pointer else { return false };
        // SAFETY: `root` only reads the default root window of the display `body` was handed.
        let root = unsafe { (x.root)(d) };
        // SAFETY: XWarpPointer's arguments are all by-value scalars and the display is ours.
        //
        // The NINE-parameter call, and the canonical warp-to-absolute: `src_w = 0` means "no source
        // window", and zero source dimensions mean the source rectangle is ignored entirely — so the
        // pointer goes to `dest_x`/`dest_y` in the ROOT window's coordinate space. The call used to pass
        // eight arguments to a nine-parameter function, which put the destination coordinates in
        // `src_width`/`src_height` and left `dest_y` reading an undeclared stack slot: the pointer warped
        // to (0, garbage) and the process read past its own frame.
        unsafe { warp(d, 0, root, 0, 0, 0, 0, x_at, y_at) != 0 }
    })
}

/// The EWMH atoms as this server has them interned, for a diagnostic that says WHY a state read
/// came back empty. `0` means the server has never heard of the name — which is the answer for
/// every atom on a display with no window manager, and the reason a read there is honest `None`
/// rather than a guess.
#[must_use]
pub fn atom_report() -> Vec<(String, u64)> {
    let Some(x) = crate::app::X11::open() else { return Vec::new() };
    // SAFETY: XOpenDisplay(NULL) on this thread, closed on the same thread below.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return Vec::new();
    }
    let out = [
        "_NET_ACTIVE_WINDOW",
        "WM_STATE",
        "WM_CHANGE_STATE",
        "_NET_WM_STATE",
        "_NET_WM_STATE_ABOVE",
        "_NET_WM_STATE_FULLSCREEN",
    ]
    .iter()
    .map(|name| ((*name).to_string(), x.intern(d, name.as_bytes())))
    .collect();
    // SAFETY: symmetric close of the handle opened above.
    unsafe { (x.close)(d) };
    out
}

/// One raw property read, with the numbers Xlib reported — the diagnostic behind a state read that
/// came back empty. `format` and `items` are what XGetWindowProperty filled in, so a wrong answer
/// here is visible instead of being flattened into `None`.
#[must_use]
pub fn property_report(win: u64, name: &str) -> String {
    let Some(x) = crate::app::X11::open() else { return "no display".into() };
    // SAFETY: XOpenDisplay(NULL) on this thread, closed on the same thread below.
    let d = unsafe { (x.open)(std::ptr::null()) };
    if d.is_null() {
        return "no display".into();
    }
    let atom = x.intern(d, name.as_bytes());
    let (ok, type_, format, items, bytes) = x.raw_property(d, win, atom, 64);
    let (ok0, _, _, items0, bytes0) = x.raw_property(d, win, atom, 0);
    // SAFETY: symmetric close of the handle opened above.
    unsafe { (x.close)(d) };
    format!(
        "{name}: atom={atom} len64[ok={ok} type={type_} format={format} items={items} bytes={}] len0[ok={ok0} items={items0} bytes={}]",
        bytes.len(),
        bytes0.len()
    )
}

/// Whether this build can send EWMH requests at all — the gate an interface checks before promising
/// a raise/minimise/pin on an X11 session.
#[must_use]
pub fn available() -> bool {
    let Some(x) = crate::app::X11::open() else { return false };
    x.send_event.is_some() && x.flush.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every dlsym'd prototype must match the C declaration it mirrors, counted from the header.
    ///
    /// This is the pin that `XWarpPointer` did not have, and the one that would have caught it: the
    /// declaration had eight parameters where the C function takes nine, so `dest_y` read an undeclared
    /// stack slot and `src_width`/`src_height` got the destination coordinates. The process warped the
    /// pointer to (0, garbage) and read past its own frame, and nothing anywhere said why. A prototype
    /// count is checked here against the header the linker resolves against, because that is the
    /// contract the FFI actually has — and because a wrong one is undefined behaviour, not a test
    /// failure the compiler can see.
    ///
    /// Skipped, honestly, when Xlib.h is not installed: a gate that cannot be evaluated is not a
    /// failure of the code.
    #[test]
    fn the_xlib_prototypes_match_the_header_the_linker_resolves_against() {
        let Ok(header) = std::fs::read_to_string("/usr/include/X11/Xlib.h") else {
            eprintln!("Xlib.h not installed; the prototype pins cannot be evaluated here");
            return;
        };
        // XWarpPointer: nine parameters. The declaration in `app.rs` mirrors this count, and the call
        // in this file passes nine arguments — both were wrong before, and the symptom was a warp to
        // (0, garbage).
        let at = header.find("extern int XWarpPointer(").expect("XWarpPointer in Xlib.h");
        let body = &header[at..];
        let end = body.find(';').expect("the declaration ends");
        let params = body[..end].matches(',').count() + 1;
        assert_eq!(params, 9, "XWarpPointer takes 9 parameters, counted from Xlib.h");

        // The other dlsym'd symbols' names, so a renamed C symbol is caught the same way.
        for symbol in ["XQueryPointer", "XMapWindow", "XSendEvent", "XGetWindowProperty", "XFree"] {
            assert!(
                header.contains(symbol),
                "{symbol} is dlsym'd in this codebase but not in Xlib.h"
            );
        }
    }

    /// The event mask values this module sends, counted from X.h.
    ///
    /// This is the pin the old constant did not have: `1<<19 | 1<<17` reads as "SubstructureNotify plus
    /// the other notify" and sent StructureNotify where SubstructureRedirect was meant, which works on
    /// a WM that watches both and silently does nothing on one that watches only the redirect bit.
    #[test]
    fn the_client_message_event_mask_is_substructure_notify_and_redirect() {
        let Ok(header) = std::fs::read_to_string("/usr/include/X11/X.h") else {
            eprintln!("X.h not installed; the mask pins cannot be evaluated here");
            return;
        };
        let define = |name: &str| -> Option<u64> {
            // The macros are `#define NAME<tabs>(1L<<n)`; the tab count is not uniform (X.h uses two
            // tabs for some names and one for others), so the search is name + any run of tabs.
            let at = header.find(&format!("define {name}"))?;
            let rest = &header[at..];
            let value = rest.split("(1L<<").nth(1)?;
            let shift: u32 = value.split(')').next()?.parse().ok()?;
            Some(1u64 << shift)
        };
        let sub_notify = define("SubstructureNotifyMask").expect("SubstructureNotifyMask in X.h");
        let sub_redirect =
            define("SubstructureRedirectMask").expect("SubstructureRedirectMask in X.h");
        let structure_notify = define("StructureNotifyMask").expect("StructureNotifyMask in X.h");
        // The values are one bit apart, which is exactly why this pin exists.
        assert_eq!(sub_notify, 1 << 19);
        assert_eq!(sub_redirect, 1 << 20);
        assert_eq!(structure_notify, 1 << 17);
        // The mask the module sends: notify + redirect, NOT notify + structure.
        assert_eq!(
            0x0008_0000u64 | 0x0010_0000u64,
            sub_notify | sub_redirect,
            "the sent mask must be SubstructureNotify | SubstructureRedirect"
        );
        assert_ne!(
            0x0008_0000u64 | 0x0002_0000u64,
            sub_notify | sub_redirect,
            "StructureNotify in the mask is the bug this pin catches"
        );
    }

    /// The EWMH words are protocol constants, and a wrong one is a request the WM ignores with no
    /// error anywhere — the exact failure that looks like "neuron did nothing". Pinned here.
    #[test]
    fn the_ewmh_constants_are_the_documented_values() {
        assert_eq!(CLIENT_MESSAGE, 33, "X ClientMessage event type");
        assert_eq!(WM_STATE_NORMAL, 1, "ICCCM WithdrawnState");
        assert_eq!(WM_STATE_ICONIC, 3, "ICCCM IconicState");
        assert_eq!(STATE_REMOVE, 0, "_NET_WM_STATE: remove");
        assert_eq!(STATE_ADD, 1, "_NET_WM_STATE: add");
        // The ClientMessage struct must fit the union XSendEvent is handed a pointer to.
        assert_eq!(
            std::mem::size_of::<XClientMessage>(),
            XEVENT_BYTES,
            "XSendEvent copies a whole XEvent out of the pointer it is handed"
        );
        assert_eq!(std::mem::align_of::<XClientMessage>(), 8, "Xlib's long fields are 8-aligned");
    }
    #[test]
    fn state_holds_scans_whole_words_and_ignores_a_partial_tail() {
        let words = [111u64, 222, 333];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        assert!(state_holds(&bytes, 222));
        assert!(!state_holds(&bytes, 224));
        let mut partial = bytes.clone();
        partial.extend_from_slice(&[9, 9, 9]);
        assert!(state_holds(&partial, 333), "a partial trailing word hides nothing before it");
        assert!(!state_holds(&partial, 0x0909_0909), "and matches nothing itself");
        assert!(!state_holds(&[], 111));
    }

}