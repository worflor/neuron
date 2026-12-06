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
    use std::path::{Path, PathBuf};

    fn socket_path() -> Option<PathBuf> {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| PathBuf::from(dir).join("neuron/shutdown.sock"))
    }

    /// Is a RESIDENT instance answering on the session endpoint?
    ///
    /// The startup-side liveness question. `answers_ping` is the mechanism; this names the question.
    pub fn resident_answers() -> bool {
        socket_path()
            .is_some_and(|path| path.exists() && answers_ping(&path))
    }

    /// What a datagram says. The wire is a message, not a signal: the listener used to treat ANY datagram
    /// as a shutdown request while its own liveness probe SENT a datagram — so starting a second
    /// `neuron-app` made the first one quit within a tick, and the second instance silently owned no
    /// listener at all.
    const REQUEST_SHUTDOWN: &[u8] = b"shutdown";
    /// The probe's own message, which the listener answers and never acts on.
    const PING: &[u8] = b"ping";
    const PONG: &[u8] = b"pong";

    /// A socket path for the liveness probe and the protocol test, in a temp directory of this process's
    /// own.
    ///
    /// Not the run root: that directory is shared state the suite resets on purpose (the persistence
    /// audits pin and clear it), so a socket living there can be deleted out from under a live test — which
    /// is exactly what happened, and looked for all the world like a protocol bug. Not the session's runtime
    /// dir either: a probe against the real endpoint would be read by the running app, which is the bug
    /// being fixed.
    fn scratch(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("neuron-shutdown-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::create_dir_all(&dir);
        // Unique per call: `bind` fails on a path that exists, and two probes would otherwise collide on
        // the first one's leftover file — which is a probe that always says "nobody is home", i.e. a second
        // instance stealing a live socket.
        dir.join(format!("{name}.sock"))
    }

    /// Is this datagram a shutdown request, or something else — the probe's ping, or a message from a
    /// version of the CLI that knows something we do not?
    ///
    /// Pure, because the answer decides whether a running application exits, and the whole of it is one
    /// comparison. An unrecognised message is NOT a request: a listener that quits on anything it does not
    /// understand is a listener that quits on a future version's new message.
    fn is_request(payload: &[u8]) -> bool {
        payload == REQUEST_SHUTDOWN
    }

    /// The datagram channel, bound to a path.
    ///
    /// The path is an argument rather than read from the environment, because what has to be right here is
    /// the PROTOCOL — who answers what, and which word makes a running application exit — and a protocol
    /// reachable only through `$XDG_RUNTIME_DIR` can be tested only by mutating a process-global
    /// environment while other tests run. Production binds the session path; a test binds a file in a temp
    /// directory and gets the same code.
    ///
    /// # A reader thread, not a poll from the UI
    ///
    /// The listener used to be drained by the UI thread's tick, which made a liveness probe's answer depend
    /// on that tick: a second instance sent a ping and waited, while the running app only noticed the
    /// datagram on its next tick — so the probe timed out, concluded nobody was home, unlinked a LIVE
    /// socket and bound its own. A channel whose answer depends on somebody else's schedule is not a probe.
    /// One thread of its own reads the socket here, which also takes the wait off the UI thread.
    pub struct Channel {
        /// Kept only so the endpoint can be unlinked on drop; the reader thread owns the real handle.
        path: Option<PathBuf>,
        /// Set by the reader when a shutdown request arrives, cleared by whoever acts on it.
        asked: std::sync::Arc<std::sync::atomic::AtomicBool>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    /// How long the reader waits for a datagram before looking at its stop flag. Short enough that
    /// dropping the channel ends the thread promptly, long enough to be idle almost all the time.
    const READ_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

    impl Channel {
        /// Bind at `path`, taking over from a crashed predecessor if nothing answers there.
        pub fn bind(path: &Path) -> Self {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // A crashed predecessor leaves the file behind, so ASK whether anyone is listening rather than
            // assuming. The probe waits for an answer instead of inferring liveness from a send that cannot
            // fail — a datagram to a live socket is accepted by the kernel whether or not anybody reads it,
            // which is how the old probe reported "someone is home" about a socket nobody was bound to, and
            // told the instance that WAS home to quit.
            if path.exists() && !answers_ping(path) {
                let _ = std::fs::remove_file(path);
            }
            let Ok(bound) = UnixDatagram::bind(path) else { return Self::dead() };
            // The reader gets its own handle: `recv` on this socket is what blocks, and it must not be the
            // UI thread that blocks.
            let Ok(reader) = bound.try_clone() else { return Self::dead() };
            let _ = reader.set_read_timeout(Some(READ_WAIT));
            let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (thread_asked, thread_stop) = (asked.clone(), stop.clone());
            let started = neuron::worker::spawn_named("neuron-shutdown", move || {
                let mut buf = [0u8; 64];
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // A timeout is the idle case, not an error: it is what this thread wakes up on.
                    let Ok((read, from)) = reader.recv_from(&mut buf) else { continue };
                    if is_request(&buf[..read]) {
                        thread_asked.store(true, std::sync::atomic::Ordering::Release);
                    } else if &buf[..read] == PING {
                        // Only a sender with a path of its own can be replied to; a probe that wanted an
                        // answer was written knowing that.
                        if let Some(reply_to) = from.as_pathname() {
                            let _ = reader.send_to(PONG, reply_to);
                        }
                    }
                }
            });
            if started.is_err() {
                // No thread, no channel: an endpoint nothing reads is worse than none, because a second
                // instance would take it over.
                eprintln!("neuron-app: no thread for the shutdown listener; --shutdown-existing will not work");
                return Self::dead();
            }
            Self {
                path: Some(path.to_path_buf()),
                asked,
                stop,
            }
        }

        /// A channel with no endpoint, which answers every question the only honest way.
        fn dead() -> Self {
            Self {
                path: None,
                asked: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            }
        }

        /// Is an endpoint bound at all? What "another instance owns it" means on this platform.
        pub fn is_bound(&self) -> bool {
            self.path.is_some()
        }

        /// Has somebody asked this app to quit? Consumes the request, so the next poll does not re-quit on
        /// the same datagram.
        pub fn request(&self) -> bool {
            self.asked.swap(false, std::sync::atomic::Ordering::AcqRel)
        }
    }

    impl Drop for Channel {
        fn drop(&mut self) {
            // Only remove the socket file THIS channel bound: a failed bind means another resident instance
            // owns it, and unlinking its endpoint would break `--shutdown-existing`.
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(path) = self.path.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// Is a listener alive on `path`? Sends a ping and waits, bounded, for the pong only a listener can
    /// send — which is the difference between "someone is bound" and "the file exists", and those are
    /// different facts after a crash.
    fn answers_ping(path: &Path) -> bool {
        // Bound, because that is what gives this socket an address for the reply to come back to, and
        // connected, because on a connected socket the kernel discards anything not from the peer: a reply
        // from whoever took the path over since must not be read as this listener's own answer.
        let Ok(socket) = UnixDatagram::bind(scratch("probe").as_path()) else { return false };
        if socket.connect(path).is_err() {
            return false;
        }
        // Generous, because this decides whether a running application keeps its endpoint. The reader
        // wakes every [`READ_WAIT`] (200 ms) to check its stop flag, so the answer is normally immediate —
        // but this runs while the app is starting, when the machine is busiest, and a probe that gives up
        // too early concludes "nobody is home" and steals a live socket. Waiting longer costs a slow start
        // on the rare broken case; giving up early costs a duplicate instance.
        let _ = socket.set_read_timeout(Some(std::time::Duration::from_millis(1500)));
        if socket.send(PING).is_err() {
            return false;
        }
        let mut buf = [0u8; 16];
        matches!(socket.recv(&mut buf), Ok(read) if &buf[..read] == PONG)
    }

    /// The application-wide listener: the channel at the session's path, or nothing when there is no
    /// session path to bind.
    pub struct Listener(Option<Channel>);

    impl Listener {
        pub fn new() -> Self {
            match socket_path() {
                Some(path) => Self(Some(Channel::bind(&path))),
                None => Self(None),
            }
        }

        pub fn requested(&self) -> bool {
            self.0.as_ref().is_some_and(Channel::request)
        }

        /// Is an endpoint bound? The Windows arm reports a failed bind to the user; this is its Linux
        /// equivalent, so "this instance owns no listener" is said out loud instead of inferred from a
        /// silence.
        pub fn is_bound(&self) -> bool {
            self.0.as_ref().is_some_and(Channel::is_bound)
        }
    }

    pub fn signal_existing() -> bool {
        socket_path().is_some_and(|path| send_request(&path))
    }

    fn send_request(path: &Path) -> bool {
        UnixDatagram::unbound()
            .and_then(|socket| socket.send_to(REQUEST_SHUTDOWN, path))
            .is_ok_and(|sent| sent == REQUEST_SHUTDOWN.len())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The bug this module exists for: the liveness probe used to send a datagram the listener read as
        /// a shutdown request, so starting a second `neuron-app` made the first one quit — and the second
        /// instance then owned nothing at all. The three cases are the whole protocol.
        #[test]
        fn a_probe_never_quits_the_running_app_and_a_request_always_does() {
            let path = scratch("protocol");
            let channel = Channel::bind(&path);

            // Nobody has said anything: not a shutdown.
            assert!(!channel.request(), "an idle listener is not a shutdown request");
            assert!(channel.is_bound(), "and it holds an endpoint");

            // A probe arrives — this is what a second instance does before binding. It must be ANSWERED,
            // not obeyed, and the running app must still be running.
            // Bound, not unbound: a socket with no address of its own cannot be replied to, and the
            // reply is the whole of what makes this a probe rather than a lucky guess.
            let probe = UnixDatagram::bind(scratch("probe-end").as_path()).expect("probe socket");
            assert!(probe.send_to(PING, &path).is_ok(), "the probe reaches the listener");
            // The listener only drains when polled, so the pong comes with the poll.
            assert!(!channel.request(), "a ping must not read as a shutdown request");
            let _ = probe.set_read_timeout(Some(std::time::Duration::from_millis(300)));
            let mut buf = [0u8; 8];
            assert!(
                matches!(probe.recv(&mut buf), Ok(read) if &buf[..read] == PONG),
                "and the listener must answer, or a second instance cannot tell it is home"
            );

            // A request arrives: now, and only now, the app is told to quit. The reader is a thread of its
            // own, so the flag is set when THAT thread gets round to it — the wait is bounded and short,
            // because a channel that takes a second to answer a request is its own kind of bug.
            assert!(send_request(&path), "the request is delivered");
            let acted = (0..200).any(|_| {
                if channel.request() {
                    true
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    false
                }
            });
            assert!(acted, "a shutdown request is acted on");

            // And it is consumed, so the next poll does not re-quit on the same datagram.
            assert!(!channel.request(), "the request is consumed, not remembered");

            // An unknown message is not a request either: a listener that quits on anything it does not
            // understand quits on the next version's new message.
            let stranger = UnixDatagram::unbound().expect("stranger");
            assert!(stranger.send_to(b"restart", &path).is_ok());
            assert!(!channel.request(), "an unknown datagram is not a shutdown request");
        }

        /// The stale-socket question is "is anyone home", and only an answer settles it. A crashed
        /// predecessor's file must be taken over; a LIVE instance's file must be left alone, or the
        /// second instance silently takes the endpoint away from the first.
        #[test]
        fn a_crashed_socket_is_taken_over_and_a_live_one_is_not() {
            let path = scratch("takeover");
            let first = Channel::bind(&path);
            assert!(answers_ping(&path), "a bound channel answers a probe");

            // A second bind finds a live endpoint and must NOT take it: the file is still there and the
            // first channel still holds it.
            let second = Channel::bind(&path);
            assert!(
                !second.is_bound(),
                "a second instance cannot take a live instance's endpoint"
            );
            assert!(path.exists(), "and must not unlink it");
            assert!(!first.request(), "the first instance is still there, and did not quit");

            // Now the first one goes away without cleaning up (what a crash looks like).
            let orphan = scratch("orphan");
            std::fs::write(&orphan, b"a stale file where a socket used to be").expect("stale file");
            assert!(!answers_ping(&orphan), "a plain file answers nothing");
            let takeover = Channel::bind(&orphan);
            assert!(takeover.is_bound(), "a crashed endpoint is taken over");
            assert!(!takeover.request(), "and it is not a shutdown in itself");
        }
    }
}

/// The SIGTERM/SIGINT flag.
///
/// Session end, `systemctl --user stop`, and the autostart unit's own stop all send SIGTERM, whose
/// DEFAULT action is to kill the process on the spot — which skips the whole teardown contract:
/// devices left in driver mode, a keyboard left remapped to private F13–F24 keys, no tray cleanup.
/// That is the difference between "the app quit" and "the app was killed", and on a box where the
/// session ends every day it is the normal path, not an exotic one.
///
/// The handler's entire body is one atomic store, which is async-signal-safe; the UI tick reads the
/// flag and quits the event loop, so the normal teardown runs. A handler that called
/// `slint::quit_event_loop()` directly would be calling into the event loop from a signal context,
/// which is undefined behaviour — the flag is what makes this safe.
#[cfg(target_os = "linux")]
static TERMINATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Has a SIGTERM or SIGINT arrived? The UI tick asks this every 500 ms.
#[cfg(target_os = "linux")]
pub(crate) fn terminating() -> bool {
    TERMINATING.load(std::sync::atomic::Ordering::SeqCst)
}

/// Install the SIGTERM/SIGINT handler. Called once at startup.
///
/// The handler is `extern "C"` and does nothing but set the flag — no allocation, no locking, no
/// event-loop call. `sa_mask` is empty and `SA_RESTART` is deliberately NOT set: a signal arriving
/// during a blocking read should interrupt it, not restart it into a wait that cannot see the flag.
#[cfg(target_os = "linux")]
pub(crate) fn install_terminators() {
    unsafe extern "C" fn on_terminate(_sig: libc::c_int) {
        TERMINATING.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut mask);
        let action = libc::sigaction {
            sa_sigaction: on_terminate as *const () as libc::sighandler_t,
            sa_mask: mask,
            sa_flags: 0,
            sa_restorer: None,
        };
        for sig in [libc::SIGTERM, libc::SIGINT] {
            libc::sigaction(sig, &raw const action, std::ptr::null_mut());
        }
    }
}

#[cfg(target_os = "linux")]
pub use platform::{resident_answers, signal_existing, Listener};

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
