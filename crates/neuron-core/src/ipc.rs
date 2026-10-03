// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! ONE bounded subprocess helper, for every seam that shells out to a desktop tool.
//!
//! # Why this exists
//!
//! Four Linux seams ask another program a question — `swaymsg`/`i3-msg` for a window tree,
//! `hyprctl` for the focused window, `gdbus` for the GNOME Desktop Bridge — and all of them run on
//! paths that also serve a button press: the dispatch thread, a context capture, a window verb. Two
//! rules follow, and this module is where they are enforced once instead of four times where they can
//! drift:
//!
//! 1. **A deadline.** A tool that hangs — a compositor mid-reload, a session bus with nobody on it —
//!    must not wedge neuron. Every call is killed at its deadline, reaped, and reported as a failure.
//! 2. **The output must be drained WHILE we wait.** A child that writes more than a pipe buffer (64 KiB
//!    on Linux) blocks in `write` and never exits; a parent that waits for exit without reading
//!    deadlocks, and the deadline then kills a process that was about to answer. A real
//!    `swaymsg -t get_tree -r` on a busy session is several hundred KiB, so this is the normal case,
//!    not an edge one.
//!
//! The two rules interact, and the order is the whole design: start the readers, wait for the CHILD
//! under the deadline, and join the readers only after the child is gone. Joining the readers first
//! hangs until the child exits on its own — which is exactly the timeout this module exists to
//! enforce — and that mistake was made and caught here rather than shipped.
//!
//! # Injection
//!
//! [`install`] replaces the spawn with a callable so the policy above is testable without a
//! compositor: a payload larger than a pipe buffer, a non-zero exit, and a hang are all reproducible.
//! The transport is a leaf lock — released before the replacement is called, never held across it.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long a desktop tool gets when the caller does not say. Generous enough for `gdbus` to start a
/// session-bus round trip on a loaded machine, short enough that a wedged tool cannot outlast a press.
pub const TIMEOUT: Duration = Duration::from_millis(400);

/// A spawn, as the policy above needs it: run `program` with `args`, hand back its stdout, and obey
/// the deadline. `Err` carries the stderr tail, because that is what tells a user which tool is
/// missing or what it refused.
pub type Spawn = Arc<dyn Fn(&str, &[String]) -> Result<String, String> + Send + Sync>;

static SPAWN: OnceLock<Mutex<Option<Spawn>>> = OnceLock::new();

/// Replace the spawn (test seam). Takes over the process-wide slot until [`clear`].
pub fn install(spawn: Spawn) {
    *SPAWN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(spawn);
}

/// Put the real spawn back.
pub fn clear() {
    *SPAWN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn installed() -> Option<Spawn> {
    // Leaf lock: released before the closure runs, never held across a callback.
    SPAWN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Ask `program` a question and return its stdout, or `Err` naming why it did not answer.
///
/// `args` are passed as-is: no shell, no interpolation, so a window title or an app id can never
/// become shell syntax.
pub fn ask(program: &str, args: &[String]) -> Result<String, String> {
    if let Some(spawn) = installed() {
        return spawn(program, args);
    }
    run(program, args, TIMEOUT)
}

/// The real spawn: piped stdout and stderr, both drained on worker threads, killed at the deadline.
pub fn run(program: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("{program} could not run ({error})"))?;

    // Start draining both pipes on their own threads, through the crate's worker primitive: a raw
    // `thread::spawn` here is a thread the suite's own convention gate rejects, and rightly — a spawn
    // refusal must not be able to leave a child blocked on a pipe nobody is reading.
    let out_reader = read_pipe("neuron-ipc-out", child.stdout.take());
    let err_reader = read_pipe("neuron-ipc-err", child.stderr.take());

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        if std::time::Instant::now() >= deadline {
            // Killed AND reaped: a timeout must not leave a zombie for the rest of the session.
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };

    // Only now that the child is gone (exited, or killed) are the readers at EOF.
    let out = out_reader.map(collect).unwrap_or_default();
    let err = err_reader.map(collect).unwrap_or_default();
    match status {
        Some(status) if status.success() => Ok(String::from_utf8_lossy(&out).to_string()),
        Some(_) => {
            let detail = String::from_utf8_lossy(&err);
            Err(format!(
                "{program} said no: {}",
                detail.trim().lines().next_back().unwrap_or("(no message)")
            ))
        }
        None => Err(format!("{program} did not answer within {} ms", timeout.as_millis())),
    }
}

/// Join one reader, treating a panic or an absent thread as an empty read.
fn collect(handle: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle.join().unwrap_or_default()
}

/// Drain one pipe to EOF on a named worker thread.
///
/// Returns the HANDLE, not the bytes: the bytes are only complete once the child has closed the pipe,
/// and the caller decides when that has happened. `None` when the thread could not be spawned, which
/// the caller treats as an empty read — propagating a spawn failure would report a tool's real answer
/// as nothing.
fn read_pipe<R>(name: &str, mut pipe: Option<R>) -> Option<std::thread::JoinHandle<Vec<u8>>>
where
    R: std::io::Read + Send + 'static,
{
    crate::worker::spawn_named(name, move || {
        let mut buffer = Vec::new();
        if let Some(pipe) = pipe.as_mut() {
            let _ = std::io::Read::read_to_end(pipe, &mut buffer);
        }
        buffer
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The suite's lock for process-global seams, shared with every other test that installs one.
    fn exclusive() -> std::sync::MutexGuard<'static, ()> {
        crate::testkit::seam_lock()
    }

    #[test]
    fn a_missing_tool_is_named() {
        let _guard = exclusive();
        let error = ask("neuron-no-such-tool-exists", &[]).expect_err("there is no such tool");
        assert!(error.contains("neuron-no-such-tool-exists"), "{error}");
        assert!(error.contains("could not run"), "{error}");
    }

    /// The deadlock this module exists to prevent, against the REAL spawn: a child that writes far
    /// more than a pipe buffer (64 KiB on Linux) before exiting. Without a draining reader the parent
    /// waits for an exit that cannot happen, then kills a process that was one write from answering —
    /// reported as "this desktop did not answer". A real sway tree is several times this size.
    #[test]
    fn an_answer_larger_than_a_pipe_buffer_arrives_whole() {
        let _guard = exclusive();
        let script = "dd if=/dev/zero bs=1024 count=512 2>/dev/null | tr '\\0' 'x'".to_string();
        let answer = run("sh", &["-c".into(), script], Duration::from_secs(5))
            .expect("a big answer arrives instead of a timeout");
        assert_eq!(answer.len(), 512 * 1024, "the answer was truncated at {} bytes", answer.len());
        assert!(answer.bytes().all(|byte| byte == b'x'));
    }

    /// A tool that refuses is `Err` carrying its own words, so a caller can pass them to the user.
    #[test]
    fn a_refusal_carries_the_tools_own_words() {
        let _guard = exclusive();
        let error = run("sh", &["-c".into(), "echo 'no such window' >&2; exit 1".into()], TIMEOUT)
            .expect_err("a non-zero exit is a refusal");
        assert!(error.contains("no such window"), "{error}");
        let ok = run("sh", &["-c".into(), "echo hello".into()], TIMEOUT).expect("exit 0");
        assert_eq!(ok.trim(), "hello");
    }

    /// The deadline, and the reaping behind it. This is also the regression test for the ordering bug:
    /// joining the readers before waiting for the child hangs here for the child's own lifetime
    /// (30 s) instead of failing at the deadline.
    #[test]
    fn a_hung_tool_is_killed_at_the_deadline() {
        let _guard = exclusive();
        let started = std::time::Instant::now();
        let error = run("sh", &["-c".into(), "sleep 30".into()], Duration::from_millis(300))
            .expect_err("a hang is a failure");
        assert!(error.contains("did not answer"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5), "the deadline did not hold");
        // Nothing left behind: the shell and its child are both gone once run() returns.
        let survivors = std::process::Command::new("sh")
            .args(["-c", "pgrep -c -f 'sleep 30' || true"])
            .output()
            .expect("pgrep");
        let count: i32 = String::from_utf8_lossy(&survivors.stdout).trim().parse().unwrap_or(0);
        assert!(count <= 1, "a killed tool left {count} behind");
    }

    /// The seam is a leaf: the replacement runs with the lock released, so a caller that itself takes
    /// another lock cannot deadlock against it.
    #[test]
    fn the_transport_is_a_leaf_lock() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _guard = exclusive();
        let seen = Arc::new(AtomicUsize::new(0));
        let inside = seen.clone();
        install(Arc::new(move |_program: &str, _args: &[String]| {
            // If this could take the slot lock it would deadlock against the install above.
            let held = SPAWN.get_or_init(|| Mutex::new(None)).try_lock().is_ok();
            assert!(held, "the transport ran while the slot lock was still held");
            inside.fetch_add(1, Ordering::SeqCst);
            Ok("ok".into())
        }));
        assert_eq!(ask("whatever", &[]).expect("ok"), "ok");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        clear();
    }
}