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
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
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
        let name = path.rsplit(['\\', '/']).next().map(str::to_lowercase)?;
        // Memoize only a SUCCESSFUL resolve. Caching a failure would mean a window we momentarily
        // could not query stayed unknown for as long as it kept focus.
        *FOREGROUND_MEMO.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((key.0, key.1, name.clone()));
        Some(name)
    }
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
pub(crate) use linux::{exe_for_pid, x11_active_window, x11_focused_window, x11_windows};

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

    /// The focused window's pid + title as the shell extension reports them — shared with
    /// `macros::context` (the title half of a context capture). `None` when no live extension.
    pub(crate) fn focus_file_pair() -> Option<(u32, Option<String>)> {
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
        Some((
            doc.get("pid")?.as_u64()? as u32,
            doc.get("title").and_then(serde_json::Value::as_str).map(str::to_string),
        ))
    }

    /// Every X window that is a real application window, as desktop windows: mapped, visible, with
    /// a name. XWayland clients are the whole of this list under a Wayland compositor, and the whole
    /// desktop on Xorg — the same truth EWMH has always given an X tool, now shaped like every other
    /// provider's answer.
    pub(crate) fn x11_windows() -> Vec<crate::desktop::Window> {
        x11_window_list()
    }

    /// The X11 arm's focused window, in the same shape.
    pub(crate) fn x11_focused_window() -> Option<crate::desktop::Window> {
        x11_window_list().into_iter().find(|window| window.focused)
    }

    /// `XEnumWindows` with a callback: the only way to walk a display's windows from C, so the
    /// closure does the filtering and this owns the Xlib state.
    fn x11_window_list() -> Vec<crate::desktop::Window> {
        struct Search {
            x: *const X11,
            pid_atom: x::Atom,
            class_atom: x::Atom,
            active_atom: x::Atom,
            windows: Vec<crate::desktop::Window>,
        }
        extern "C" fn collect(
            d: *mut core::ffi::c_void,
            win: x::Window,
            arg: *mut core::ffi::c_void,
        ) -> i32 {
            // SAFETY: `arg` is the `Search` this call was made with, and the Xlib function
            // signatures are the ones declared above.
            unsafe {
                let search = &mut *arg.cast::<Search>();
                let x = &*search.x;
                if search.windows.len() >= 64 {
                    return 0; // 64 is a wall, not a taskbar
                }
                let Some(title) = window_title(x, d, win) else { return 1 };
                if title.trim().is_empty() {
                    return 1;
                }
                let attributes = x.get_attributes.and_then(|get| {
                    let mut attrs = XWindowAttributes::default();
                    // SAFETY: `attrs` is ours and the call only fills it.
                    (get)(d, win, &raw mut attrs).eq(&0).then_some(attrs)
                });
                // IsViewable == 2: unmapped windows and icon windows are not candidates.
                if attributes.as_ref().is_some_and(|attrs| attrs.map_state != 2) {
                    return 1;
                }
                let pid = x
                    .property(d, win, search.pid_atom)
                    .and_then(|bytes| <[u8; 4]>::try_from(bytes.as_slice()).ok())
                    .map(u32::from_ne_bytes)
                    .unwrap_or_default();
                let app_id = x
                    .property(d, win, search.class_atom)
                    .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
                    .map(|class| class.split('\0').nth(1).unwrap_or(&class).to_string())
                    .unwrap_or_default();
                let active = x.property(d, (x.root)(d), search.active_atom)
                    .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
                    .map(u64::from_ne_bytes)
                    .unwrap_or_default();
                search.windows.push(crate::desktop::Window {
                    id: win,
                    pid,
                    title: title.clone(),
                    app_id,
                    focused: win == active,
                    minimized: false,
                    rect: attributes.map(|attrs| {
                        (attrs.x, attrs.y, attrs.x + attrs.width, attrs.y + attrs.height)
                    }),
                });
                1
            }
        }

        let Some(x) = X11::open() else { return Vec::new() };
        let Some(walk) = x.enum_windows else { return Vec::new() };
        // SAFETY: XOpenDisplay(NULL) opens the caller's default display; closed on the same thread
        // at the end of this function.
        let d = unsafe { (x.open)(std::ptr::null()) };
        if d.is_null() {
            return Vec::new();
        }
        let mut search = Search {
            x: &raw const x,
            pid_atom: x.intern(d, b"_NET_WM_PID"),
            class_atom: x.intern(d, b"WM_CLASS"),
            active_atom: atom_active_window(d, &x),
            windows: Vec::new(),
        };
        // SAFETY: the callback matches XEnumWindows' signature and only reads what `search` owns.
        unsafe { walk(d, collect as *mut core::ffi::c_void, (&raw mut search).cast()) };
        let mut windows = search.windows;
        windows.sort_by_key(|window| window.id);
        // SAFETY: symmetric close of the handle opened above, same thread.
        unsafe { (x.close)(d) };
        windows
    }

    /// A window's title, or `None` when it has none (a dock icon, a menu).
    fn window_title(x: &X11, d: *mut core::ffi::c_void, win: x::Window) -> Option<String> {
        if let Some(fetch) = x.fetch_name {
            let mut name: *mut u8 = std::ptr::null_mut();
            // SAFETY: on success XFetchName allocates a buffer Xlib owns; it is freed below.
            if unsafe { fetch(d, win, &raw mut name) } != 0 && !name.is_null() {
                // SAFETY: Xlib's buffer is NUL-terminated; copy then free exactly once.
                let text = unsafe { std::ffi::CStr::from_ptr(name.cast()) }
                    .to_string_lossy()
                    .to_string();
                // SAFETY: the allocation came from the call above.
                unsafe { (x.free)(name.cast()) };
                return Some(text);
            }
        }
        // `_NET_WM_NAME` is the UTF-8 title modern apps set; XFetchName only speaks Latin-1.
        let atom = x.intern(d, b"_NET_WM_NAME");
        let utf8 = x.intern(d, b"UTF8_STRING");
        x.property_with_type(d, win, atom, utf8)
            .map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    }

    /// `/proc/<pid>/exe` basename, lowercased — the same string shape the Windows arm produces.
    /// `None` if the process is gone (a stale pid reads as unknown, never a guessed name).
    pub(crate) fn exe_for_pid(pid: u32) -> Option<String> {
        let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let name = link.file_name()?.to_string_lossy().to_lowercase();
        if name.is_empty() { None } else { Some(name) }
    }

    // ── the X11/EWMH provider: libX11 dlopen'd, one Display per call ──────────────────────────
    //
    // Why dlopen and not a link dep: a headless daemon box has no X, and the CLI must load there.
    // Why one Display per call: an Xlib Display is thread-bound; opening per call (on the calling
    // thread) needs no XInitThreads and no cached state, and the 1.2 s AppFocus cadence plus
    // per-press context captures make a ~0.3 ms local connect immaterial.
    mod x {
        pub type Atom = u64;
        pub type Window = u64;
    }

    /// One window's map state, the `State*` field of `XWindowAttributes` (Xlib is a 64-bit ABI here:
    /// an XID, then ints; the padding is part of the struct's own layout, so the field is read at
    /// its documented offset rather than guessed from a Rust mirror).
    #[repr(C)]
    #[derive(Default)]
    struct XWindowAttributes {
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

    struct X11 {
        open: unsafe extern "C" fn(*const u8) -> *mut core::ffi::c_void,
        close: unsafe extern "C" fn(*mut core::ffi::c_void) -> i32,
        intern: unsafe extern "C" fn(*mut core::ffi::c_void, *const u8, i32) -> x::Atom,
        root: unsafe extern "C" fn(*mut core::ffi::c_void) -> x::Window,
        enum_windows: Option<
            unsafe extern "C" fn(*mut core::ffi::c_void, *mut core::ffi::c_void, *mut core::ffi::c_void) -> i32,
        >,
        fetch_name: Option<
            unsafe extern "C" fn(*mut core::ffi::c_void, x::Window, *mut *mut u8) -> i32,
        >,
        get_attributes: Option<
            unsafe extern "C" fn(*mut core::ffi::c_void, x::Window, *mut XWindowAttributes) -> i32,
        >,
        get_prop: unsafe extern "C" fn(
            *mut core::ffi::c_void, x::Window, x::Atom, i64, i64, i32, x::Atom,
            *mut x::Atom, *mut i32, *mut u64, *mut u64, *mut *mut u8,
        ) -> i32,
        free: unsafe extern "C" fn(*mut core::ffi::c_void) -> i32,
    }

    impl X11 {
        fn open() -> Option<Self> {
            let mut lib = std::ptr::null_mut();
            for name in [b"libX11.so.6\0".as_ptr(), b"libX11.so\0".as_ptr()] {
                // SAFETY: dlopen with a null-terminated literal name; the handle lives for the
                // process (Xlib is effectively resident once loaded).
                let handle = unsafe { libc::dlopen(name.cast(), libc::RTLD_LAZY) };
                if !handle.is_null() {
                    lib = handle;
                    break;
                }
            }
            if lib.is_null() {
                return None;
            }
            // SAFETY: dlsym with null-terminated literal names; every symbol is checked non-null.
            let sym = |name: &'static [u8]| -> Option<usize> {
                let mut name = name.to_vec();
                name.push(0);
                let ptr = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
                (!ptr.is_null()).then(|| ptr as usize)
            };
            /// Transmute a dlsym'd address to the specific fn-pointer type its field demands —
            /// one helper, instantiated per call site.
            // SAFETY: a dlsym'd void* is a function pointer of exactly the type we asked the
            // X11 headers to define; every fn pointer is one machine word, so copying usize's
            // bytes into it is the address, and the address is known non-null.
            unsafe fn fp<T>(ptr: usize) -> T { std::mem::transmute_copy::<usize, T>(&ptr) }
            Some(Self {
                // SAFETY: each dlsym address is non-null and is the function pointer its field
                // declares — the X11 ABI defines these exact signatures.
                open: unsafe { fp(sym(b"XOpenDisplay")?) },
                close: unsafe { fp(sym(b"XCloseDisplay")?) },
                intern: unsafe { fp(sym(b"XInternAtom")?) },
                root: unsafe { fp(sym(b"XDefaultRootWindow")?) },
                // Optional: the focus path only needs the four above, so a libX11 without these
                // (a stripped server library) still answers focus questions.
                enum_windows: sym(b"XEnumWindows").map(|p| unsafe { fp(p) }),
                fetch_name: sym(b"XFetchName").map(|p| unsafe { fp(p) }),
                get_attributes: sym(b"XGetWindowAttributes").map(|p| unsafe { fp(p) }),
                get_prop: unsafe { fp(sym(b"XGetWindowProperty")?) },
                free: unsafe { fp(sym(b"XFree")?) },
            })
        }

        /// The same read, but only when the property's own type matches — `WM_CLASS` answers as
        /// `STRING`, a UTF-8 title as `UTF8_STRING`, and a caller that wants the UTF-8 one must not
        /// accept a Latin-1 buffer wearing the same atom.
        fn property_with_type(
            &self,
            d: *mut core::ffi::c_void,
            win: x::Window,
            atom: x::Atom,
            want: x::Atom,
        ) -> Option<Vec<u8>> {
            let mut type_ = 0u64;
            let mut format = 0i32;
            let mut items = 0u64;
            let mut after = 0u64;
            let mut data = std::ptr::null_mut();
            // SAFETY: see `property` — the same call, with a type hint instead of AnyPropertyType.
            let ok = unsafe {
                (self.get_prop)(
                    d, win, atom, 0, 64, 0, want,
                    &raw mut type_, &raw mut format, &raw mut items,
                    &raw mut after, &raw mut data,
                )
            };
            if ok == 0 || items == 0 || data.is_null() || type_ != want {
                if !data.is_null() {
                    // SAFETY: `data` is Xlib's own allocation from the call above.
                    unsafe { (self.free)(data.cast()) };
                }
                return None;
            }
            let byte_len = items as usize * usize::try_from(format).ok()?.div_ceil(8).max(1);
            // SAFETY: the returned buffer owns at least `byte_len` readable bytes.
            let out = unsafe { std::slice::from_raw_parts(data, byte_len) }.to_vec();
            // SAFETY: Xlib owns the buffer; freed exactly once here.
            unsafe { (self.free)(data.cast()) };
            Some(out)
        }

        /// Read one window property as raw bytes (format-8) or as one `long` item (formats 32).
        /// `None` = property missing, empty, or of the wrong shape.
        fn property(&self, d: *mut core::ffi::c_void, win: x::Window, atom: x::Atom) -> Option<Vec<u8>> {
            let mut type_ = 0u64;
            let mut format = 0i32;
            let mut items = 0u64;
            let mut after = 0u64;
            let mut data = std::ptr::null_mut();
            // SAFETY: XGetWindowProperty only writes through the six out-pointers below and the
            // returned buffer it owns (freed two lines later); every scalar argument is an XID.
            let ok = unsafe {
                (self.get_prop)(
                    d, win, atom, 0, 64, 0, atom_any(),
                    &raw mut type_, &raw mut format, &raw mut items,
                    &raw mut after, &raw mut data,
                )
            };
            if ok == 0 || items == 0 || data.is_null() {
                if !data.is_null() {
                    // SAFETY: `data` is Xlib's own allocation from the call above.
                    unsafe { (self.free)(data.cast()) };
                }
                return None;
            }
            // Format 32 = one `long` per item on the wire as xlib returns it; format 8 = bytes.
            let byte_len = items as usize * usize::try_from(format).ok()?.div_ceil(8).max(1);
            // SAFETY: the returned buffer owns at least `byte_len` readable bytes per Xlib's
            // contract; we copy before freeing.
            let out = unsafe { std::slice::from_raw_parts(data, byte_len) }.to_vec();
            // SAFETY: Xlib owns the buffer; freeing exactly once here.
            unsafe { (self.free)(data.cast()) };
            Some(out)
        }

        fn intern(&self, d: *mut core::ffi::c_void, name: &[u8]) -> x::Atom {
            let mut name = name.to_vec();
            name.push(0);
            // SAFETY: null-terminated literal atom name; only_if_exists=1 so an absent atom
            // yields None (0) instead of creating one.
            unsafe { (self.intern)(d, name.as_ptr(), 1) }
        }
    }

    /// `XA_ANY`, the "accept any type" sentinel for XGetWindowProperty's req_type.
    fn atom_any() -> x::Atom {
        0
    }

    /// `_NET_ACTIVE_WINDOW`, interned per display handle. An atom lookup is a round trip, and the
    /// enumeration asks once per window.
    fn atom_active_window(d: *mut core::ffi::c_void, x: &X11) -> x::Atom {
        x.intern(d, b"_NET_ACTIVE_WINDOW")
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
            x.property(d, root, active_atom).and_then(|active| {
                let window =
                    u64::from_le_bytes(active[..8.min(active.len())].try_into().ok()?);
                (window != 0).then_some(window)
            })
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

    pub(crate) fn class_fields<'a>(class: &'a [u8]) -> Option<&'a [u8]> {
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
        super::forget_foreground_memo();
        let fresh = super::foreground_app();
        let memoized = super::foreground_app();
        assert_eq!(fresh, memoized, "the memo returned a different app than the live query");
    }

    /// Clearing the memo must leave the function working (not stuck on `None`), since a cleared memo
    /// is the state every process starts in.
    #[test]
    fn clearing_the_memo_forces_a_working_re_query() {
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
            assert_eq!(super::linux::focus_file_pair(), Some((1234, Some("hi".into()))));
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
