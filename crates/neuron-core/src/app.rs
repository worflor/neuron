// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Focused-window detection — the input for app-aware profile switching. Knowing which
//! executable is in the foreground lets the daemon auto-apply a profile (game profile when a
//! game has focus, a calm one for the browser, ...). Read-only OS query, no hooks.

/// Last resolved `(hwnd, pid) -> exe name`, memoized.
///
/// `foreground_app` is called on the LIVE DISPATCH THREAD (via `Context::capture`, for every macro
/// press that needs context), and its expensive half is the `OpenProcess` +
/// `QueryFullProcessImageNameW` round trip — measured as the bulk of a ~380µs context capture. The
/// cheap half (`GetForegroundWindow` + `GetWindowThreadProcessId`) is enough to tell whether the
/// answer can be reused, so repeat presses in the same window skip the round trip entirely.
///
/// ONE slot, deliberately: the foreground window is singular by definition, so a slot per window
/// would be storage for a question nobody asks. A miss simply costs what the whole call used to.
///
/// Keyed on the `(hwnd, pid)` PAIR, not either alone. Window handles and process ids are both
/// recycled after their owner dies, but for a stale entry to be wrongly reused BOTH would have to be
/// reissued together to a different executable. Cheap insurance against the one failure this memo
/// could otherwise introduce — an app-scoped rule matching on a stale name.
#[cfg(windows)]
static FOREGROUND_MEMO: std::sync::Mutex<Option<(isize, u32, String)>> =
    std::sync::Mutex::new(None);

/// The executable name of the currently-focused window, lowercased (e.g. "valorant.exe").
/// None if there's no foreground window or it can't be queried.
///
/// Memoized on the focused window — see [`FOREGROUND_MEMO`]. Callers get the same answer they always
/// did; they just usually get it without a process-query syscall.
#[cfg(windows)]
pub fn foreground_app() -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &raw mut pid);
        if pid == 0 {
            return None;
        }
        let key = (hwnd as isize, pid);
        // A leaf lock — nothing else is acquired while it is held, so it cannot deadlock against the
        // dispatch or macro-host locks the callers may already hold.
        if let Some((h, p, name)) = FOREGROUND_MEMO
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if (*h, *p) == key {
                return Some(name.clone());
            }
        }
        let mut name = image_name(pid)?;
        // A packaged (Store/UWP) app's top-level window belongs to its frame host; the app itself
        // owns a child window. Resolve that, or every packaged app would read as the host.
        let framed = name == FRAME_HOST;
        if framed {
            if let Some(hosted) = hosted_app_pid(hwnd, pid).and_then(image_name) {
                name = hosted;
            }
        }
        // Memoize only a SUCCESSFUL resolve. Caching a failure would mean a window we momentarily
        // could not query stayed unknown for as long as it kept focus; a frame host whose app has
        // not attached its window yet is retried the same way.
        if name == FRAME_HOST {
            return Some(name);
        }
        *FOREGROUND_MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((key.0, key.1, name.clone()));
        Some(name)
    }
}

#[cfg(windows)]
const FRAME_HOST: &str = "applicationframehost.exe";

/// Lowercased executable basename of process `pid`.
#[cfg(windows)]
fn image_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked before use and closed before returning; `buf` outlives the call
    // and `len` carries its capacity in, the written length out.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &raw mut len);
        CloseHandle(h);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/']).next().map(str::to_lowercase)
    }
}

/// The process owning a child window of `frame` that isn't the frame host (`host_pid`) itself.
#[cfg(windows)]
fn hosted_app_pid(frame: windows_sys::Win32::Foundation::HWND, host_pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId};
    struct Search {
        host: u32,
        found: u32,
    }
    unsafe extern "system" fn visit(child: HWND, lp: LPARAM) -> i32 {
        // SAFETY: `lp` is the `&mut Search` passed below, alive for the whole enumeration.
        let search = unsafe { &mut *(lp as *mut Search) };
        let mut pid = 0u32;
        // SAFETY: `child` comes from the enumeration; `pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(child, &raw mut pid) };
        if pid != 0 && pid != search.host {
            search.found = pid;
            return 0;
        }
        1
    }
    let mut search = Search { host: host_pid, found: 0 };
    // SAFETY: `visit` matches WNDENUMPROC and only dereferences `search`, which outlives the call.
    unsafe { EnumChildWindows(frame, Some(visit), &raw mut search as LPARAM) };
    (search.found != 0).then_some(search.found)
}

/// Is `exe` (a lowercased basename, as [`foreground_app`] returns) neuron itself? Its window and
/// overlays taking focus is not the user leaving the app they were in.
#[must_use]
pub fn is_neuron(exe: &str) -> bool {
    static OWN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let own = OWN.get_or_init(|| {
        let path = std::env::current_exe().ok()?;
        Some(path.file_name()?.to_string_lossy().to_lowercase())
    });
    exe == "neuron-app.exe" || own.as_deref() == Some(exe)
}

/// Forget the memoized foreground app, so the next [`foreground_app`] re-queries the OS.
///
/// Exists for tests, which must not inherit whatever window happened to be focused during an earlier
/// test in the same process — and as the escape hatch if a caller ever needs a guaranteed-fresh read.
pub fn forget_foreground_memo() {
    #[cfg(windows)]
    {
        *FOREGROUND_MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    #[cfg(target_os = "linux")]
    {
        linux::forget_memo();
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::focus_file_pair as linux_focus_file_pair;

#[cfg(target_os = "linux")]
pub(crate) use linux::{
    exe_for_pid, x11_active_window, x11_focused_window, x11_windows, X11, XImage,
};

/// Where the pointer is, when this X server can say for certain. `None` everywhere it cannot, which
/// is the only honest answer available: GTK's own query returns `(0, 0)` with a valid screen on a
/// Wayland session rather than reporting failure, so it cannot be used as a fallback. The caller —
/// [`crate::desktop_act::cursor`] — falls back to the desktop's own answer instead, which is exact
/// where a desktop has one.
#[cfg(target_os = "linux")]
#[must_use]
pub fn x11_pointer() -> Option<(i32, i32)> {
    crate::x11_wm::pointer_position()
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn x11_pointer() -> Option<(i32, i32)> {
    None
}

#[cfg(target_os = "linux")]
pub fn foreground_app() -> Option<String> {
    linux::focused_app()
}

/// Which provider is answering the foreground question, for the interface that has to explain an
/// empty answer: `bridge` (the shell extension's focus file), `x11` (EWMH, covering XWayland
/// windows under GNOME), or `none`. Callers show a reason when it is `none` — a silent blank reads
/// as a bug, and on this platform the cause is usually a missing piece the user can install.
#[cfg(target_os = "linux")]
pub fn focus_provider() -> &'static str {
    linux::focus_provider()
}

#[cfg(windows)]
pub fn focus_provider() -> &'static str {
    "shell"
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn focus_provider() -> &'static str {
    "none"
}

/// Linux focused-app resolution. No single API exists — Wayland compositors do not expose other
/// apps' focus to third-party processes (by design), so this is a provider chain, ordered cheapest
/// and most authoritative first:
///
/// 1. **The focus file** (`$XDG_RUNTIME_DIR/neuron/focus.json`), written by the tiny bundled GNOME
///    shell extension (see `packaging/linux/gnome-shell/`). Running INSIDE the shell, it sees
///    native Wayland windows' focus directly; it rewrites the file atomically on every focus change
///    and on a 3 s beat, so a stale file honestly reads as "unknown" instead of freezing on the
///    last answer a dead shell wrote.
/// 2. **X11/EWMH** (`_NET_ACTIVE_WINDOW` → `_NET_WM_PID` → `/proc/<pid>/exe`, with `WM_CLASS` as
///    the fallback name). On an Xorg session this sees every window; under GNOME Wayland it covers
///    XWayland windows — which includes most games. The X client is dlopen'd, never a link-time
///    dependency, so the same binary runs on a headless box with no libX11 at all.
///
/// Both providers end in an exe NAME (lowercased basename), matching what the Windows arm reports
/// and what `Trigger::AppFocus` needles match against.
#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Mutex;

    /// Single-slot memo, the Windows arm's discipline: the expensive half of a resolve is the
    /// property reads + `/proc` walk, and the answer is stable per pid (an exe cannot change while
    /// its pid lives). One slot — the foreground window is singular by definition.
    static MEMO: Mutex<Option<(u32, String)>> = Mutex::new(None);

    /// The focused app, through the desktop seam's provider chain (focus file → compositor IPC →
    /// EWMH). This stays the memoised front door; the chain itself lives in [`crate::desktop`] so
    /// one place knows what a Linux desktop will and will not say.
    pub fn focused_app() -> Option<String> {
        if let Some(app) = crate::desktop::focused_exe() {
            return Some(app);
        }
        // The chain did not name an app; the X11 arm can still answer from WM_CLASS alone, which
        // is the last resort for a window whose pid is unreadable.
        x11_active_exe()
    }

    /// Which provider is live — see [`crate::desktop::focus_provider`].
    pub fn focus_provider() -> &'static str {
        crate::desktop::focus_provider()
    }

    pub fn forget_memo() {
        MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }

    /// The focused window's pid + title + app id as the shell extension reports them — shared with
    /// `macros::context` (the title half of a context capture). `None` when no live extension.
    ///
    /// Three slots, not two: merging the pid-less `app` fallback into the title slot made
    /// `focused_exe` blind (it reads `app_id`, which stayed empty) and made context captures report
    /// the app id AS the title. The extension writes all three fields; the tuple carries all three.
    pub(crate) fn focus_file_pair() -> Option<(u32, Option<String>, Option<String>)> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
        let mut path = std::path::PathBuf::from(dir);
        path.push("neuron/focus.json");
        let meta = std::fs::metadata(&path).ok()?;
        // The extension refreshes the file every 3 s. Older than 10 s means the shell died or the
        // extension was unloaded — report unknown rather than serving a frozen name forever.
        if meta.modified().ok()?.elapsed().ok()? > std::time::Duration::from_secs(10) {
            return None;
        }
        let body = std::fs::read_to_string(&path).ok()?;
        let doc: serde_json::Value = serde_json::from_str(&body).ok()?;
        // The extension writes `app` for the pid-less case — XWayland windows the shell cannot name a
        // pid for carry the `.desktop` app id instead, and discarding it made every such window
        // unidentifiable to app-aware profiles. The pid stays authoritative when present; `app` is
        // the fallback for the pid-less shape, matching how the caller resolves a pid to an exe.
        let pid = doc.get("pid").and_then(serde_json::Value::as_u64).unwrap_or(0) as u32;
        let app = doc.get("app").and_then(serde_json::Value::as_str).map(str::to_string);
        let title = doc.get("title").and_then(serde_json::Value::as_str).map(str::to_string);
        // A pid of 0 means "the shell could not name one" — never a real pid.
        Some((pid, title, app))
    }

// ── the X11/EWMH provider: libX11 dlopen'd, one Display per call ──────────────────────────
    //
    // Why dlopen and not a link dep: a headless daemon box has no X, and the CLI must load there.
    // Why one Display per call: an Xlib Display is thread-bound, and the 1.2 s AppFocus cadence plus
    // per-press context captures make a ~0.3 ms local connect immaterial. One Display PER CALL does
    // not make the library thread-safe, though — see `X11::init_library`, which is what does.
    mod x {
        pub type Atom = u64;
        pub type Window = u64;
    }

    /// `XA_ANY`, the "accept any type" sentinel for XGetWindowProperty's req_type.
    fn atom_any() -> x::Atom {
        0
    }

    /// `Success` in X11 is **0** (`#define Success 0` in X.h), and a non-zero `Status` is an error
    /// code. Reading that the C way — "non-zero is fine" — discards every successful reply and
    /// reports every property as absent, which is a silent lie rather than a failure. Measured
    /// against a live XWayland server, where `_NET_WM_STATE` demonstrably held values while this
    /// constant said it did not.
    const X_SUCCESS: i32 = 0;

    /// `dlsym` for a NUL-terminated literal name, as an address or `None`.
    ///
    /// # SAFETY
    /// `lib` must be a live `dlopen` handle and `name` a NUL-terminated symbol name.
    unsafe fn dlsym_opt(lib: *mut core::ffi::c_void, name: &[u8]) -> Option<usize> {
        let mut name = name.to_vec();
        name.push(0);
        // SAFETY: the caller guarantees the handle and the literal name.
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
        (!ptr.is_null()).then_some(ptr as usize)
    }

    /// Protocol errors Xlib has reported, counted rather than acted on. See
    /// [`X11::init_library`] for why the default handler's `exit(1)` cannot be allowed to stand.
    static PROTOCOL_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn protocol_errors() -> u64 {
        PROTOCOL_ERRORS.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The installed `XErrorHandler`: count, and return. Returning a non-null handler pointer keeps
    /// Xlib from restoring its default, so nothing downstream can `exit(1)` behind our back.
    extern "C" fn count_error(_display: *mut core::ffi::c_void, _error: *mut core::ffi::c_void) -> i32 {
        PROTOCOL_ERRORS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        0
    }

    /// One window's map state, the `State*` field of `XWindowAttributes` (Xlib is a 64-bit ABI here:
    /// an XID, then ints; the padding is part of the struct's own layout, so the field is read at
    /// its documented offset rather than guessed from a Rust mirror).
    /// `XImage` prefix (Xlib.h): only the fields a pixel reader needs, in header order. The
    /// trailing function-pointer block is never read — `XDestroyImage` owns the whole struct.
    #[repr(C)]
    pub(crate) struct XImage {
        pub width: i32,
        pub height: i32,
        pub xoffset: i32,
        pub format: i32,
        pub data: *mut u8,
        pub byte_order: i32,
        pub bitmap_unit: i32,
        pub bitmap_bit_order: i32,
        pub bitmap_pad: i32,
        pub depth: i32,
        pub bytes_per_line: i32,
        pub bits_per_pixel: i32,
        pub red_mask: u64,
        pub green_mask: u64,
        pub blue_mask: u64,
    }

    const _: () = assert!(std::mem::offset_of!(XImage, red_mask) == 56, "XImage layout drifted from Xlib.h");

    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct XWindowAttributes {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        border_width: i32,
        depth: i32,
        visual: *mut core::ffi::c_void,
        root: x::Window,
        class: i32,
        bit_gravity: i32,
        win_gravity: i32,
        backing_store: i32,
        backing_planes: u64,
        backing_pixel: u64,
        save_under: i32,
        map_installed: i32,
        map_state: i32,
        all_event_masks: i64,
        your_event_mask: i64,
        do_not_propagate_mask: i64,
        override_redirect: i32,
        screen: *mut core::ffi::c_void,
    }

    pub(crate) struct X11 {
        pub(crate) open: unsafe extern "C" fn(*const u8) -> *mut core::ffi::c_void,
        pub(crate) close: unsafe extern "C" fn(*mut core::ffi::c_void) -> i32,
        pub(crate) intern: unsafe extern "C" fn(*mut core::ffi::c_void, *const u8, i32) -> x::Atom,
        pub(crate) root: unsafe extern "C" fn(*mut core::ffi::c_void) -> x::Window,
        /// `XQueryTree`: the children of one window. This is how libX11 enumerates — there is no
        /// `XEnumWindows` in Xlib (that name is an Xt/Xmu fiction, and a build that links one gets
        /// an unresolved symbol or a silent empty list). Walking the tree a few levels deep reaches
        /// every mapped client under any compliant WM.
        pub(crate) query_tree: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                *mut x::Window,
                *mut x::Window,
                *mut *mut x::Window,
                *mut u32,
            ) -> i32,
        >,
        pub(crate) fetch_name: Option<
            unsafe extern "C" fn(*mut core::ffi::c_void, x::Window, *mut *mut u8) -> i32,
        >,
        pub(crate) get_attributes: Option<
            unsafe extern "C" fn(*mut core::ffi::c_void, x::Window, *mut XWindowAttributes) -> i32,
        >,
        /// `XSendEvent(Display*, Window w, Bool propagate, long event_mask, XEvent*)` — the event
        /// is the LAST argument and the mask is a `long`, per Xlib.h. Verified against a live
        /// server: guessing the order here is a segfault inside libX11, not a compile error.
        pub(crate) send_event: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                i32,
                i64,
                *mut core::ffi::c_void,
            ) -> i32,
        >,
        pub(crate) flush: Option<unsafe extern "C" fn(*mut core::ffi::c_void) -> i32>,
        pub(crate) query_pointer: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                *mut x::Window,
                *mut x::Window,
                *mut i32,
                *mut i32,
                *mut i32,
                *mut i32,
                *mut u32,
            ) -> i32,
        >,
        /// `XMapWindow`: the client-side map request. Not a window-manager request — the server maps
        /// any window — but a compliant WM watching SubstructureNotify acts on it, and it is the only
        /// restore that works when a WM ignores `WM_CHANGE_STATE` with NormalState (the XWayland WM
        /// on this box does exactly that).
        pub(crate) map_window: Option<unsafe extern "C" fn(*mut core::ffi::c_void, x::Window) -> i32>,
        /// `XWarpPointer`'s NINE parameters, in the order Xlib.h declares them: display, src_w,
        /// dest_w, src_x, src_y, src_width, src_height, dest_x, dest_y. Eight here would make `dest_y`
        /// read an undeclared stack slot and put `src_width`/`src_height` where `x`/`y` belong — the
        /// pointer warping to (0, garbage) while the process reads past its own frame. An unpinned
        /// prototype is undefined behaviour, not a mistake the compiler can see; the test that pins
        /// this declaration against Xlib.h is in `x11_wm`.
        pub(crate) warp_pointer: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                x::Window,
                i32,
                i32,
                u32,
                u32,
                i32,
                i32,
            ) -> i32,
        >,
        pub(crate) get_prop: unsafe extern "C" fn(
            *mut core::ffi::c_void, x::Window, x::Atom, i64, i64, i32, x::Atom,
            *mut x::Atom, *mut i32, *mut u64, *mut u64, *mut *mut u8,
        ) -> i32,
        pub(crate) free: unsafe extern "C" fn(*mut core::ffi::c_void) -> i32,
        /// `XGetImage(dpy, w, x, y, width, height, plane_mask, format)` — the screen-ambient
        /// grabber's capture. Optional like the other non-focus symbols.
        pub(crate) get_image: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void, x::Window, i32, i32, u32, u32, u64, i32,
            ) -> *mut XImage,
        >,
        pub(crate) destroy_image: Option<unsafe extern "C" fn(*mut XImage) -> i32>,
        pub(crate) get_pixel: Option<unsafe extern "C" fn(*mut XImage, i32, i32) -> u64>,
        pub(crate) get_geometry: Option<
            unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                *mut x::Window,
                *mut i32,
                *mut i32,
                *mut u32,
                *mut u32,
                *mut u32,
                *mut i32,
            ) -> i32,
        >,
    }

    impl X11 {
        /// The one-time library setup a multi-threaded Xlib user owes, plus the error handler that
        /// decides what a protocol error means to us.
        ///
        /// **Threads.** libX11 keeps global state — the display list, the IO and error handler
        /// tables, locale and XKB globals, its allocator hooks — none of it protected unless
        /// `XInitThreads()` succeeds. One `Display` per call does NOT make that safe: this process
        /// opens displays on the dispatch thread, on the GUI thread and in the diagnostics bench at
        /// once, and a race inside libX11 is a hang or heap corruption in the middle of a button
        /// press. So it is called once, before the first display, and a failure means NO display is
        /// opened at all rather than running unsafely and quietly.
        ///
        /// **Errors.** Xlib's DEFAULT error handler prints the error and calls `exit(1)`. That is the
        /// wrong contract for a window sweep: a window destroyed between the tree walk and its
        /// property read is an ordinary race (users close windows), and it arrives as `BadWindow` on
        /// a request whose window has since died. Under the default handler that kills the tray app
        /// with no crash log and no cause. So the handler counts, and [`Self::errors_since`] lets a
        /// caller turn "the window is gone" into the benign answer it already gives for an unreadable
        /// one.
        fn init_library() -> bool {
            static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *READY.get_or_init(|| {
                // SAFETY: null-terminated literal names; the handle lives for the process.
                let Some(lib) = [c"libX11.so.6".as_ptr(), c"libX11.so".as_ptr()]
                    .iter()
                    .find_map(|name| {
                        let handle = unsafe { libc::dlopen(name.cast(), libc::RTLD_LAZY) };
                        (!handle.is_null()).then_some(handle)
                    })
                else {
                    return false;
                };
                // SAFETY: both symbols are looked up by literal name and checked non-null.
                unsafe {
                    if let Some(init) = dlsym_opt(lib, b"XInitThreads") {
                        // XInitThreads takes no arguments and must precede every other Xlib call;
                        // this is that first call, once per process. The address came from dlsym for
                        // this exact name, so it is that function.
                        let init: unsafe extern "C" fn() -> i32 = std::mem::transmute_copy(&init);
                        if init() == 0 {
                            return false;
                        }
                    }
                    if let Some(set_handler) = dlsym_opt(lib, b"XSetErrorHandler") {
                        // XSetErrorHandler takes an XErrorHandler and returns the previous one;
                        // `count_error` matches that signature and is a `fn` item, so its address is
                        // the handler Xlib will call. Installed before any display is opened, so no
                        // request can reach the default handler.
                        let set_handler: unsafe extern "C" fn(usize) -> usize =
                            std::mem::transmute_copy(&set_handler);
                        set_handler(count_error as *const () as usize);
                    }
                }
                true
            })
        }

        /// The protocol-error count as it stands. Pass it to [`Self::errors_since`] after a group of
        /// reads to learn whether anything the caller read has gone away underneath it.
        pub(crate) fn error_mark() -> u64 {
            protocol_errors()
        }

        /// How many protocol errors arrived since `mark`.
        pub(crate) fn errors_since(mark: u64) -> u64 {
            protocol_errors().saturating_sub(mark)
        }

        pub(crate) fn open() -> Option<Self> {
            if !Self::init_library() {
                return None;
            }
            // SAFETY: null-terminated literal names; the handle lives for the process (Xlib is
            // effectively resident once loaded).
            let lib = [c"libX11.so.6".as_ptr(), c"libX11.so".as_ptr()]
                .iter()
                .find_map(|name| {
                    let handle = unsafe { libc::dlopen(name.cast(), libc::RTLD_LAZY) };
                    (!handle.is_null()).then_some(handle)
                })?;
            // SAFETY: `lib` is the handle above and every name is a literal.
            let sym = |name: &'static [u8]| -> Option<usize> { unsafe { dlsym_opt(lib, name) } };
            /// Transmute a dlsym'd address to the specific fn-pointer type its field demands —
            /// one helper, instantiated per call site.
            //
            // SAFETY: a dlsym'd void* is a function pointer of exactly the type we asked the X11
            // headers to define; every fn pointer is one machine word, so copying usize's bytes into
            // it is the address, and the address is known non-null.
            unsafe fn fp<T>(ptr: usize) -> T { std::mem::transmute_copy::<usize, T>(&ptr) }
            Some(Self {
                // SAFETY: each dlsym address is non-null and is the function pointer its field
                // declares — the X11 ABI defines these exact signatures.
                open: unsafe { fp(sym(b"XOpenDisplay")?) },
                close: unsafe { fp(sym(b"XCloseDisplay")?) },
                intern: unsafe { fp(sym(b"XInternAtom")?) },
                root: unsafe { fp(sym(b"XDefaultRootWindow")?) },
                // Optional: the focus path only needs the four above, so a libX11 without these (a
                // stripped server library) still answers focus questions — it just cannot enumerate
                // or act on a window, and the capability report says so.
                query_tree: sym(b"XQueryTree").map(|p| unsafe { fp(p) }),
                fetch_name: sym(b"XFetchName").map(|p| unsafe { fp(p) }),
                get_attributes: sym(b"XGetWindowAttributes").map(|p| unsafe { fp(p) }),
                send_event: sym(b"XSendEvent").map(|p| unsafe { fp(p) }),
                flush: sym(b"XFlush").map(|p| unsafe { fp(p) }),
                query_pointer: sym(b"XQueryPointer").map(|p| unsafe { fp(p) }),
                map_window: sym(b"XMapWindow").map(|p| unsafe { fp(p) }),
                warp_pointer: sym(b"XWarpPointer").map(|p| unsafe { fp(p) }),
                get_prop: unsafe { fp(sym(b"XGetWindowProperty")?) },
                free: unsafe { fp(sym(b"XFree")?) },
                get_image: sym(b"XGetImage").map(|p| unsafe { fp(p) }),
                destroy_image: sym(b"XDestroyImage").map(|p| unsafe { fp(p) }),
                get_pixel: sym(b"XGetPixel").map(|p| unsafe { fp(p) }),
                get_geometry: sym(b"XGetGeometry").map(|p| unsafe { fp(p) }),
            })
        }

        /// Read one window property as raw bytes (format-8) or as one `long` item (formats 32).
        /// `None` = property missing, empty, or unreadable — including unreadable because the window
        /// died between the sweep and this read, which the installed error handler turns into an
        /// ordinary miss instead of a process exit.
        pub(crate) fn property(&self, d: *mut core::ffi::c_void, win: x::Window, atom: x::Atom) -> Option<Vec<u8>> {
            let (_, _, _, _, out) = self.raw_property(d, win, atom, 64);
            (!out.is_empty()).then_some(out)
        }

        /// The same read, but only when the property's own type matches — `WM_CLASS` answers as
        /// `STRING`, a UTF-8 title as `UTF8_STRING`, and a caller that wants the UTF-8 one must not
        /// accept a Latin-1 buffer wearing the same atom.
        pub(crate) fn property_with_type(
            &self,
            d: *mut core::ffi::c_void,
            win: x::Window,
            atom: x::Atom,
            want: x::Atom,
        ) -> Option<Vec<u8>> {
            let (_, type_, _, _, out) = self.raw_property(d, win, atom, 64);
            if out.is_empty() || type_ != want {
                return None;
            }
            Some(out)
        }

        /// One CARD32 property as a native integer — `_NET_WM_PID`, `_NET_ACTIVE_WINDOW`.
        ///
        /// Xlib widens each 32-bit item to a `long` in the returned buffer (8 bytes on LP64), and has
        /// done so in every version since the 1990s — but a reader that assumes a fixed width is one
        /// format away from reading garbage. The two sites that used to disagree about this
        /// produced `pid = 0` from one of them, which silently demoted an `AppFocus` rule to a
        /// `WM_CLASS` guess. So: take the low four bytes of whatever came back, native order, and
        /// refuse an empty property.
        pub(crate) fn card32(&self, d: *mut core::ffi::c_void, win: x::Window, atom: x::Atom) -> Option<u32> {
            let bytes = self.property(d, win, atom)?;
            let mut word = [0u8; 4];
            for (slot, byte) in word.iter_mut().zip(bytes.iter()) {
                *slot = *byte;
            }
            Some(u32::from_ne_bytes(word))
        }

        /// The raw numbers one property read produced: `Status`, the property's own type and format,
        /// how many items it holds, and the bytes. `property` collapses all of that to an `Option`,
        /// which is right for a caller and useless for finding out WHY a read came back empty.
        pub(crate) fn raw_property(
            &self,
            d: *mut core::ffi::c_void,
            win: x::Window,
            atom: x::Atom,
            long_length: i64,
        ) -> (i32, u64, i32, u64, Vec<u8>) {
            let mut type_ = 0u64;
            let mut format = 0i32;
            let mut items = 0u64;
            let mut after = 0u64;
            let mut data = std::ptr::null_mut();
            // SAFETY: XGetWindowProperty only writes through the six out-pointers below and the
            // returned buffer it owns (freed before returning); every scalar argument is an XID.
            let ok = unsafe {
                (self.get_prop)(
                    d, win, atom, 0, long_length, 0, atom_any(),
                    &raw mut type_, &raw mut format, &raw mut items,
                    &raw mut after, &raw mut data,
                )
            };
            if ok != X_SUCCESS || items == 0 || data.is_null() {
                if !data.is_null() {
                    // SAFETY: `data` is Xlib's allocation from the call above.
                    unsafe { (self.free)(data.cast()) };
                }
                return (ok, type_, format, items, Vec::new());
            }
            let byte_len = items as usize * usize::try_from(format).unwrap_or(0).div_ceil(8).max(1);
            // SAFETY: the returned buffer owns at least `byte_len` readable bytes per Xlib's
            // contract; we copy before freeing.
            let out = unsafe { std::slice::from_raw_parts(data, byte_len) }.to_vec();
            // SAFETY: Xlib owns the buffer; freed exactly once here.
            unsafe { (self.free)(data.cast()) };
            (ok, type_, format, items, out)
        }

        pub(crate) fn intern(&self, d: *mut core::ffi::c_void, name: &[u8]) -> x::Atom {
            let mut name = name.to_vec();
            name.push(0);
            // SAFETY: null-terminated literal atom name; only_if_exists=1 so an absent atom yields
            // None (0) instead of creating one.
            unsafe { (self.intern)(d, name.as_ptr(), 1) }
        }

        pub(crate) fn root_window(&self, d: *mut core::ffi::c_void) -> x::Window {
            // SAFETY: reads the default root window of the display the caller holds.
            unsafe { (self.root)(d) }
        }
    }

    /// `_NET_ACTIVE_WINDOW`, interned per display handle. An atom lookup is a round trip, and the
    /// enumeration asks once per pass.
    fn atom_active_window(d: *mut core::ffi::c_void, x: &X11) -> x::Atom {
        x.intern(d, b"_NET_ACTIVE_WINDOW")
    }

    /// `/proc/<pid>/exe` basename, lowercased — the same string shape the Windows arm produces.
    /// `None` if the process is gone (a stale pid reads as unknown, never a guessed name).
    pub(crate) fn exe_for_pid(pid: u32) -> Option<String> {
        let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let name = link.file_name()?.to_string_lossy().to_lowercase();
        if name.is_empty() { None } else { Some(name) }
    }

    /// Every X window that is a real application window, as desktop windows: mapped, with a name.
    /// XWayland clients are the whole of this list under a Wayland compositor, and the whole desktop
    /// on Xorg — the same truth EWMH has always given an X tool, now shaped like every other
    /// provider's answer.
    pub(crate) fn x11_windows() -> Vec<crate::desktop::Window> {
        x11_window_list()
    }

    /// The X11 arm's focused window, in the same shape.
    pub(crate) fn x11_focused_window() -> Option<crate::desktop::Window> {
        x11_window_list().into_iter().find(|window| window.focused)
    }

    /// One enumeration pass: the atoms interned once, the active window, and what was found.
    struct Search<'a> {
        x: &'a X11,
        pid_atom: x::Atom,
        class_atom: x::Atom,
        active: u64,
        windows: Vec<crate::desktop::Window>,
    }

    impl Search<'_> {
        /// The tree walk. `XQueryTree` hands back a child array the caller must free, so each level is
        /// one short window: root's children, then each of those' children (the WM's reparenting
        /// frames are where a managed client actually lives), and no deeper.
        fn descend(
            &mut self,
            d: *mut core::ffi::c_void,
            parent: x::Window,
            walk: unsafe extern "C" fn(
                *mut core::ffi::c_void,
                x::Window,
                *mut x::Window,
                *mut x::Window,
                *mut *mut x::Window,
                *mut u32,
            ) -> i32,
            depth: u32,
            max_depth: u32,
            max_windows: usize,
        ) {
            if depth > max_depth || self.windows.len() >= max_windows {
                return;
            }
            let mut root_return: x::Window = 0;
            let mut parent_return: x::Window = 0;
            let mut children: *mut x::Window = std::ptr::null_mut();
            let mut count: u32 = 0;
            // SAFETY: the out-params match XQueryTree's documented sizes; `children` comes back as
            // an Xlib-owned array freed right below, or stays null when the call fails.
            let ok = unsafe { walk(d, parent, &raw mut root_return, &raw mut parent_return, &raw mut children, &raw mut count) };
            if ok == 0 || children.is_null() {
                return;
            }
            // SAFETY: `children` points at `count` XIDs owned by Xlib.
            let kids: &[x::Window] = unsafe { std::slice::from_raw_parts(children, count as usize) };
            for &child in kids {
                if self.windows.len() >= max_windows {
                    break;
                }
                self.consider(d, child);
                self.descend(d, child, walk, depth + 1, max_depth, max_windows);
            }
            // SAFETY: freeing the array XQueryTree allocated, once, after the last read above.
            unsafe { (self.x.free)(children.cast()) };
        }

        /// One window's entry, if it is one of ours: viewable and named. An unnamed window is a dock
        /// icon, a menu, a tooltip or a WM artefact, and listing those would bury the real windows in
        /// noise the summon cycle would then walk.
        fn consider(&mut self, d: *mut core::ffi::c_void, win: x::Window) {
            let Some(title) = window_title(self.x, d, win) else { return };
            if title.trim().is_empty() {
                return;
            }
            let attributes = self.x.get_attributes.and_then(|get| {
                let mut attrs = XWindowAttributes::default();
                // SAFETY: `attrs` is ours and the call only fills the struct we handed it.
                unsafe { (get)(d, win, &raw mut attrs) == 0 }.then_some(attrs)
            });
            // IsViewable == 2: unmapped windows and icon windows are not candidates. A window whose
            // attributes cannot be read is kept — an unreadable window is still a window, and the
            // alternative is silently hiding it.
            if attributes.as_ref().is_some_and(|attrs| attrs.map_state != 2) {
                return;
            }
            // Every read from here on can race a window that closes underneath us. The protocol
            // error counter turns that race into a fact we can check instead of a dead process: if
            // anything errored while reading THIS window, it is gone, and a gone window is not
            // listed.
            let mark = X11::error_mark();
            let pid = self.x.card32(d, win, self.pid_atom).unwrap_or_default();
            let app_id = self
                .x
                .property(d, win, self.class_atom)
                .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                // WM_CLASS is `instance NUL class NUL`; the CLASS half is the app's own name, which
                // is the one that matches an exe name rather than the instance.
                .and_then(|class| class.split('\0').nth(1).map(str::to_string))
                .unwrap_or_default();
            // The WM's own view of minimisation, not the map state: a WM iconifies by unmapping, so
            // map state alone cannot tell "minimised" from "on another workspace".
            let minimized = crate::x11_wm::is_minimized(win).unwrap_or(false);
            if X11::errors_since(mark) > 0 {
                return;
            }
            self.windows.push(crate::desktop::Window {
                id: win,
                pid,
                title,
                app_id,
                focused: win == self.active,
                minimized,
                fullscreen: crate::x11_wm::is_fullscreen(win).unwrap_or(false),
                rect: attributes.map(|attrs| {
                    (attrs.x, attrs.y, attrs.x + attrs.width, attrs.y + attrs.height)
                }),
            });
        }
    }

    /// The sweep itself: open, walk, close.
    fn x11_window_list() -> Vec<crate::desktop::Window> {
        /// How deep to walk: root → frame → client is two hops; a menu or a dock icon adds one.
        const MAX_DEPTH: u32 = 3;
        /// A ceiling, so a pathological tree cannot turn a focus query into a long one. 256 windows is
        /// a wall, not a taskbar.
        const MAX_WINDOWS: usize = 256;

        let Some(x) = X11::open() else { return Vec::new() };
        let Some(walk) = x.query_tree else { return Vec::new() };
        // SAFETY: XOpenDisplay(NULL) opens the caller's default display; closed on the same thread at
        // the end of this function.
        let d = unsafe { (x.open)(std::ptr::null()) };
        if d.is_null() {
            return Vec::new();
        }
        let root = x.root_window(d);
        let active_atom = atom_active_window(d, &x);
        let mut search = Search {
            x: &x,
            pid_atom: x.intern(d, b"_NET_WM_PID"),
            class_atom: x.intern(d, b"WM_CLASS"),
            active: u64::from(x.card32(d, root, active_atom).unwrap_or_default()),
            windows: Vec::new(),
        };
        search.descend(d, root, walk, 0, MAX_DEPTH, MAX_WINDOWS);
        let mut windows = std::mem::take(&mut search.windows);
        windows.sort_by_key(|window| window.id);
        // SAFETY: symmetric close of the handle opened above, same thread.
        unsafe { (x.close)(d) };
        windows
    }

    /// A window's title, or `None` when it has none (a dock icon, a menu).
    fn window_title(x: &X11, d: *mut core::ffi::c_void, win: x::Window) -> Option<String> {
        // `_NET_WM_NAME` (UTF-8, what modern apps set) FIRST: XFetchName's Latin-1 WM_NAME
        // shadows it whenever both exist, showing mojibake for any non-Latin-1 title.
        let atom = x.intern(d, b"_NET_WM_NAME");
        let utf8 = x.intern(d, b"UTF8_STRING");
        if let Some(bytes) = x.property_with_type(d, win, atom, utf8) {
            let text = String::from_utf8_lossy(&bytes).to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
        if let Some(fetch) = x.fetch_name {
            let mut name: *mut u8 = std::ptr::null_mut();
            // SAFETY: on success XFetchName allocates a buffer Xlib owns; it is freed below.
            if unsafe { fetch(d, win, &raw mut name) } != 0 && !name.is_null() {
                // SAFETY: Xlib's buffer is NUL-terminated; copy then free exactly once.
                let text = unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_string_lossy().to_string();
                // SAFETY: the allocation came from the call above.
                unsafe { (x.free)(name.cast()) };
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    /// The EWMH active window id — "is an X provider answering at all", one step short of resolving
    /// the window's app. `None` means no display, no compliant WM, or nothing focused.
    pub(crate) fn x11_active_window() -> Option<u64> {
        let x = X11::open()?;
        // SAFETY: XOpenDisplay(NULL) opens the caller's default display; the handle is closed at
        // the end of this function on the same thread that opened it.
        let d = unsafe { (x.open)(std::ptr::null()) };
        if d.is_null() {
            return None;
        }
        let root = unsafe { (x.root)(d) };
        let active_atom = x.intern(d, b"_NET_ACTIVE_WINDOW");
        let answer = if active_atom == 0 {
            None
        } else {
            // `_NET_ACTIVE_WINDOW` is one CARD32 on the ROOT window, read through the one helper every
            // single-value property goes through.
            x.card32(d, root, active_atom).map(u64::from).filter(|window| *window != 0)
        };
        // SAFETY: symmetric close of the handle opened above, same thread.
        unsafe { (x.close)(d) };
        answer
    }

    /// The X11 provider body: resolve the active window, then its pid → exe, falling back to
    /// WM_CLASS's name field when the pid path comes up empty.
    fn x11_active_exe() -> Option<String> {
        let x = X11::open()?;
        // SAFETY: XOpenDisplay(NULL) opens the caller's default display; the handle is closed at
        // the end of this function on the same thread that opened it.
        let d = unsafe { (x.open)(std::ptr::null()) };
        if d.is_null() {
            return None;
        }
        let answer = active_exe_on(&x, d);
        // SAFETY: symmetric close of the handle opened above, same thread.
        unsafe { (x.close)(d) };
        answer
    }

    fn active_exe_on(x: &X11, d: *mut core::ffi::c_void) -> Option<String> {
        let root = unsafe { (x.root)(d) };
        let active_atom = x.intern(d, b"_NET_ACTIVE_WINDOW");
        let pid_atom = x.intern(d, b"_NET_WM_PID");
        let class_atom = x.intern(d, b"WM_CLASS");
        if active_atom == 0 || pid_atom == 0 {
            return None; // no EWMH-compliant WM on this display
        }
        let active = x.property(d, root, active_atom)?;
        let window = u64::from_le_bytes(active[..8.min(active.len())].try_into().ok()?);
        if window == 0 {
            return None; // no window has focus on this display
        }
        if let Some(pid_bytes) = x.property(d, window, pid_atom) {
            let pid = u64::from_le_bytes(pid_bytes[..8.min(pid_bytes.len())].try_into().ok()?) as u32;
            if pid != 0 {
                if let Some(name) = memoized_exe(pid) {
                    return Some(name);
                }
            }
        }
        // No (or unusable) _NET_WM_PID: WM_CLASS's second field is the app name ("instance\0class\0"
        // on the wire — the class, not the per-window instance, is the stable identifier).
        let class = x.property(d, window, class_atom)?;
        let field = class_fields(&class).or_else(|| class.split(|&b| b == 0).next())?;
        let name = String::from_utf8_lossy(field).to_lowercase();
        if name.is_empty() { None } else { Some(name) }
    }

    pub(crate) fn class_fields(class: &[u8]) -> Option<&[u8]> {
        let mut fields = class.split(|&b| b == 0).filter(|f| !f.is_empty());
        fields.nth(1)
    }

    pub(crate) fn memoized_exe(pid: u32) -> Option<String> {
        if let Some((m_pid, name)) = MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            if *m_pid == pid {
                return Some(name.clone());
            }
        }
        let name = exe_for_pid(pid)?;
        // Memoize only a SUCCESSFUL resolve — caching a failure would pin "unknown" for as long
        // as that window kept focus, exactly the Windows arm's reasoning.
        *MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((pid, name.clone()));
        Some(name)
    }
}


#[cfg(test)]
mod tests {
    /// The memo must not change the ANSWER, only the cost. Two back-to-back calls have to agree —
    /// and the second is the one served from the memo, so this is what pins that the fast path
    /// returns the same value the slow path computed rather than something stale or empty.
    #[test]
    fn a_memoized_read_agrees_with_the_fresh_one() {
        // foreground_app() probes the desktop chain (bridge present included): take the
        // seam lock so its pings cannot land in another module's recording transport.
        let _guard = crate::testkit::seam_lock();
        super::forget_foreground_memo();
        let fresh = super::foreground_app();
        let memoized = super::foreground_app();
        assert_eq!(fresh, memoized, "the memo returned a different app than the live query");
    }

    /// Clearing the memo must leave the function working (not stuck on `None`), since a cleared memo
    /// is the state every process starts in.
    #[test]
    fn neuron_is_recognised_by_its_exe() {
        assert!(super::is_neuron("neuron-app.exe"));
        let own = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(super::is_neuron(&own));
        assert!(!super::is_neuron("valorant.exe"));
    }

    #[test]
    fn clearing_the_memo_forces_a_working_re_query() {
        let _guard = crate::testkit::seam_lock();
        let first = super::foreground_app();
        super::forget_foreground_memo();
        let after = super::foreground_app();
        assert_eq!(
            first.is_some(),
            after.is_some(),
            "a cleared memo changed whether the foreground app could be resolved at all"
        );
    }

    /// Linux: the WM_CLASS parser must prefer the class field and never the per-window instance —
    /// the class ("zenity", "firefox") is the stable identifier app rules match against.
    #[cfg(target_os = "linux")]
    #[test]
    fn wm_class_parser_takes_the_class_field() {
        let full = b"instance\0RealClass\0";
        // split-on-NUL: the class field comes back without its terminator
        assert_eq!(super::linux::class_fields(full), Some(b"RealClass".as_slice()));
        // some X clients send only one field; the instance then is all there is
        let single = b"lone\0";
        assert!(super::linux::class_fields(single).is_none());
        // no trailing NUL, no empty
        assert!(super::linux::class_fields(b"").is_none());
        assert!(super::linux::class_fields(b"\0\0").is_none());
    }

    /// Linux: the focus file must read as unknown when it is stale (the shell died without cleaning
    /// up) and as the reported pid + title when it is fresh. Takes the env lock: it repoints
    /// XDG_RUNTIME_DIR for the duration, which pactl-speaking tests also read.
    #[cfg(target_os = "linux")]
    #[test]
    fn focus_file_is_only_trusted_while_fresh() {
        let _g = crate::runroot::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("neuron-focus-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("neuron")).expect("test dir");
        let previous = std::env::var_os("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_RUNTIME_DIR", &dir);
        let result = std::panic::catch_unwind(|| {
            let file = dir.join("neuron/focus.json");
            std::fs::write(&file, r#"{"pid":1234,"title":"hi","at":0}"#).expect("write");
            // backdate the mtime so the freshness gate must reject it
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
            let f = std::fs::File::options().write(true).open(&file).expect("open");
            f.set_modified(old).expect("backdate");
            assert!(super::linux::focus_file_pair().is_none(), "a stale focus file must read as unknown");
            std::fs::write(&file, r#"{"pid":1234,"title":"hi","at":0}"#).expect("write");
            assert_eq!(
                super::linux::focus_file_pair(),
                Some((1234, Some("hi".into()), None))
            );
            // The pid-less shape: the extension names the app id instead, in its OWN slot — merging
            // it into the title slot made `focused_exe` blind (it reads `app_id`) and made context
            // captures report the app id as the title.
            std::fs::write(&file, r#"{"app":"org.gnome.Nautilus","title":"Files","at":0}"#).expect("write");
            assert_eq!(
                super::linux::focus_file_pair(),
                Some((0, Some("Files".into()), Some("org.gnome.Nautilus".into()))),
                "a pid-less window keeps its title AND its app id, in their own slots"
            );
            std::fs::remove_file(&file).expect("remove");
            assert!(super::linux::focus_file_pair().is_none(), "a missing focus file is unknown");
        });
        if let Some(prev) = previous {
            std::env::set_var("XDG_RUNTIME_DIR", prev);
        } else {
            std::env::remove_var("XDG_RUNTIME_DIR");
        }
        std::fs::remove_dir_all(&dir).ok();
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    /// Linux: `/proc/<pid>/exe` resolution works for a pid that exists (ours), reads as unknown for
    /// one that cannot, and the memo must serve the same name twice without re-walking /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn exe_resolution_and_memo_agree() {
        super::linux::forget_memo();
        let pid = std::process::id();
        let name = super::linux::exe_for_pid(pid).expect("our own pid resolves");
        assert!(!name.is_empty() && !name.contains('/'));
        // A reserved pid (0) can never resolve: unknown, never a guess.
        assert!(super::linux::exe_for_pid(0).is_none());
        // The memo serves the resolved name and survives a manual clear in both directions.
        let first = super::linux::memoized_exe(pid).expect("memoized resolve");
        let second = super::linux::memoized_exe(pid).expect("memo hit");
        assert_eq!(first, second);
        super::linux::forget_memo();
        let third = super::linux::memoized_exe(pid).expect("post-clear resolve");
        assert_eq!(third, name);
    }
}
