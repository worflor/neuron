// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The macro Context API — the world a macro reacts to.
//!
//! A context-aware macro asks "where am I?" before it acts: which app is focused, what's the
//! window title, what folder is Explorer showing, what's on the clipboard, and which window had
//! focus *before* this macro fired (so it can restore it after a
//! sub-second in-game action). This struct is the `ctx` the `neuron-macro` prelude exposes.
//!
//! The fields are a SNAPSHOT (captured once when a trigger fires) so a macro sees a consistent
//! world. The `capture()` constructor reads the live OS state.
//!
//! Windows captures use `GetForegroundWindow`/`GetWindowTextW` for the title, read-only clipboard
//! access, and a best-effort Explorer path. Live selection is deliberately unavailable: probing
//! it by sending Copy would change the user's clipboard. Synthetic contexts may supply selection.
//! On Linux the probes read the desktop chain (focused window id/title, /proc cwd for
//! terminal/file-manager windows) and the X11/Wayland clipboard; elsewhere they return `None`.

/// An opaque OS window handle, captured so focus can be restored later. Stored as a pointer-
//  sized integer to stay `Copy`/serde-free and platform-neutral at this layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowHandle(pub isize);

impl WindowHandle {
    /// Is this a real (non-null) handle?
    #[must_use]
    pub fn is_some(&self) -> bool {
        self.0 != 0
    }
}

/// A captured snapshot of the environment a macro runs against.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// Foreground executable name, lowercased (e.g. "explorer.exe"). `None` if unknown.
    pub app: Option<String>,
    /// Foreground window title text. `None` if unknown.
    pub window_title: Option<String>,
    /// The working directory / Explorer path the foreground window represents (a shell folder
    /// for Explorer, the cwd for a terminal). `None` if not resolvable.
    pub cwd: Option<std::path::PathBuf>,
    /// Current clipboard text (Unicode). `None` if empty / non-text.
    pub clipboard: Option<String>,
    /// Selected text supplied by a synthetic context. Live capture leaves this `None` because
    /// obtaining it through Copy would change the user's clipboard.
    pub selection: Option<String>,
    /// The window that had focus when the trigger fired — restore it after the macro
    /// (`restore_foreground`). Default = null handle.
    pub prev_window: WindowHandle,
}

impl Context {
    /// Capture the live OS environment into a snapshot. On Windows this queries
    /// `GetForegroundWindow` (handle + title), the clipboard (`CF_UNICODETEXT`), and the
    /// Explorer shell-folder path; every probe is read-only and falls back to `None` rather
    /// than failing, so `capture()` always yields a valid context.
    ///
    /// Each probe runs exactly ONCE and the results are threaded into whatever else needs them.
    /// That is not tidiness — it is measured: this runs on the dispatch thread, which services no
    /// other input while it does, and the naive version called `foreground_app` (an `OpenProcess` +
    /// `QueryFullProcessImageNameW` round trip) and `foreground_window_title` twice each, because
    /// `explorer_path` re-derived both for itself. `latency::CTX_CAPTURE` is what shows the
    /// difference; `latency::CTX_CLIPBOARD` is what proved the clipboard was NOT the expensive part
    /// (~78µs of ~734µs), which is what pointed here instead.
    #[must_use]
    pub fn capture() -> Self {
        let prev_window = foreground_window();
        let app = foreground_app();
        let window_title = foreground_window_title();
        Context {
            cwd: explorer_path(app.as_deref(), window_title.as_deref()),
            clipboard: clipboard_text(),
            selection: None,
            app,
            window_title,
            prev_window,
        }
    }

    /// Build a Context directly from explicit fields. Used by the dry-run interpreter and the
    /// verify-gate fuzzer to feed a macro adversarial / synthetic worlds without touching the OS.
    #[must_use]
    pub fn synthetic(
        app: Option<String>,
        window_title: Option<String>,
        cwd: Option<std::path::PathBuf>,
        clipboard: Option<String>,
        selection: Option<String>,
    ) -> Self {
        Context {
            app,
            window_title,
            cwd,
            clipboard,
            selection,
            prev_window: WindowHandle::default(),
        }
    }

    // --- prelude accessors (the `ctx.*()` surface macros call) ---------------------------

    /// Foreground app exe name (lowercased).
    #[must_use]
    pub fn app(&self) -> Option<&str> {
        self.app.as_deref()
    }
    /// Foreground window title.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.window_title.as_deref()
    }
    /// The Explorer/terminal path of the foreground window.
    #[must_use]
    pub fn cwd(&self) -> Option<&std::path::Path> {
        self.cwd.as_deref()
    }
    /// Clipboard text.
    #[must_use]
    pub fn clipboard(&self) -> Option<&str> {
        self.clipboard.as_deref()
    }
    /// Selected text.
    #[must_use]
    pub fn selection(&self) -> Option<&str> {
        self.selection.as_deref()
    }
    /// The window that had focus before the macro fired.
    #[must_use]
    pub fn prev_window(&self) -> WindowHandle {
        self.prev_window
    }

    /// Restore focus to the window that was foreground when the trigger fired — the last act of
    /// a quick in-game macro ("focus Discord, type, Alt-Tab back"). Returns `true` if the call
    /// succeeded. No-op (returns `false`) on a null handle.
    #[must_use]
    pub fn restore_foreground(&self) -> bool {
        restore_foreground(self.prev_window)
    }
}

// --- OS probes ----------------------------------------------------------------------------
//
// Each returns the typed `Option` the corresponding field needs. Read-only OS queries; every
// one degrades to `None`/`false` on failure so `capture()`/`restore_foreground()` never panic.

/// Foreground executable name — delegates to the existing, working implementation.
fn foreground_app() -> Option<String> {
    crate::app::foreground_app()
}

#[cfg(windows)]
fn foreground_window_title() -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        // 512 wide chars is ample for any title bar; GetWindowTextW truncates+terminates.
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

#[cfg(windows)]
fn explorer_path(app: Option<&str>, title: Option<&str>) -> Option<std::path::PathBuf> {
    // Best-effort: an Explorer window's title is the folder *name* (or, with "show full path in
    // title bar" enabled, the full path). We only return a path when the title resolves to an
    // existing directory — anything ambiguous degrades to None (the COM IShellWindows walk is the
    // full solution; this guarded heuristic avoids a flaky COM dependency in the hot path).
    //
    // `app` and `title` are PASSED IN, not re-probed: the caller already has both, and re-deriving
    // them here meant every context capture paid for two extra `OpenProcess`/image-name round trips
    // (see `Context::capture`'s note).
    if app? != "explorer.exe" {
        return None;
    }
    let p = std::path::PathBuf::from(title?.trim());
    // `is_dir` is a filesystem stat, so it is reached only after the cheap checks have already
    // established this is an Explorer window with an absolute-looking title.
    if p.is_absolute() && p.is_dir() {
        Some(p)
    } else {
        None
    }
}

#[cfg(windows)]
fn clipboard_text() -> Option<String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    // CF_UNICODETEXT = 13.
    const CF_UNICODETEXT: u32 = 13;
    // Measured separately from the rest of `capture` (see `latency::CTX_CLIPBOARD`): this is the only
    // part that waits on a resource other processes contend for, so it is the only part whose cost is
    // not ours to simply make smaller.
    let _t = crate::latency::start(&crate::latency::CTX_CLIPBOARD);
    // Serialize this process's clipboard window against every other clipboard user — see
    // `crate::clipboard` for why there is exactly one process-wide lock.
    let _guard = crate::clipboard::clipboard_guard();
    unsafe {
        // OpenClipboard(NULL) associates with the current task; can fail if another process holds
        // it — degrade to None rather than block.
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let h: HANDLE = GetClipboardData(CF_UNICODETEXT);
        if h.is_null() {
            CloseClipboard();
            return None;
        }
        let ptr = GlobalLock(h) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return None;
        }
        // The block is a NUL-terminated UTF-16 string; find its length (cap to stay bounded).
        let mut len = 0usize;
        while len < 1 << 20 && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let s = String::from_utf16_lossy(slice);
        GlobalUnlock(h);
        CloseClipboard();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

#[cfg(windows)]
fn foreground_window() -> WindowHandle {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe { WindowHandle(GetForegroundWindow() as isize) }
}

#[cfg(windows)]
fn restore_foreground(h: WindowHandle) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
    if !h.is_some() {
        return false;
    }
    unsafe { SetForegroundWindow(h.0 as _) != 0 }
}

// --- non-Windows stubs ---------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn foreground_window_title() -> Option<String> {
    // The desktop chain's focused window carries a title on sway/i3/Hyprland/X11; the shell
    // extension's focus file is the GNOME-Wayland fallback (the one place a native Wayland
    // window's title is visible to us). Desktop first: it is the same probe `capture` uses
    // for the handle, so title and handle name the SAME window.
    crate::desktop::focused_window()
        .and_then(|window| (!window.title.is_empty()).then_some(window.title))
        .or_else(|| crate::app::linux_focus_file_pair().and_then(|(_, title, _)| title))
}
#[cfg(not(any(windows, target_os = "linux")))]
fn foreground_window_title() -> Option<String> {
    None
}
#[cfg(target_os = "linux")]
fn explorer_path(app: Option<&str>, title: Option<&str>) -> Option<std::path::PathBuf> {
    // The Linux twin of the Explorer-title heuristic, with the same guard discipline: the
    // WINDOW's process cwd (/proc/<pid>/cwd) is only meaningful for a terminal or file
    // manager — a browser's launch directory is not "the folder". The window owning this
    // title names the process; gate on its app_id (or the passed app) being one of those.
    let title = title?;
    let window = crate::desktop::windows().into_iter().find(|w| w.title == title)?;
    const CWD_APPS: &[&str] = &[
        "kitty", "alacritty", "wezterm", "ghostty", "gnome-terminal", "konsole", "foot",
        "xterm", "st", "nautilus", "dolphin", "thunar", "pcmanfm", "nemo", "caja",
    ];
    let app_id = app.unwrap_or(&window.app_id).to_ascii_lowercase();
    // Short names match by token only ("st" must not admit Steam or System Settings);
    // longer names substring-match so `gnome-terminal-server` finds "gnome-terminal".
    let tokens: Vec<&str> = app_id.split(['.', '-', '_']).collect();
    // Dotted Wayland app ids (`org.gnome.Terminal`) normalize to hyphenated form first,
    // so the long-name substring rule finds "gnome-terminal" there too.
    let dashed = app_id.replace('.', "-");
    let known_match = |known: &&str| {
        app_id == *known
            || tokens.iter().any(|token| token == known)
            || (known.len() > 2 && (app_id.contains(known) || dashed.contains(known)))
    };
    if !CWD_APPS.iter().any(known_match) {
        return None;
    }
    let cwd = std::fs::read_link(format!("/proc/{}/cwd", window.pid)).ok()?;
    cwd.is_dir().then_some(cwd)
}
#[cfg(not(any(windows, target_os = "linux")))]
fn explorer_path(_app: Option<&str>, _title: Option<&str>) -> Option<std::path::PathBuf> {
    None
}
#[cfg(target_os = "linux")]
fn clipboard_text() -> Option<String> {
    crate::clipboard_linux::read_text()
}
#[cfg(not(any(windows, target_os = "linux")))]
fn clipboard_text() -> Option<String> {
    None
}
#[cfg(target_os = "linux")]
fn foreground_window() -> WindowHandle {
    // The desktop's own window id for the focused window — the same opaque number the act
    // arms take back for activation, so a later restore can find it again. Prefer the
    // enumerated list's focused entry (real ids on sway/i3/Hyprland/X11) over
    // `focused_window()`'s FILE stub (id 0), so restore works in mixed sessions too.
    crate::desktop::windows()
        .into_iter()
        .find(|window| window.focused)
        .map(|window| WindowHandle(window.id as isize))
        .unwrap_or_else(|| {
            crate::desktop::focused_window()
                .map(|window| WindowHandle(window.id as isize))
                .unwrap_or_default()
        })
}
#[cfg(target_os = "linux")]
fn restore_foreground(handle: WindowHandle) -> bool {
    if !handle.is_some() {
        return false;
    }
    let Some(window) = crate::desktop::windows()
        .into_iter()
        .find(|w| w.id == handle.0 as u64)
    else {
        return false;
    };
    crate::desktop_act::activate(&window).is_ok()
}
#[cfg(not(any(windows, target_os = "linux")))]
fn foreground_window() -> WindowHandle {
    WindowHandle::default()
}
#[cfg(not(any(windows, target_os = "linux")))]
fn restore_foreground(_h: WindowHandle) -> bool {
    false
}

/// Focus an exact window title for the BOUND macro broker. Host-side arm enforcement means Python
/// cannot bypass SAFE mode by reaching a lower-level helper.
pub(crate) fn focus_title(title: &str) -> String {
    if !crate::action::input_armed() {
        return "[disarmed]".into();
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow};
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = unsafe { FindWindowW(std::ptr::null(), wide.as_ptr()) };
        // Failures are bracketed: the macro host treats a `[`-prefixed reply as "not done".
        if hwnd.is_null() {
            return format!("[no window titled {title:?}]");
        }
        if unsafe { SetForegroundWindow(hwnd) } != 0 {
            "ok".into()
        } else {
            "[focus refused]".into()
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Same contract as the Windows arm: find by exact title, focus verified by the desktop.
        let Some(window) = crate::desktop::windows().into_iter().find(|w| w.title == title) else {
            let _ = title;
            return format!("[no window titled {title:?}]");
        };
        match crate::desktop_act::activate(&window) {
            Ok(()) => "ok".into(),
            Err(_) => "[focus refused]".into(),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = title;
        "[unsupported]".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_context_is_valid() {
        let c = Context::default();
        assert!(c.app().is_none());
        assert!(c.clipboard().is_none());
        assert!(!c.prev_window().is_some());
    }

    #[test]
    fn capture_does_not_panic() {
        // capture() probes the desktop chain (bridge present among them): take the seam
        // lock so its pings cannot land in another module's recording transport.
        let _guard = crate::testkit::seam_lock();
        // Every probe is a read-only OS query that degrades to None — capture must always succeed.
        let _ = Context::capture();
    }

    #[test]
    fn synthetic_round_trips_fields() {
        let c = Context::synthetic(
            Some("discord.exe".into()),
            Some("general — server".into()),
            Some(std::path::PathBuf::from("C:/tmp")),
            Some("clip".into()),
            Some("sel".into()),
        );
        assert_eq!(c.app(), Some("discord.exe"));
        assert_eq!(c.title(), Some("general — server"));
        assert_eq!(c.cwd(), Some(std::path::Path::new("C:/tmp")));
        assert_eq!(c.clipboard(), Some("clip"));
        assert_eq!(c.selection(), Some("sel"));
        // synthetic worlds carry a null prev_window (no real focus to restore).
        assert!(!c.prev_window().is_some());
    }

    #[test]
    fn restore_on_null_handle_is_false() {
        let c = Context::default();
        assert!(!c.restore_foreground());
    }
}
