// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Cross-process HID wire lock backed by POSIX `flock(2)` across Linux, macOS, and BSDs.

use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::DevicePath;

/// Bounded wait for the cross-process flock — mirrors `windows_hid::WIRE_OS_WAIT_MS`.
pub(super) const WIRE_FLOCK_WAIT_MS: u32 = 2000;
/// Poll interval while waiting for `flock(2)` (which has no built-in timeout).
const WIRE_FLOCK_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Deterministic FNV-1a 64-bit hash so every process derives the same lock filename for a path.
pub(super) fn stable_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn lock_dir() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    let euid = unsafe { libc::geteuid() };
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(rt) => PathBuf::from(rt).join("neuron"),
        None => std::env::temp_dir().join(format!("neuron-{euid}")),
    };
    if std::fs::symlink_metadata(&dir).is_err() {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(&dir).ok()?;
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || meta.uid() != euid || (meta.mode() & 0o077) != 0 {
        return None;
    }
    Some(dir)
}

/// The kernel half of [`super::WireLock`] on Unix (Linux, macOS, FreeBSD, OpenBSD):
/// an `flock(2)` on a per-UID `0o700` directory entry named from a stable hash of `DevicePath`.
pub(super) struct OsWireFlock {
    fd: RawFd,
}

impl OsWireFlock {
    pub(super) fn for_path(path: &DevicePath) -> Option<OsWireFlock> {
        use std::os::unix::ffi::OsStrExt as _;
        let hash = stable_hash(path.as_os_str().as_bytes());
        let dir = lock_dir()?;
        Self::open_named(&dir.join(format!("wire-{hash:016x}.lock")))
    }

    /// Create-or-open the lock file with `O_NOFOLLOW | O_CLOEXEC` and mode `0o600`, then verify
    /// via `fstat` that the opened fd is a regular file owned by `euid` with no group/other bits.
    pub(super) fn open_named(file: &Path) -> Option<OsWireFlock> {
        use std::os::unix::ffi::OsStrExt as _;
        let cpath = CString::new(file.as_os_str().as_bytes()).ok()?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            return None;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let euid = unsafe { libc::geteuid() };
        if unsafe { libc::fstat(fd, &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != euid
            || (st.st_mode & 0o077) != 0
        {
            unsafe { libc::close(fd) };
            return None;
        }
        Some(OsWireFlock { fd })
    }

    /// Bounded acquire; `true` = held.
    pub(super) fn acquire(&self) -> bool {
        self.acquire_for(WIRE_FLOCK_WAIT_MS)
    }

    /// Bounded acquire with an explicit wait budget in milliseconds.
    pub(super) fn acquire_for(&self, ms: u32) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms as u64);
        loop {
            let ret = unsafe { libc::flock(self.fd, libc::LOCK_EX | libc::LOCK_NB) };
            if ret == 0 {
                return true;
            }
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if (errno != libc::EWOULDBLOCK && errno != libc::EAGAIN && errno != libc::EINTR)
                || Instant::now() >= deadline
            {
                return false;
            }
            std::thread::sleep(WIRE_FLOCK_POLL_INTERVAL);
        }
    }

    pub(super) fn release(&self) {
        loop {
            if unsafe { libc::flock(self.fd, libc::LOCK_UN) } == 0 {
                return;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return;
            }
        }
    }
}

impl Drop for OsWireFlock {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}
