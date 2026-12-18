// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Process-wide clipboard serialization.
//!
//! The Win32 clipboard is a single PROCESS-WIDE resource with no internal per-thread locking: the
//! pointer `GetClipboardData` hands back is only valid until *any* thread calls `CloseClipboard`.
//! Two of our threads touching it at once (a macro's context probe racing a pocket
//! copy/paste/restore, or two probes in parallel) would race — one thread's `CloseClipboard`
//! frees/moves the block another is still scanning through `GlobalLock`, a use-after-free that
//! surfaces as an access violation or heap corruption. This is exactly the shape that once bit us
//! (see the process-wide lock added to fix a real UAF) — so there is now exactly ONE lock, and
//! EVERY `OpenClipboard`...`CloseClipboard` window in the workspace holds it for the full span.
//! (Cross-process contention is a separate, already-handled concern: a foreign holder just makes
//! `OpenClipboard` fail, which callers treat as "busy" and may retry.)
//!
//! `clipboard_guard()` is the ONLY sanctioned way to enter a clipboard critical section. New code
//! that calls `OpenClipboard` without holding this guard reintroduces the original bug and is
//! caught by `neuron-app`'s `every_clipboard_open_is_serialized` convention sweep.

#[cfg(windows)]
static CLIPBOARD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// The Linux clipboard has no Win32-style single-owner window, but OUR usage has the same race:
// a macro's context probe can run against the same selection a pocket restore is swapping, and
// an xclip read must not observe a half-landed restore. One lock, same discipline.
#[cfg(target_os = "linux")]
static CLIPBOARD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acquire the process-wide clipboard lock. A poisoned lock still yields the guard so a prior
/// panic in an unrelated clipboard user never wedges every later clipboard access (the critical
/// sections this guards are unsafe FFI that itself never panics, so there is no corrupt state to
/// protect against).
#[cfg(any(windows, target_os = "linux"))]
/// Which clipboard provider this session has — `data-control`, `x11`, `none`, or
/// `platform-specific` where Linux's provider chain does not exist. Read-only, and the thing a
/// seam report names.
#[cfg(target_os = "linux")]
#[must_use]
pub fn linux_provider() -> &'static str {
    crate::clipboard_linux::provider_name()
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn linux_provider() -> &'static str {
    "platform-specific"
}

pub fn clipboard_guard() -> std::sync::MutexGuard<'static, ()> {
    CLIPBOARD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A valid owner HWND for clipboard writes. Windows rejects `SetClipboardData` when the
/// clipboard was opened with a null owner; this short-lived hidden system-class window belongs
/// to the calling thread and lives until the clipboard is closed.
#[cfg(windows)]
pub(crate) struct ClipboardOwner(windows_sys::Win32::Foundation::HWND);

#[cfg(windows)]
impl ClipboardOwner {
    pub(crate) fn new() -> Option<Self> {
        use windows_sys::Win32::UI::WindowsAndMessaging::CreateWindowExW;
        const STATIC: &[u16] = &[b'S' as u16, b'T' as u16, b'A' as u16, b'T' as u16, b'I' as u16, b'C' as u16, 0];
        // SAFETY: STATIC is NUL-terminated, the parent is the documented HWND_MESSAGE sentinel,
        // and all other pointers are null because the built-in STATIC class needs no parameters.
        let hwnd = unsafe {
            CreateWindowExW(0, STATIC.as_ptr(), STATIC.as_ptr(), 0, 0, 0, 0, 0,
                -3isize as _, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null())
        };
        (!hwnd.is_null()).then_some(Self(hwnd))
    }

    pub(crate) fn hwnd(&self) -> windows_sys::Win32::Foundation::HWND { self.0 }
}

#[cfg(windows)]
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        // SAFETY: this HWND is created by `new`, remains valid through CloseClipboard, and is
        // destroyed exactly once on the same calling thread.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0); }
    }
}

/// Decode raw `CF_UNICODETEXT` bytes up to the first NUL code unit or `max_units`, without
/// trusting NUL termination or pointer alignment.
pub fn decode_cf_unicodetext_bytes(bytes: &[u8], max_units: Option<usize>) -> String {
    let units = bytes.chunks_exact(2).take(max_units.unwrap_or(usize::MAX))
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .take_while(|&unit| unit != 0);
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// Outcome of a bounded read from the OS `CF_UNICODETEXT` clipboard format.
#[cfg(windows)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardText {
    Text(String),
    Empty,
    Busy,
    TooLarge,
}

/// Read `CF_UNICODETEXT` under [`clipboard_guard`], bounding the `GlobalLock` scan with `GlobalSize`.
#[cfg(windows)]
pub fn read_unicodetext(
    retries: usize,
    max_bytes: Option<usize>,
    max_units: Option<usize>,
) -> ClipboardText {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;

    let _guard = clipboard_guard();
    // SAFETY: `clipboard_guard` serializes OpenClipboard..CloseClipboard process-wide, and
    // `GlobalSize` bounds the locked clipboard allocation before reading any bytes.
    unsafe {
        let mut opened = false;
        for attempt in 0..=retries {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            if attempt < retries {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        if !opened {
            return ClipboardText::Busy;
        }
        let h = GetClipboardData(CF_UNICODETEXT);
        let out = if h.is_null() {
            ClipboardText::Empty
        } else {
            let p = GlobalLock(h.cast());
            if p.is_null() {
                ClipboardText::Empty
            } else {
                let size = GlobalSize(h.cast());
                let out = if size > isize::MAX as usize || max_bytes.is_some_and(|max| size > max) {
                    ClipboardText::TooLarge
                } else if size < 2 {
                    ClipboardText::Text(String::new())
                } else {
                    let bytes = std::slice::from_raw_parts(p.cast::<u8>(), size);
                    ClipboardText::Text(decode_cf_unicodetext_bytes(bytes, max_units))
                };
                GlobalUnlock(h.cast());
                out
            }
        };
        CloseClipboard();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::decode_cf_unicodetext_bytes;

    #[test]
    fn decode_stops_at_nul_ignores_trailing_and_handles_unterminated_and_odd_bytes() {
        let with_nul = [b'h', 0, b'i', 0, 0, 0, b'x', 0, b'y', 0];
        assert_eq!(decode_cf_unicodetext_bytes(&with_nul, None), "hi");

        let unterminated = [b'a', 0, b'b', 0, b'c', 0];
        assert_eq!(decode_cf_unicodetext_bytes(&unterminated, None), "abc");

        let odd = [b'a', 0, b'b', 0, 0xFF];
        assert_eq!(decode_cf_unicodetext_bytes(&odd, None), "ab");

        assert_eq!(decode_cf_unicodetext_bytes(&unterminated, Some(2)), "ab");
    }
}
