// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

//! Graceful local shutdown for installers and updaters.

#[cfg(windows)]
mod platform {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
    };

    const NAME: &str = r"Local\WofloLabs.Neuron.Shutdown";

    fn wide_name() -> Vec<u16> {
        std::ffi::OsStr::new(NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct Listener(HANDLE);

    impl Listener {
        pub fn new() -> Result<Self, std::io::Error> {
            let name = wide_name();
            // SAFETY: null security attributes request the caller's default DACL; name is live,
            // NUL-terminated UTF-16. An auto-reset event wakes exactly one resident instance.
            let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
            if handle.is_null() {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(Self(handle))
            }
        }

        pub fn requested(&self) -> bool {
            // SAFETY: self owns a live event handle for the process lifetime.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // SAFETY: this closes the handle created by Listener::new exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn signal_existing() -> bool {
        let name = wide_name();
        // SAFETY: name is live, NUL-terminated UTF-16. The handle is closed below.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: handle was opened with EVENT_MODIFY_STATE and remains live for both calls.
        let signaled = unsafe { SetEvent(handle) != 0 };
        unsafe { CloseHandle(handle) };
        signaled
    }
}

#[cfg(windows)]
pub use platform::{signal_existing, Listener};

// ── Linux: a datagram socket in the runtime dir ───────────────────────────────────────────────
//
// The named-event twin: one socket per user, bound at startup; `signal_existing` sends one
// datagram; `requested` drains whatever arrived. Datagram (not stream) so there is no
// connection state to manage, and a stale socket file from a crashed instance is detected and
// unlinked — the Windows event object's auto-cleanup, hand-rolled.
#[cfg(target_os = "linux")]
mod platform {
    use std::os::unix::net::UnixDatagram;
    use std::path::PathBuf;

    fn socket_path() -> Option<PathBuf> {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| PathBuf::from(dir).join("neuron/shutdown.sock"))
    }

    pub struct Listener(Option<UnixDatagram>);

    impl Listener {
        pub fn new() -> Self {
            let Some(path) = socket_path() else {
                return Self(None);
            };
            let _ = std::fs::create_dir_all(path.parent().expect("socket path has a parent"));
            // A crashed predecessor leaves the file behind. Probe it first: a failed send means
            // nobody is listening — safe to unlink and rebind.
            let stale = path.exists() && UnixDatagram::unbound()
                .and_then(|s| {
                    let _ = s.connect(&path);
                    Ok(s)
                })
                .and_then(|s| s.send(b"ping"))
                .is_err();
            if stale {
                let _ = std::fs::remove_file(&path);
            }
            let socket = UnixDatagram::bind(&path).ok();
            // NON-BLOCKING is load-bearing: `requested()` polls from the UI thread, exactly like
            // the Windows arm's zero-timeout WaitForSingleObject. A blocking recv_from here would
            // park the whole UI until someone asked the app to quit.
            if let Some(socket) = socket.as_ref() {
                if socket.set_nonblocking(true).is_err() {
                    return Self(None);
                }
            }
            Self(socket)
        }

        pub fn requested(&self) -> bool {
            let Some(socket) = self.0.as_ref() else { return false };
            let mut buf = [0u8; 16];
            // Drain everything pending so a grouped shutdown leaves no datagram for the next poll;
            // a WouldBlock (the common case) simply means "not requested".
            let mut requested = false;
            while let Ok((_, _)) = socket.recv_from(&mut buf) {
                requested = true;
            }
            requested
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // Only remove the socket file THIS listener bound — a failed bind means another
            // resident instance owns it, and unlinking its endpoint would break `--shutdown-existing`.
            if self.0.take().is_some() {
                if let Some(path) = socket_path() {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    pub fn signal_existing() -> bool {
        let Some(path) = socket_path() else { return false };
        UnixDatagram::unbound()
            .and_then(|s| s.send_to(b"shutdown", &path))
            .map(|_| true)
            .unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
pub use platform::{signal_existing, Listener};

#[cfg(not(any(windows, target_os = "linux")))]
pub struct Listener;

#[cfg(not(any(windows, target_os = "linux")))]
impl Listener {
    pub fn new() -> Self {
        Self
    }
    pub fn requested(&self) -> bool {
        false
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn signal_existing() -> bool {
    false
}
