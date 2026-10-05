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

use std::sync::mpsc;
use std::sync::Arc;
#[cfg(test)]
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How long a desktop tool gets when the caller does not say. Generous enough for `gdbus` to start a
/// session-bus round trip on a loaded machine, short enough that a wedged tool cannot outlast a press.
pub const TIMEOUT: Duration = Duration::from_millis(400);

/// A spawn, as the policy above needs it: run `program` with `args`, hand back its stdout, and obey
/// the deadline. `Err` carries the stderr tail, because that is what tells a user which tool is
/// missing or what it refused.
pub type Spawn = Arc<dyn Fn(&str, &[String]) -> Result<String, String> + Send + Sync>;

/// The stubbed spawn, test-only. Gated the way `bridge.rs` gates its own transport seam: a test
/// seam that ships in release is a public API for replacing every subprocess the product spawns,
/// which is not a thing the product offers. Nothing outside `#[cfg(test)]` installs one.
#[cfg(test)]
static SPAWN: OnceLock<Mutex<Option<Spawn>>> = OnceLock::new();

/// Replace the spawn (test seam). Takes over the process-wide slot until [`clear`].
#[cfg(test)]
pub fn install(spawn: Spawn) {
    *SPAWN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(spawn);
}

/// Put the real spawn back.
#[cfg(test)]
pub fn clear() {
    *SPAWN
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// The installed stub, or `None`. In release there is no stub to consult, so the answer is
/// unconditionally `None` — the `#[cfg(test)]` static does not exist there at all.
fn installed() -> Option<Spawn> {
    #[cfg(test)]
    {
        return SPAWN
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
    }
    #[cfg(not(test))]
    {
        None
    }
}

/// Ask `program` a question and return its stdout, or `Err` naming why it did not answer.
///
/// `args` are passed as-is: no shell, no interpolation, so a window title or an app id can never
/// become shell syntax.
pub fn ask(program: &str, args: &[String]) -> Result<String, String> {
    ask_until(program, args, std::time::Instant::now() + TIMEOUT)
}

/// [`ask`], bounded by an ABSOLUTE deadline instead of its own window.
///
/// This is what makes a multi-step operation bounded as a whole: an act that dispatches two commands and
/// then polls for the result asked for [`TIMEOUT`] three times would take three times the deadline in the
/// worst case, which is the difference between a button press that feels instant and one that stalls the
/// dispatch executor while it holds the device session borrowed. Each step takes the time left.
pub fn ask_until(
    program: &str,
    args: &[String],
    deadline: std::time::Instant,
) -> Result<String, String> {
    ask_env_until(program, args, &[], deadline)
}

/// [`ask_until`], with extra environment variables set on the child.
///
/// Exists because some tools' output is LOCALE-dependent — `pactl --format=json` in a comma-decimal
/// locale either fails or prints numbers the JSON parser refuses, and every endpoint on the box
/// vanishes silently as a result. Machine-readable output wants `LC_ALL=C`; the caller says so and
/// this module carries it. The test seam ignores the env (a stub has no locale), which is fine: the
/// property being tested is the parse, not the spawn.
pub fn ask_env_until(
    program: &str,
    args: &[String],
    env: &[(&str, &str)],
    deadline: std::time::Instant,
) -> Result<String, String> {
    if let Some(spawn) = installed() {
        return spawn(program, args);
    }
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    run_with_env(program, args, env, left)
}

/// The real spawn: piped stdout and stderr, both drained on worker threads, killed at the deadline.
pub fn run(program: &str, args: &[String], timeout: Duration) -> Result<String, String> {
    run_with_env(program, args, &[], timeout)
}

/// [`run`], with extra environment variables set on the child.
pub fn run_with_env(
    program: &str,
    args: &[String],
    env: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, String> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command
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

    // Collect the readers with the SAME deadline rather than an unbounded join.
    //
    // A reader ends at EOF, which happens only when every process holding the write end closes it — and
    // a tool that forks (`sh -c 'some-daemon &'`, `hyprctl` before its socket is up) leaves a grandchild
    // holding stdout for its whole life. An unbounded join on that reader therefore outlives the deadline
    // by an unbounded amount, which is how "every call is bounded" stops being true. What arrived by the
    // deadline is what we have; the orphaned reader ends on its own when the grandchild does.
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let out = out_reader.map(|reader| collect(reader, remaining)).unwrap_or_default();
    let err = err_reader.map(|reader| collect(reader, remaining)).unwrap_or_default();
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

/// Collect one reader's chunks within `budget`, stopping at EOF (the channel closing) or when the budget
/// runs out — whichever comes first. A chunk that arrived before the deadline is kept even if more never
/// will: a tool that prints its answer and then hangs has still answered.
///
/// The reader thread is deliberately NOT joined: after a timeout it is blocked on a pipe some other
/// process still holds, and joining it would trade an unbounded wait for the thing this module exists to
/// prevent. It ends by itself when that process exits.
fn collect(reader: mpsc::Receiver<Vec<u8>>, budget: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + budget;
    let mut out = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return out;
        }
        match reader.recv_timeout(left) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            // EOF: the reader finished and dropped its sender.
            Err(mpsc::RecvTimeoutError::Disconnected) => return out,
            // Out of time, with whatever arrived so far kept.
            Err(mpsc::RecvTimeoutError::Timeout) => return out,
        }
    }
}

/// Drain one pipe on a named worker thread, sending each chunk as it is read.
///
/// Sending per chunk rather than once at the end is what makes a forking tool's answer available at
/// all: a tool that leaves a grandchild holding the write end never reaches EOF, so a reader that only
/// reported at EOF would report nothing until that grandchild died.
///
/// Returns the RECEIVER, not the bytes. `None` when the thread could not be spawned, which the caller
/// treats as an empty read — propagating a spawn failure would report a tool's real answer as nothing.
fn read_pipe<R>(name: &str, mut pipe: Option<R>) -> Option<mpsc::Receiver<Vec<u8>>>
where
    R: std::io::Read + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    crate::worker::spawn_named(name, move || {
        if let Some(pipe) = pipe.as_mut() {
            let mut chunk = [0u8; 4096];
            loop {
                match std::io::Read::read(pipe, &mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if sender.send(chunk[..read].to_vec()).is_err() {
                            // The collector is gone: the deadline passed, so nobody wants the rest.
                            break;
                        }
                    }
                }
            }
        }
    })
    .ok()
    .map(|_| receiver)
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
        //
        // The pattern is ANCHORED, because an unanchored `pgrep -f sleep` matches the very shell running
        // this check — its own command line contains the string — and then reports survivors that were
        // never started.
        let survivors = std::process::Command::new("sh")
            .args(["-c", "pgrep -c -x -f '^sleep 30$' || true"])
            .output()
            .expect("pgrep");
        let count: i32 = String::from_utf8_lossy(&survivors.stdout).trim().parse().unwrap_or(0);
        assert_eq!(count, 0, "a killed tool left {count} behind");
    }

    /// The deadline bounds the WHOLE call, including the wait for the pipes. A tool that leaves a
    /// grandchild holding its stdout would otherwise keep a reader blocked long after the deadline, and
    /// an unbounded join would turn "bounded" into "however long that grandchild lives". `sleep 30 &`
    /// builds exactly that: the shell exits at once, the sleep keeps the write end open for 30 seconds,
    /// and the tool's own answer still has to arrive inside the budget.
    #[test]
    fn a_forking_tool_cannot_outlive_the_deadline() {
        let _guard = exclusive();
        let started = std::time::Instant::now();
        let answer = run(
            "sh",
            &["-c".into(), "sleep 30 & echo ready".into()],
            Duration::from_millis(600),
        )
        .expect("the tool's own answer arrives");
        assert!(started.elapsed() < Duration::from_secs(3), "the deadline did not bound the whole call");
        assert_eq!(answer.trim(), "ready", "the line the tool printed before forking");
        // The orphaned sleep is left to exit on its own rather than joined, which is the point; it is
        // cleaned up here so it cannot leak into another test's survivor count.
        let _ = std::process::Command::new("sh")
            .args(["-c", "pkill -x -f '^sleep 30$' || true"])
            .status();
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