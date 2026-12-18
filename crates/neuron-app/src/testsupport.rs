// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Shared test-only isolation helpers.
//!
//! The process current-directory AND the environment are single global resources:
//! `std::env::set_current_dir`/`set_var` mutate them for the WHOLE process, not the calling
//! thread. Several tests in this crate exercise run-root file IO (the GUI rules sidecar in
//! `editor`, `app.toml` in `prefs`, and the prefs round-trip driven through the live `State`
//! callback in `apptest`). Config resolves through `neuron::runroot::run_root()` (NEURON_RUN_DIR,
//! else the exe dir), so isolating a test means pointing NEURON_RUN_DIR at a private temp dir —
//! and the cwd comes along so any test-local relative IO lands in the same place. If any two such
//! tests run concurrently they corrupt each other's view.
//!
//! The fix is ONE process-wide lock that EVERY cwd/run-root-mutating test acquires first. Three
//! independent per-module mutexes don't serialize against each other — they must share this
//! single lock. `cwd_guard()` is the only sanctioned way to retarget cwd or NEURON_RUN_DIR in a
//! test: it takes the global lock, points both at a unique temp dir, and restores + cleans up on
//! `Drop`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// Sever the wire for the ENTIRE test binary, before any test runs. neuron-core's deny-by-default
/// transport policy only covers its OWN `cfg(test)` build — this crate links it as a plain
/// dependency, so without this hook every test here could reach real hardware (that is how
/// `profile.rs`'s apply tests once wrote dpi 16000 to the maintainer's Naga; see
/// neuron-core/src/transport.rs). The guard is leaked deliberately: the denial is process-lifetime,
/// not scoped. A probe that genuinely needs the wire opts back in, by name, with
/// `neuron::transport::allow_real_hardware()`.
#[ctor::ctor]
fn deny_hardware_for_all_tests() {
    std::mem::forget(neuron::transport::deny_hardware());
}

/// The single process-wide cwd/run-root lock. ALL mutating tests across the crate share this so
/// they run serially relative to one another regardless of which module they live in.
static CWD_LOCK: Mutex<()> = Mutex::new(());

/// Holds the global lock for the lifetime of the test body, points the process (cwd AND
/// NEURON_RUN_DIR) at a private temp dir, and restores both (and removes the temp dir) on `Drop`.
pub struct CwdGuard {
    _lock: MutexGuard<'static, ()>,
    prev: PathBuf,
    prev_run_dir: Option<OsString>,
    tmp: PathBuf,
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        crate::glue::flush_lighting_save();
        crate::light_metadata::shutdown();
        crate::glue::reset_lighting_cache();
        let _ = std::env::set_current_dir(&self.prev);
        match self.prev_run_dir.take() {
            Some(v) => std::env::set_var("NEURON_RUN_DIR", v),
            None => std::env::remove_var("NEURON_RUN_DIR"),
        }
        crate::prefs::invalidate_cache();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

/// Acquire the global lock and enter a unique throwaway directory (cwd + NEURON_RUN_DIR both point
/// at it, so run-root config IO and test-local relative IO agree). The `tag` only flavors the
/// temp-dir name for debuggability; uniqueness comes from pid + a monotonic counter so two guards
/// (even with the same tag, even on the same thread) never collide.
pub fn cwd_guard(tag: &str) -> CwdGuard {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    // Recover from a poisoned lock: a panicking test must not wedge every later cwd test.
    let lock = CWD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prev = std::env::current_dir().unwrap();
    let prev_run_dir = std::env::var_os("NEURON_RUN_DIR");
    let tmp = std::env::temp_dir().join(format!(
        "neuron_{}_{}_{}",
        tag,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(&tmp);
    std::env::set_current_dir(&tmp).unwrap();
    std::env::set_var("NEURON_RUN_DIR", &tmp);
    crate::prefs::refresh_lighting_snapshot();
    CwdGuard {
        _lock: lock,
        prev,
        prev_run_dir,
        tmp,
    }
}

// ── convention regression: no bare poison-prone lock unwraps in production code ────────────────
//
// The workspace's established pattern for recovering from a poisoned std-sync guard is
// `.lock().unwrap_or_else(std::sync::PoisonError::into_inner)` (see dispatch.rs, host.rs, and —
// after the 2026-07-09 sweep — every other production call site). A bare `.lock().unwrap()` (or
// `.read()`/`.write()` on an `RwLock`) means one panic while holding the guard poisons it FOREVER,
// and every later locker panics too — a single reader-thread fault can silently brick a whole
// subsystem (mute/battery decode, live paint, etc.) for the rest of the process's life. This test
// is the tripwire: it fails loudly if the pattern regresses, rather than relying on every future
// PR remembering the convention.
//
// Living in `testsupport.rs` (rather than a new file) because this module is already the crate's
// home for shared, cross-cutting test infrastructure that isn't about any one feature.
#[cfg(test)]
mod conventions {
    use std::path::{Path, PathBuf};

    /// The workspace root: two levels up from this crate's manifest (`crates/neuron-app/..`/`..`).
    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
    }

    /// Recursively collect every `.rs` file under `dir`.
    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// A line with its trailing `//` comment removed — but only a REAL comment, not a `//` that
    /// happens to sit inside a string literal.
    ///
    /// Cutting at the first `//` looks equivalent and is not. This very module contains
    /// `line.find("//")`, and truncating that line there discards the `{` that follows it, which
    /// unbalanced the brace count in [`strip_test_region`] and closed the `conventions` module ~450
    /// lines early — silently handing its own needle literals to the scanners as if they were
    /// production code. Every scanner here shares this, so one line cannot mislead them differently.
    fn code_only(line: &str) -> &str {
        let b = line.as_bytes();
        let mut in_str = false;
        let mut prev_escape = false;
        let mut i = 0;
        while i < b.len() {
            // `/`, `"` and `'` are ASCII, so an index landing on one is always a char boundary
            // even when the line holds multi-byte text.
            if !in_str {
                if b[i] == b'\'' {
                    if let Some(end) = char_literal_end(b, i) {
                        i = end + 1; // step over the whole literal, contents and all
                        continue;
                    }
                }
                if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
                    return &line[..i];
                }
            }
            if b[i] == b'"' && !prev_escape {
                in_str = !in_str;
            }
            prev_escape = b[i] == b'\\' && !prev_escape;
            i += 1;
        }
        line
    }

    /// Index of the closing quote of a CHAR LITERAL starting at `i`, or `None` when that quote opens
    /// something else.
    ///
    /// Needed because a char literal can contain the very delimiters the scanners key on — this
    /// module writes `b'"'`, and reading that quote as the start of a string swallowed the rest of
    /// its line, brace and all. The `None` case is the reason this cannot just scan to the next
    /// quote: a LIFETIME (`'a`) has no closing quote, and treating one as a literal would eat
    /// arbitrary code after it.
    fn char_literal_end(b: &[u8], i: usize) -> Option<usize> {
        if b.get(i + 1) == Some(&b'\\') {
            // An escape of any length: '\n', '\'', '\\', '\x41', '\u{1F600}'.
            (i + 2..b.len()).find(|&j| b[j] == b'\'')
        } else {
            // A single character, which may be multi-byte: find the next quote, but only accept it
            // as a literal if it is close enough to be one.
            (i + 2..=(i + 5).min(b.len().saturating_sub(1)))
                .find(|&j| b[j] == b'\'')
                .filter(|&j| std::str::from_utf8(&b[i + 1..j]).is_ok_and(|s| s.chars().count() == 1))
        }
    }

    /// `(opens, closes)` for the braces in `code` that actually delimit blocks — ignoring any inside
    /// a string or a char literal, either of which can legally contain one.
    fn count_braces(code: &str) -> (usize, usize) {
        let b = code.as_bytes();
        let (mut opens, mut closes) = (0usize, 0usize);
        let mut in_str = false;
        let mut prev_escape = false;
        let mut i = 0;
        while i < b.len() {
            if !in_str && b[i] == b'\'' {
                if let Some(end) = char_literal_end(b, i) {
                    i = end + 1;
                    continue;
                }
            }
            match b[i] {
                b'"' if !prev_escape => in_str = !in_str,
                b'{' if !in_str => opens += 1,
                b'}' if !in_str => closes += 1,
                _ => {}
            }
            prev_escape = b[i] == b'\\' && !prev_escape;
            i += 1;
        }
        (opens, closes)
    }

    /// The production text of `src`: everything except the items gated behind `#[cfg(test)]`.
    ///
    /// Test code is exempt from these conventions on purpose — a poisoned lock in a test SHOULD
    /// panic loudly, and a test may spawn a raw thread. What matters is where the exemption STOPS.
    /// Truncating at the FIRST `#[cfg(test)]` would treat the rest of the file as tests, on the
    /// assumption that every file has exactly one, opening a trailing `mod tests`. More than twenty
    /// files carry a `#[cfg(test)]`-gated helper or `use` well before their test module — `glue.rs`
    /// has four markers, `logos.rs` nine — so everything after the first one, often most of the file,
    /// would be silently exempt from all three conventions. It would never fail; it would just
    /// quietly stop looking.
    ///
    /// So skip each gated ITEM instead of the tail of the file: a braced item (`mod`, `fn`, `impl`)
    /// is skipped by brace matching, a statement item (`use`, `const`) to its terminating `;`.
    /// Braces inside line comments and string literals are ignored, since either would unbalance the
    /// count and swallow the rest of the file — reinstating the very bug this replaces.
    /// Production code with TEST REGIONS and COMMENTS removed.
    ///
    /// Comments have to go because a source gate that can match a doc comment proves only that somebody
    /// wrote about the fix — which is exactly what happened the first time this was written: the gate
    /// passed with the one line of real code deleted, because the surrounding comment named both the
    /// function and the `Some(&empty)` argument. The comment above the fix is the same words as the fix,
    /// and a gate that cannot tell them apart cannot fail.
    fn production_code(src: &str) -> String {
        strip_test_region(src)
            .lines()
            .map(code_only)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn strip_test_region(src: &str) -> String {
        // a file that is all tests says so at its top
        if src.lines().any(|l| l.trim() == "#![cfg(test)]") {
            return String::new();
        }
        let lines: Vec<&str> = src.lines().collect();
        let mut kept = String::with_capacity(src.len());
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim() != "#[cfg(test)]" {
                kept.push_str(lines[i]);
                kept.push('\n');
                i += 1;
                continue;
            }
            // Skip the attribute, then the single item it gates.
            i += 1;
            let mut depth = 0usize;
            let mut opened = false;
            while i < lines.len() {
                let code = code_only(lines[i]);
                let (opens, closes) = count_braces(code);
                depth = depth + opens - closes.min(depth + opens);
                opened |= opens > 0;
                i += 1;
                if opened && depth == 0 {
                    break; // braced item closed
                }
                if !opened && code.trim_end().ends_with(';') {
                    break; // statement item (a gated `use`/`const`)
                }
            }
        }
        kept
    }

    /// `file:line` for every bare `.lock()/.read()/.write()` + `.unwrap()` pair in `path`'s
    /// production region. Whitespace (including newlines, so a call chain wrapped across lines like
    /// `.lock()\n    .unwrap()` is still caught) is collapsed before matching, and `//` line comments
    /// are stripped first so a doc comment that merely mentions the pattern in prose can't
    /// false-positive. Reports the source line the match STARTS on.
    fn bare_poison_unwraps(path: &Path) -> Vec<(usize, &'static str)> {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let production = strip_test_region(&content);

        // A whitespace-stripped haystack, with a parallel byte->line map, so a match can be blamed
        // on the line it started on regardless of how many lines its chain spans.
        let mut haystack = String::with_capacity(production.len());
        let mut line_at: Vec<usize> = Vec::with_capacity(production.len());
        for (i, line) in production.lines().enumerate() {
            let code = code_only(line);
            for ch in code.chars().filter(|c| !c.is_whitespace()) {
                haystack.push(ch);
                line_at.push(i + 1); // 1-indexed, matching editor/compiler convention
            }
        }

        let mut hits = Vec::new();
        for needle in [".lock().unwrap()", ".read().unwrap()", ".write().unwrap()"] {
            let mut start = 0;
            while let Some(pos) = haystack[start..].find(needle) {
                let abs = start + pos;
                hits.push((line_at.get(abs).copied().unwrap_or(0), needle));
                start = abs + 1; // overlap-safe; duplicates collapse below
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits
    }

    #[test]
    fn no_bare_poison_unwraps_in_production_code() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&crates_dir) {
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    collect_rs_files(&src, &mut files);
                }
            }
        }
        assert!(
            files.len() > 50,
            "the workspace crate sweep under {} found only {} .rs file(s) — path resolution is \
             broken (expected the whole workspace, hundreds of files)",
            crates_dir.display(),
            files.len(),
        );

        let mut offenders = Vec::new();
        for file in &files {
            for (line, pat) in bare_poison_unwraps(file) {
                offenders.push(format!("{}:{line} ({pat})", file.display()));
            }
        }
        assert!(
            offenders.is_empty(),
            "recover poisoned mutexes with \
             .lock().unwrap_or_else(std::sync::PoisonError::into_inner)\n{}",
            offenders.join("\n")
        );
    }

    // ── convention regression: exactly one input pump may grab the keyboard ────────────────────
    //
    // On Linux the input pump opens every `/dev/input/event*` node and asks each one for EVIOCGRAB when a
    // gaming-mode policy wants it, then replays the pass-through through a virtual device of its own. Two
    // such pumps in one session mean two grabs and two replay paths, so every non-suppressed keystroke and
    // mouse event reaches the desktop twice.
    //
    // The shape this guards against: a watcher calling `controls::listen_until` and passing `false`
    // for `esc_stops` with a comment saying "resident, and do not touch my keyboard" — while the pump
    // reads that same flag as "may grab". The flag always grants the grab, and a watcher subscribes
    // through `observe_controls` instead.
    //
    // The sweep is deliberately narrow: the grab argument is the FOURTH positional parameter of
    // `linux::listen`, so this checks that every call site either grants it as the constant `true` or passes
    // `false` with a comment on the line. A new caller has to say which of the two it is.
    #[test]
    fn one_input_pump_owns_the_keyboard_grab() {
        let path = workspace_root().join("crates/neuron-core/src/controls.rs");
        let content = std::fs::read_to_string(&path).expect("controls.rs");
        let production = strip_test_region(&content);

        // The grab is the FOURTH argument of `linux::listen`, so the call's argument list is parsed rather
        // than the line scanned: the arguments span lines and a window wide enough to hold them also holds
        // the closure body, where a `true` belonging to something else would be counted as a grant.
        let mut owners = Vec::new();
        let mut watchers = Vec::new();
        let mut cursor = 0usize;
        while let Some(at) = production[cursor..].find("linux::listen(") {
            let open = cursor + at + "linux::listen".len();
            let arguments = match argument_list(&production, open) {
                Some(arguments) => arguments,
                None => break,
            };
            cursor = open;
            let line = production[..open].lines().count();
            match arguments.get(3).map(String::as_str) {
                Some("true") => owners.push(line),
                Some("false") => watchers.push(line),
                other => panic!(
                    "controls.rs:{line} calls linux::listen with {:?} as its grab argument — pass `true` (an \
                     input owner) or `false` (a watcher), literally",
                    other.unwrap_or("nothing")
                ),
            }
        }
        assert_eq!(
            owners.len(),
            2,
            "exactly two entry points may grab the keyboard: the resident pump (`listen_until`) and the CLI \
             daemon (`listen`). A third means a second EVIOCGRAB in one session, so every keystroke reaches \
             the desktop twice. Owners at lines {owners:?}; watchers at {watchers:?}"
        );
    }

    /// The top-level arguments of a call whose opening paren is at `open`, or `None` if the source ends
    /// first. Split on commas that are not inside a nested pair, so a closure argument stays whole.
    fn argument_list(source: &str, open: usize) -> Option<Vec<String>> {
        let mut depth = 0usize;
        let mut arguments = Vec::new();
        let mut current = String::new();
        for ch in source[open..].chars() {
            match ch {
                '(' | '[' | '{' => {
                    depth += 1;
                    if depth > 1 {
                        current.push(ch);
                    }
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        arguments.push(current.trim().to_string());
                        return Some(arguments);
                    }
                    current.push(ch);
                }
                ',' if depth == 1 => {
                    arguments.push(current.trim().to_string());
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
        None
    }

    // ── convention regression: a click-through overlay must not rely on pass_through alone ─────────
    //
    // `gdk_window_set_pass_through` reads as the answer and is a documented no-op on Wayland: it sets one
    // bit whose only reader is a coordinate hit-test that re-picks which child window owns an event which
    // has already arrived, and the Wayland backend never runs it — `pointer_handle_button` takes the
    // compositor's answer verbatim. So a 900x900 always-on-top square centred on the pointer ate every
    // click under it, on every Wayland session, with nothing logged.
    //
    // The suite cannot observe input transparency (it would need a compositor and a real pointer), so the
    // property is enforced in the only place it is visible: the shipped code must set a real input region,
    // and it must be a NON-NULL empty one, because `None` is the opposite of what is wanted — it resets the
    // region to infinite.
    #[test]
    fn a_click_through_overlay_sets_an_input_region_and_not_only_pass_through() {
        let overlay = workspace_root().join("crates/neuron-app/src/overlay_linux.rs");
        let production = production_code(&std::fs::read_to_string(&overlay).expect("overlay_linux.rs"));
        assert!(
            production.contains("input_shape_combine_region"),
            "the overlay surface relies on pass_through alone, which does nothing on Wayland. Set an \
             EMPTY input region too: that is what wl_surface_set_input_region needs to skip the surface."
        );
        assert!(
            production.contains("Some(&empty)"),
            "the input region must be Some(empty). Passing None RESETS the region to infinite, which is \
             the whole problem: a surface that eats every click under it."
        );
        // And it must be re-applied after a hide/show, because GTK destroys the surface and does not send
        // the region again (upstream GTK bug 4166, still open).
        let raise_at = production.find("fn raise(").expect("raise");
        let raise = &production[raise_at..(raise_at + 1_400).min(production.len())];
        assert!(
            raise.contains("make_input_transparent"),
            "raise() shows the window again without re-applying the input region, so every surface raised \
             for the second time in its life is an ordinary input-eating rectangle."
        );
    }

    // ── convention regression: a dropped event stream must release what it holds ───────────────────
    //
    // `SYN_DROPPED` is the kernel saying a run of events went missing, so the releases inside it will
    // never arrive. Handled or not, nothing crashes and nothing logs: a modifier just stays down, and a
    // Turbo bound to the stuck trigger keeps synthesizing input for the rest of the session because the
    // release that would stop it is the one that was dropped. The suite cannot see this — it needs a
    // device that bursts — so the property is enforced where it can be seen at all: the shipped handler
    // has to exist, in the pump's own code rather than in a test.
    #[test]
    fn a_desynchronised_input_stream_is_not_left_holding_keys() {
        let source = std::fs::read_to_string(workspace_root().join("crates/neuron-core/src/controls.rs"))
            .expect("controls.rs");
        let production = production_code(&source);
        assert!(
            production.contains("SynchronizationCode::SYN_DROPPED"),
            "the pump reads SYN_REPORT but never SYN_DROPPED, so a dropped stream keeps every key it \
             held forever. Handle it: the held set must be released, or a stuck modifier and an \
             unstoppable Turbo are the symptom."
        );
        // And the handler must do more than swallow it — the engine's own held state is a second copy.
        assert!(
            production.contains("fn desync(") && production.contains("note_held("),
            "handling SYN_DROPPED without telling the engine leaves ITS held set stuck, which is the \
             copy that fires the repeat and the Turbo."
        );
        // And the mirror's release packet must be built from what the mirror actually pushed — the
        // physical->target map. The physical hit set is HID (page, usage) pairs, and feeding those here
        // released a held A as a 6, because A's HID page is 0x07 and evdev 0x07 is KEY_6.
        assert!(
            production.contains("mirror_releases(&source.held_targets)"),
            "the mirror's release packet must be built from the physical->target map the replay built. \
             Feeding it the physical hit set releases a REMAPPED key as a different key: a held A stays \
             down and a 6 goes up. This is the only release the desktop ever gets for that key while the \
             grab is live."
        );
        // The repeats too: the mirror declares no EV_REP, so the source's repeats are the only ones the
        // desktop gets, and they must be replayed on the TARGET key.
        assert!(
            production.contains("held_targets.get(&code)"),
            "a remapped key's autorepeat must be replayed against what the mirror holds. Forwarding the \
             physical code repeats a key the desktop never saw down."
        );
    }

    // ── convention regression: a tested pure function must be the one production calls ───────────
    //
    // AGENTS.md: "Tests may never arm input — a test whose only job is enforcing that exists", and the
    // converse matters just as much: a test that pins a function production does not call is not a test,
    // it is a comment. `plan_poll` — the pure, tested poll plan carrying the wake fd and the cadence —
    // was once called only from its own test file while the pump built its poll set inline: the suite
    // stayed green and the wake channel stayed dead, with comments describing code that was not there.
    //
    // The check: for each function this project deliberately extracted to be testable (the `plan_*`
    // helpers and `desktop_verify::verified`), a non-test caller must exist somewhere in the workspace.
    #[test]
    fn an_extracted_testable_helper_is_the_one_production_calls() {
        // (file, extracted function) pairs that exist to be tested rather than to be inlined.
        let helpers = [
            ("crates/neuron-core/src/controls.rs", "plan_poll"),
            ("crates/neuron-core/src/desktop_act.rs", "verified_until"),
            ("crates/neuron-core/src/x11_wm.rs", "verified"),
            ("crates/neuron-core/src/desktop.rs", "honors_xdg_autostart"),
            ("crates/neuron-core/src/screenshot.rs", "crop"),
            ("crates/neuron-core/src/linux_input.rs", "steps_for"),
            ("crates/neuron-core/src/clipboard_linux.rs", "clear_is_honest"),
        ];
        let root = workspace_root();
        let mut files = Vec::new();
        for name in ["neuron-app", "neuron-core", "neuron-cli", "neuron-host"] {
            collect_rs_files(&root.join("crates").join(name).join("src"), &mut files);
        }
        let mut orphans = Vec::new();
        for (relative, function) in helpers {
            let declaring = root.join(relative);
            // Production callers: the same function name, in a file that is not the declaring one, outside
            // any `#[cfg(test)]` region.
            let mut called_from = Vec::new();
            for file in &files {
                if file == &declaring || file.to_string_lossy().contains("/tests/") {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(file) else { continue };
                if !strip_test_region(&content).contains(function) {
                    continue;
                }
                // The declaring file's own non-test code counts too — a helper can be private and used
                // where it lives.
                if file == &declaring && !strip_test_region(&content).contains(function) {
                    continue;
                }
                called_from.push(file.file_name().unwrap_or_default().to_string_lossy().to_string());
            }
            let own_production = std::fs::read_to_string(&declaring)
                .is_ok_and(|c| strip_test_region(&c).contains(&format!("{function}(")));
            if called_from.is_empty() && !own_production {
                orphans.push(format!("{relative}::{function}"));
            }
        }
        assert!(
            orphans.is_empty(),
            "these are extracted to be tested, but nothing in production calls them — so their tests pin a \
             path the product never takes: {}",
            orphans.join(", ")
        );
    }

    // ── convention regression: every production subprocess goes through the bounded IPC ─────────
    //
    // `neuron::ipc::run` is the project's one subprocess policy: a deadline, pipes drained as they
    // arrive, and a killed-and-reaped child on timeout. A raw `Command` that is waited on by hand has
    // none of that, and on Linux the children here are a compositor, a session bus and a shell — all of
    // which can stop answering, at which point `.status()` and `.output()` are a permanent hang.
    //
    // TWO exemptions, no more:
    //   * `ipc.rs` — the whole file (the policy's own implementation, which builds one `Command`).
    //   * a line carrying a `subprocess-exempt:` marker comment, which must say why waiting is correct
    //     there. There is exactly one legitimate case today: the interactive file dialog, whose child
    //     waits for the USER, not for the system.
    // Test code is exempt through the same `strip_test_region` truncation the other sweeps use.
    #[test]
    fn all_production_subprocesses_go_through_the_bounded_ipc() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        for name in ["neuron-app", "neuron-core", "neuron-host", "neuron-cli"] {
            let src = crates_dir.join(name).join("src");
            assert!(
                src.is_dir(),
                "expected crate src dir at {} — path resolution is broken",
                src.display()
            );
            collect_rs_files(&src, &mut files);
        }
        assert!(
            files.len() > 20,
            "the sweep under {} found only {} .rs file(s) — path resolution is broken",
            crates_dir.display(),
            files.len(),
        );

        let policy = crates_dir.join("neuron-core").join("src").join("ipc.rs");

        let mut offenders = Vec::new();
        let mut exempt = Vec::new();
        for file in &files {
            if file == &policy {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(file) else { continue };
            for line in raw_command_spawns(file) {
                let text = content.lines().nth(line - 1).unwrap_or_default();
                if text.contains("subprocess-exempt:") {
                    exempt.push(format!("{}:{line}", file.display()));
                    continue;
                }
                offenders.push(format!("{}:{line} ({})", file.display(), text.trim()));
            }
        }
        assert!(
            offenders.is_empty(),
            "every production subprocess must go through neuron::ipc::run/ask (a deadline, drained pipes, \
             a killed-and-reaped child); a raw Command waited on by hand can hang forever. Mark a line \
             `subprocess-exempt: <why>` if waiting is genuinely correct there.\n{}\n-- marked exempt --\n{}",
            offenders.join("\n"),
            exempt.join("\n"),
        );
    }

    // ── convention regression: every production thread goes through the worker primitive ───────
    //
    // A raw `std::thread::spawn`/`thread::spawn` hands back an unnamed OS thread — invisible to
    // per-thread CPU attribution (`prof_log`) and to any future thread-census tooling. A raw
    // `std::thread::Builder::new()...spawn(...)` fixes the naming but reintroduces the original
    // trap this crate's `neuron::worker` module exists to close: a discarded `.spawn(...).ok()`
    // silently strands whatever latch/result the caller was relying on when the OS refuses the
    // thread. The established replacement is one of `neuron::worker::{spawn_detached, spawn_guarded,
    // spawn_notify}` (re-exported as `crate::worker::*` in neuron-app) — see macro_host.rs's
    // "warm"/"act" sites, runtime.rs's start_layers/vitals/adopt, hidwatch.rs's battery watcher, and
    // the glue.rs macro/diag/cast/catalog/capture sites for the pattern. Neither raw form should
    // appear in production text outside `worker.rs` itself (the primitive's home, which legitimately
    // constructs `std::thread::Builder` once).
    //
    // TWO exemptions, no more:
    //   * `worker.rs` — the whole file (the primitive's implementation).
    //   * a raw construction whose own line carries a `worker-exempt:` marker comment. The three
    //     primitives return only `bool`, so a lifecycle thread whose owner KEEPS the `JoinHandle`
    //     to `.join()` it on Drop/stop (the host servers/actors, the macro_host reader/logger, the
    //     overlay/dispatch/hook pumps) genuinely cannot route through them without losing that
    //     deterministic teardown. Each such site names WHY inline; a NEW unmarked raw spawn still
    //     trips the test, so the escape hatch can't be used to sneak a fire-and-forget past it.
    // Test code is exempt (a test's own worker threads are fine raw and unnamed) via the same
    // `strip_test_region` truncation `no_bare_poison_unwraps_in_production_code` uses.
    #[test]
    fn all_production_threads_go_through_the_worker_primitive() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        // Scoped to the three crates that actually spawn OS threads (the thread-census contract),
        // NOT the whole workspace — unlike `no_bare_poison_unwraps_in_production_code`'s sweep,
        // sibling crates (neuron-cli, neuron-testkit, engram, …) are out of scope here.
        let mut files = Vec::new();
        for name in ["neuron-app", "neuron-core", "neuron-host"] {
            let src = crates_dir.join(name).join("src");
            assert!(
                src.is_dir(),
                "expected crate src dir at {} — path resolution is broken",
                src.display()
            );
            collect_rs_files(&src, &mut files);
        }
        assert!(
            files.len() > 20,
            "the three-crate sweep under {} found only {} .rs file(s) — path resolution is \
             broken (expected hundreds of files across neuron-app/neuron-core/neuron-host)",
            crates_dir.display(),
            files.len(),
        );

        // The `worker.rs` files are the primitives' own homes — the ONLY places raw
        // `std::thread::Builder::new().spawn(...)` is allowed. Two of them because neuron-host
        // keeps `neuron` an optional dep (its kernel stays pure-std), so it can't reach
        // neuron-core's worker and mirrors `spawn_named` locally. Everything else routes through
        // one of them; no per-site exemption exists (an exemption you must read the closure to
        // trust is exactly what rots — this stays a pure allowlist).
        let allowlisted = [
            crates_dir.join("neuron-core").join("src").join("worker.rs"),
            crates_dir.join("neuron-host").join("src").join("worker.rs"),
        ];

        let mut offenders = Vec::new();
        for file in &files {
            if allowlisted.contains(file) {
                continue;
            }
            for line in bare_thread_spawns(file) {
                offenders.push(format!("{}:{line}", file.display()));
            }
        }
        assert!(
            offenders.is_empty(),
            "route every production thread through the worker primitives \
             (spawn_detached/spawn_guarded/spawn_notify, or spawn_named for a handle an owner \
             joins) so a spawn refusal or panic can't strand a latch/result — raw \
             thread::spawn/Builder is allowed only in a worker.rs\n{}",
            offenders.join("\n")
        );
    }

    // ── convention regression: no Instant - Duration in production code ────────────────────────
    //
    // On Windows an `Instant` is a `QueryPerformanceCounter` reading whose zero is SYSTEM BOOT, so
    // `Instant::now() - Duration::from_secs(60)` panics for the first minute of every uptime — and
    // the tray is launched by a logon scheduled task, which is exactly then. The seed-a-stale-stamp
    // idiom these sites all wanted is `neuron::timing::ago`, which clamps to the clock origin
    // instead of overflowing.
    //
    // `Duration - Duration` is banned by the same rule, deliberately: it panics on overflow too,
    // and `checked_sub` is the honest spelling there as well. No exemptions — `timing.rs` itself
    // uses `checked_sub` and so passes on its own merits.
    #[test]
    fn no_instant_minus_duration_in_production_code() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&crates_dir) {
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    collect_rs_files(&src, &mut files);
                }
            }
        }
        assert!(
            files.len() > 50,
            "the workspace crate sweep under {} found only {} .rs file(s) — path resolution is broken",
            crates_dir.display(),
            files.len(),
        );

        let mut offenders = Vec::new();
        for file in &files {
            for (line, pat) in instant_minus_duration(file) {
                offenders.push(format!("{}:{line} ({pat})", file.display()));
            }
        }
        assert!(
            offenders.is_empty(),
            "seed backdated stamps with neuron::timing::ago(d) (or checked_sub) — subtracting a              Duration panics when the process is younger than the offset, which on Windows means              every boot
{}",
            offenders.join("
")
        );
    }

    /// `file:line` for every `Instant::now() - Duration`-shaped subtraction in `path`'s production
    /// region. Same whitespace-collapse + `//`-strip treatment as [`bare_poison_unwraps`], so a
    /// chain wrapped across lines is still caught and a doc comment naming the pattern is not.
    /// Matches the two spellings that reach the panicking `Sub` impls: `Instant::now()-` (the
    /// literal landmine) and `-Duration::from` (a backdated stamp off an `Instant` or `Duration`
    /// variable, e.g. `now - Duration::from_secs(10)`).
    fn instant_minus_duration(path: &Path) -> Vec<(usize, &'static str)> {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let production = strip_test_region(&content);

        let mut haystack = String::with_capacity(production.len());
        let mut line_at: Vec<usize> = Vec::with_capacity(production.len());
        for (i, line) in production.lines().enumerate() {
            let code = code_only(line);
            for ch in code.chars().filter(|c| !c.is_whitespace()) {
                haystack.push(ch);
                line_at.push(i + 1);
            }
        }

        let mut hits = Vec::new();
        for needle in ["Instant::now()-", "-Duration::from"] {
            let mut start = 0;
            while let Some(pos) = haystack[start..].find(needle) {
                let abs = start + pos;
                hits.push((line_at.get(abs).copied().unwrap_or(0), needle));
                start = abs + 1;
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits
    }

    /// `file:line` for every raw `thread::spawn(` or `thread::Builder` (with or without a `std::`
    /// prefix) in `path`'s production region. Whitespace-collapsed first (mirrors
    /// `bare_poison_unwraps`), so a call wrapped across lines is still caught; `//` line comments are
    /// stripped first so a doc comment that merely mentions the pattern (e.g. controls.rs's `/// let
    /// handle = std::thread::spawn`) can't false-positive. Matches the specific tokens
    /// `thread::spawn` and `thread::Builder` — NOT bare `.spawn(`, so `Command::spawn` (subprocess,
    /// e.g. the macro_host/purge sidecars) never trips this. There is no per-line exemption: the
    /// only allowed homes for raw thread creation are the `worker.rs` files, handled by the caller.
    /// Every place production code spawns a child process WITHOUT going through `neuron::ipc`.
    ///
    /// A subprocess with no deadline is the one thing on this project that can wedge a process
    /// forever: `Command::status()` waits for a child that never exits, `output()` waits for pipes a
    /// hung child never closes, and on Linux the tools here include a compositor, a session bus and a
    /// shell — all of which have been observed to stop answering. Three startup paths did exactly this
    /// (`gnome-extensions info` on the main thread before the event loop, `systemctl --user
    /// is-enabled` from the UI, `systemctl --user stop` in the purge arm) while `neuron::ipc`'s module
    /// doc claimed every call goes through it. Nothing enforced the claim: this repo has source sweeps for
    /// raw `thread::spawn` and bare `PoisonError::unwrap`, and none for `Command`.
    fn raw_command_spawns(path: &Path) -> Vec<usize> {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let production = strip_test_region(&content);

        // The construction itself is not the problem — `ipc::run` builds a `Command` too. What matters is
        // that the child is WAITED on by hand, so the sweep looks for the two waiting calls.
        let raw_lines: Vec<&str> = production.lines().collect();
        let mut haystack = String::with_capacity(production.len());
        let mut line_at: Vec<usize> = Vec::with_capacity(production.len());
        for (i, line) in raw_lines.iter().enumerate() {
            let code = match line.find("//") {
                Some(idx) => &line[..idx],
                None => *line,
            };
            for ch in code.chars().filter(|c| !c.is_whitespace()) {
                haystack.push(ch);
                line_at.push(i + 1);
            }
        }

        let mut hits = Vec::new();
        for needle in [".status()", ".wait()", ".wait_with_output()", ".output()"] {
            let mut start = 0;
            while let Some(pos) = haystack[start..].find(needle) {
                let abs = start + pos;
                let line = line_at.get(abs).copied().unwrap_or(0);
                // A wait that is not on a `Command` — a `JoinHandle::wait` does not exist, but a
                // `Child` produced by something other than a spawn site does.
                if looks_like_a_child_wait(&haystack, abs) {
                    hits.push(line);
                }
                start = abs + 1;
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits
    }

    /// Is the wait at `abs` the hand-wait for a child this code spawned? True when the same statement
    /// chain that holds the wait also holds a `Command`, which is what a `Command::new(..).status()`
    /// looks like once whitespace is squeezed out.
    fn looks_like_a_child_wait(haystack: &str, abs: usize) -> bool {
        // Look back over the statement: up to the previous `;` or `{`, which is as far as a chained
        // builder reaches in practice.
        let start = haystack[..abs].rfind([';', '{']).map_or(0, |at| at + 1);
        let statement = &haystack[start..abs];
        statement.contains("Command::new") || statement.contains(".spawn()")
    }

    fn bare_thread_spawns(path: &Path) -> Vec<usize> {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        let production = strip_test_region(&content);

        let raw_lines: Vec<&str> = production.lines().collect();
        let mut haystack = String::with_capacity(production.len());
        let mut line_at: Vec<usize> = Vec::with_capacity(production.len());
        for (i, line) in raw_lines.iter().enumerate() {
            let code = match line.find("//") {
                Some(idx) => &line[..idx],
                None => *line,
            };
            for ch in code.chars().filter(|c| !c.is_whitespace()) {
                haystack.push(ch);
                line_at.push(i + 1);
            }
        }

        let mut hits = Vec::new();
        for needle in ["thread::spawn(", "thread::Builder"] {
            let mut start = 0;
            while let Some(pos) = haystack[start..].find(needle) {
                let abs = start + pos;
                hits.push(line_at.get(abs).copied().unwrap_or(0));
                start = abs + 1;
            }
        }
        hits.sort_unstable();
        hits.dedup();
        hits
    }

    // ── convention regression: every clipboard critical section is serialized ──────────────────
    //
    // 2026-07: a Win32 clipboard use-after-free was fixed by routing every `OpenClipboard`...
    // `CloseClipboard` window through ONE process-wide lock (`neuron::clipboard::clipboard_guard`)
    // — two threads racing `CloseClipboard` against a `GlobalLock` scan is a real, previously-hit
    // heap corruption, not theoretical. `pocket.rs` originally ran a SECOND, independent critical
    // section that skipped the lock: the exact structural shape that produced the original bug,
    // just in a different file. The fix generalized: `clipboard_guard()` moved to its own module
    // (`neuron-core/src/clipboard.rs`) so every caller — `macros/context.rs`, `pocket.rs`,
    // `action.rs`'s ghost-paste — shares it.
    //
    // This is a pragmatic, not a control-flow-precise, check (mirrors the worker-spawn sweep):
    // a NEW file calling `OpenClipboard(` is caught by the allowlist alone (not being on it is an
    // offense by itself); an allowlisted file is additionally required to reference
    // `clipboard_guard(` somewhere, so ripping out the guard call without deleting the file from
    // the allowlist still trips this.
    #[test]
    fn every_clipboard_open_is_serialized() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&crates_dir) {
            for entry in entries.flatten() {
                let src = entry.path().join("src");
                if src.is_dir() {
                    collect_rs_files(&src, &mut files);
                }
            }
        }
        assert!(
            files.len() > 50,
            "the workspace crate sweep under {} found only {} .rs file(s) — path resolution is \
             broken (expected the whole workspace, hundreds of files)",
            crates_dir.display(),
            files.len(),
        );

        // The ONLY files permitted to open the clipboard directly. Each must ALSO reference the
        // shared guard (checked below) — this is a pure allowlist, no per-site exemption.
        let allowlisted = [
            crates_dir.join("neuron-core").join("src").join("clipboard.rs"),
            crates_dir.join("neuron-core").join("src").join("pocket.rs"),
        ];

        let mut offenders = Vec::new();
        for file in &files {
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            let production = strip_test_region(&content);
            if !production.contains("OpenClipboard(") {
                continue;
            }
            if !allowlisted.contains(file) {
                offenders.push(format!(
                    "{} calls OpenClipboard( but is not on the clipboard allowlist — route it \
                     through neuron::clipboard::clipboard_guard() and add it to the allowlist in \
                     testsupport.rs",
                    file.display()
                ));
                continue;
            }
            if !production.contains("clipboard_guard(") {
                offenders.push(format!(
                    "{} calls OpenClipboard( without referencing clipboard_guard() — every \
                     Open...Close window must hold the process-wide clipboard lock",
                    file.display()
                ));
            }
        }
        assert!(
            offenders.is_empty(),
            "every OpenClipboard critical section must be serialized through \
             neuron::clipboard::clipboard_guard() — see clipboard.rs's doc comment for why (a \
             second, unlocked critical section is the exact shape that produced a prior \
             use-after-free)\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn every_global_lock_is_bounded_by_global_size() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&crates_dir).expect("workspace crates directory") {
            let src = entry.expect("crate entry").path().join("src");
            if src.is_dir() {
                collect_rs_files(&src, &mut files);
            }
        }
        let allowlisted = [
            crates_dir.join("neuron-core").join("src").join("clipboard.rs"),
            crates_dir.join("neuron-core").join("src").join("pocket.rs"),
        ];
        let mut offenders = Vec::new();
        for file in &files {
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            let production = strip_test_region(&content);
            if !production.contains("GlobalLock(") {
                continue;
            }
            if !allowlisted.contains(file) {
                offenders.push(format!(
                    "{} calls GlobalLock( outside the clipboard/pocket allowlist",
                    file.display()
                ));
                continue;
            }
            if !production.contains("GlobalSize(") {
                offenders.push(format!(
                    "{} calls GlobalLock( without referencing GlobalSize( to bound the read",
                    file.display()
                ));
            }
        }
        assert!(
            offenders.is_empty(),
            "every GlobalLock critical section must bound memory reads with GlobalSize:\n{}",
            offenders.join("\n")
        );
    }

    // ── convention regression: every synthesized input call is arm-gated ────────────────────────
    //
    // All Windows synthesis, including intercept replay and teleport's foreground whisper,
    // reaches one arm-gated sink in neuron-core. An extra raw call fails this audit.
    // ── convention regression: a file that won't parse is never silently read as empty ──────────
    //
    // `gui.rules.toml`, `gestures.json`, `feel-intent.toml`, `badges.toml`, `board.toml` and macro
    // state all lost data the same way: a parse error became `unwrap_or_default()`, and the next
    // save wrote the empty value over the user's file. Config goes through `SalvageLoad`, a strict
    // loader, or `salvage::read_preserving`. A read-only lenient load is allowed by name below.
    #[test]
    fn no_file_parse_falls_back_to_a_default_unseen() {
        const READ_ONLY: &[(&str, &str)] = &[
            ("authoring.rs", "fn load_rules_in"), // display only; every mutator uses try_load_rules_in
            ("setup.rs", "fn badges_table"),        // dump only; nothing saves from it
        ];
        let root = workspace_root();
        let mut files = Vec::new();
        for entry in std::fs::read_dir(root.join("crates")).expect("workspace crates directory") {
            let src = entry.expect("crate entry").path().join("src");
            if src.is_dir() {
                collect_rs_files(&src, &mut files);
            }
        }
        let mut found = Vec::new();
        let mut allowed_seen = vec![false; READ_ONLY.len()];
        for file in &files {
            let Ok(content) = std::fs::read_to_string(file) else { continue };
            let production = strip_test_region(&content);
            for (at, _) in production.match_indices("from_str") {
                // the parse's statement (on to the next `;`) falls back to a default, in a function
                // that reads a file (from its `fn` to that point)
                let fn_start = production[..at].rfind("fn ").unwrap_or(0);
                let end = production[at..].find(';').map_or(production.len(), |i| at + i);
                let reads_a_file = production[fn_start..end].contains("read_to_string")
                    || production[fn_start..end].contains("fs::read(");
                if !(reads_a_file && production[at..end].contains("unwrap_or_default()")) {
                    continue;
                }
                let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let func = production[..at].rfind("fn ").map_or("", |i| {
                    let line_end = production[i..].find('(').map_or(i, |j| i + j);
                    &production[i..line_end]
                });
                if let Some(i) = READ_ONLY.iter().position(|(f, fun)| *f == name && func == *fun) {
                    allowed_seen[i] = true;
                    continue;
                }
                found.push(format!("{}: {func}", file.display()));
            }
        }
        assert!(
            found.is_empty(),
            "a file parse that turns an error into a default (and loses the file on the next save):\n{}",
            found.join("\n")
        );
        // Each allowed loader must still be detected: proves the scan works, and drops stale entries.
        for ((f, fun), seen) in READ_ONLY.iter().zip(allowed_seen) {
            assert!(seen, "{f}: {fun} is no longer a lenient file parse; drop it from READ_ONLY");
        }
    }

    #[test]
    fn every_input_synth_call_is_arm_gated() {
        let root = workspace_root();
        let crates_dir = root.join("crates");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&crates_dir).expect("workspace crates directory") {
            let src = entry.expect("crate entry").path().join("src");
            if src.is_dir() {
                collect_rs_files(&src, &mut files);
            }
        }
        assert!(
            files.len() > 20,
            "the workspace sweep under {} found only {} .rs file(s) — path resolution is broken",
            crates_dir.display(),
            files.len(),
        );

        let sink = crates_dir.join("neuron-core").join("src").join("action.rs");
        let mut calls = Vec::new();
        for file in &files {
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            let production = strip_test_region(&content);
            for (offset, _) in production.match_indices("SendInput(") {
                let line = &production[production[..offset].rfind('\n').map_or(0, |n| n + 1)..offset];
                if line.trim_start().starts_with("//") { continue; }
                calls.push(file.clone());
                if file == &sink {
                    let start = production.find("fn send_gated(").expect("checked sink exists");
                    let body = &production[start..production[start..].find("\n}").map(|n| start + n).expect("sink ends")];
                    // The gate opens disarmed only for an owed release: the release of a press this
                    // sink sent while armed, so a disarm mid-hold can't strand a key down.
                    assert!(
                        body.contains("if !(input_armed() || owed_release) || inputs.is_empty()") && body.contains("SendInput("),
                        "the only Win32 synthesis sink must check the arm gate before calling SendInput"
                    );
                    assert_eq!(
                        production.matches("send_gated(inputs, true)").count(),
                        1,
                        "only send_owed_release may open the gate, and only for a release"
                    );
                }
            }
        }
        assert_eq!(calls, vec![sink], "exactly one raw SendInput call is allowed, in the checked core sink");
    }
}

// ── persistence audit: no GUI save path writes outside the executable/run directory ───────────
//
// Two layers:
//   1. DERIVATION — every config path helper this crate + neuron-core expose resolves UNDER
//      `neuron::runroot::run_root()` (the shared anchor of the two binaries; NEURON_RUN_DIR when
//      set, else the exe's directory). Pins each helper's contract so a future change that swaps
//      in a different anchor (the CWD again, `dirs::config_dir()` / `%APPDATA%`) fails loudly
//      here instead of shipping the app/CLI config split all over again.
//   2. BEHAVIORAL SAMPLE — under `cwd_guard` (which pins NEURON_RUN_DIR to a private temp dir),
//      run one real save through two independent save paths (prefs + the editor's GUI-rules
//      sidecar) and confirm the files landed under the pinned run root.
//
// NOT COVERED here, on purpose (not invented):
//   * the bundled Python interpreter's on-disk extraction dir
//     (`neuron::macros::pyruntime`'s `runtime_base()`, under `dirs::data_local_dir()`) IS a
//     genuine absolute, outside-run-root path — but it materializes a shipped INTERPRETER BINARY,
//     never a GUI save, so it's outside this audit's scope by the brief's own wording ("no GUI
//     SAVE path"). Noted, not asserted against.
#[cfg(test)]
mod persistence_audit {
    use super::cwd_guard;
    use std::path::Path;

    /// A config path helper's result must live under the run root — the shared anchor both
    /// binaries resolve config against.
    fn assert_under_run_root(label: &str, p: &Path) {
        let root = neuron::runroot::run_root();
        assert!(
            p.starts_with(&root),
            "{label} resolved to {} which is OUTSIDE the run root {}",
            p.display(),
            root.display()
        );
    }

    /// DERIVATION layer: every path-deriving fn found across neuron-app + neuron-core (prefs,
    /// bindings, cast, feel, profile/apps/profiles-dir, gestures, macro scripts, auto device
    /// defs, backups via the run root, strokes, the crash log).
    #[test]
    fn every_known_config_path_helper_resolves_under_the_run_root() {
        // Pin the run root so the assertion is against a known anchor (and the exe-dir fallback
        // can't race another test's NEURON_RUN_DIR override — the guard holds the global lock).
        let _g = cwd_guard("persistence_audit_derivation");

        assert_under_run_root("prefs::Prefs::path (app.toml)", &crate::prefs::Prefs::path());
        assert_under_run_root(
            "editor::gui_rules_path (profiles/gui.rules.toml)",
            &crate::editor::gui_rules_path(),
        );
        assert_under_run_root(
            "flight::crash_log_path (neuron-crash.log)",
            &crate::flight::crash_log_path(),
        );
        assert_under_run_root(
            "strokelab::strokes_dir (strokes/)",
            &crate::strokelab::strokes_dir(),
        );
        assert_under_run_root(
            "neuron::bindings::Bindings::path (bindings.toml)",
            &neuron::bindings::Bindings::path(),
        );
        assert_under_run_root(
            "neuron::cast::CastConfig::path (cast.toml)",
            &neuron::cast::CastConfig::path(),
        );
        assert_under_run_root(
            "neuron::feel::FeelConfig::path (feel.toml)",
            &neuron::feel::FeelConfig::path(),
        );
        assert_under_run_root(
            "neuron::profile::AppRules::path (apps.toml)",
            &neuron::profile::AppRules::path(),
        );
        assert_under_run_root(
            "neuron::profile::profiles_dir (profiles/)",
            &neuron::profile::profiles_dir(),
        );
        assert_under_run_root(
            "neuron::profile::Profile::path (profiles/<name>.toml)",
            &neuron::profile::Profile::path("audit-probe"),
        );
        assert_under_run_root(
            "neuron::gesture::Vault::path (gestures.json)",
            &neuron::gesture::Vault::path(),
        );
        assert_under_run_root(
            "neuron::macros::macro_host::macros_dir (macros/scripts)",
            &neuron::macros::macro_host::macros_dir(),
        );
        assert_under_run_root(
            "neuron::synth::auto_def_path (devices/auto/<dialect>-<pid>.toml)",
            &neuron::synth::auto_def_path("razer", 0x00ab),
        );
    }

    /// BEHAVIORAL SAMPLE: one real save on two independent paths (prefs, and the editor's GUI
    /// rules sidecar), under a pinned temp run root — the files must appear THERE.
    #[test]
    fn a_real_save_lands_under_the_pinned_run_root() {
        let _g = cwd_guard("persistence_audit");

        let status = crate::prefs::set_start_minimized(true);
        assert!(
            !status.to_lowercase().contains("failed"),
            "prefs save reported failure: {status}"
        );
        assert!(
            crate::prefs::Prefs::path().exists(),
            "app.toml did not appear under the pinned run root after set_start_minimized"
        );

        crate::editor::save_gui_rules(&[])
            .expect("gui rules save must succeed under a writable temp run root");
        assert!(
            crate::editor::gui_rules_path().exists(),
            "profiles/gui.rules.toml did not appear under the pinned run root after save_gui_rules"
        );
    }
}
