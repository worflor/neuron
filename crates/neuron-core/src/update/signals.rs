// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Termination signals as a clean exit. A version on probation must not be rolled back because
//! the session ended (SIGTERM from systemd, SIGHUP from a closing terminal, Ctrl-C) within its
//! first minute; the handler only writes a byte to a pipe and a watcher thread runs the callback.

/// Run `callback` on a thread when the process receives SIGTERM, SIGINT or SIGHUP. Any second one
/// takes the default action, so a stuck callback cannot make the process unkillable. Calling it
/// again is a no-op. Linux only; elsewhere it does nothing.
#[cfg(target_os = "linux")]
pub fn on_termination(callback: fn()) -> std::io::Result<()> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handler(_signal: libc::c_int) {
        // SAFETY: write(2) is async-signal-safe; errno is restored so the interrupted code
        // never sees it change.
        unsafe {
            let errno = libc::__errno_location();
            let saved = *errno;
            let fd = WRITE_FD.load(Ordering::Relaxed);
            if fd >= 0 {
                let byte = 1u8;
                libc::write(fd, std::ptr::addr_of!(byte).cast(), 1);
            }
            *errno = saved;
        }
    }

    static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _init_guard = INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if WRITE_FD.load(Ordering::SeqCst) >= 0 {
        return Ok(());
    }
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes. O_CLOEXEC is set atomically;
    // O_NONBLOCK is set ONLY on the write end (fds[1]) so the signal handler never stalls while
    // the watcher thread blocks cleanly on fds[0].
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(fds[1], libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }
    // SAFETY: fds[0] is a descriptor this function owns; the File takes it over.
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    // SAFETY: fds[1] is ours; held here it closes if the watcher can't start.
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    crate::worker::spawn_named("neuron-signal", move || {
        let mut byte = [0u8; 1];
        if reader.read_exact(&mut byte).is_ok() {
            // every handled signal goes back to its default, so the next one of any kind ends the
            // process instead of landing in a pipe no one reads
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                // SAFETY: restoring the default disposition of a signal this process handled.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
            callback();
        }
    })?;
    WRITE_FD.store(std::os::fd::IntoRawFd::into_raw_fd(writer), Ordering::SeqCst);
    // SAFETY: a zeroed sigaction is a valid starting value; the handler only calls
    // async-signal-safe functions.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESETHAND | libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn on_termination(_callback: fn()) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    static SEEN: AtomicBool = AtomicBool::new(false);

    #[test]
    fn sigterm_runs_the_callback_instead_of_killing_the_process() {
        super::on_termination(|| SEEN.store(true, Ordering::SeqCst)).unwrap();
        // SAFETY: raising a signal this process now handles.
        unsafe { libc::raise(libc::SIGTERM) };
        for _ in 0..100 {
            if SEEN.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the callback never ran");
    }
}
