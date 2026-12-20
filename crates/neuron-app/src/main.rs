// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::float_cmp, clippy::drop_non_drop, clippy::field_reassign_with_default))]
// The app compiles Windows overlay and desktop seams on Linux so shared UI code can use
// the same types. Those dormant seam methods are checked by the compiler there.
#![cfg_attr(target_os = "linux", allow(dead_code))]

//! Neuron resident app — the ONE long-lived process. Tray-resident: the Slint event loop runs
//! with NO window shown; the main window is built once before the event loop, may start hidden,
//! and is hidden on close while its handle/glue are retained. The tray menu
//! is the 90% surface; global hotkeys drive the quick toggles. Everything talks to neuron-core
//! through direct typed Rust calls — no IPC.
//!
//! Architecture:
//!   * `slint::run_event_loop()` keeps the process alive even with zero windows.
//!   * a Slint `Timer` on the UI thread drains tray + hotkey events (their crossbeam channels)
//!     and keeps the cheap truths honest (tray menu, ARMED pill, status-line freshness).
//!   * `glue` binds every `State` callback to the `Runtime` and refreshes the view models.
//!   * the `Runtime` lives behind the retained window; tray quick-actions act through the
//!     same `State` callbacks the UI uses — without yanking the window over the user's game.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
#[cfg(target_os = "linux")]
mod bridge_enable;
#[cfg(target_os = "linux")]
mod layer_shell;
#[cfg(target_os = "linux")]
mod overlay_region_linux;
mod beacon;
mod bugreport;
mod binding_list;
mod buttonfw;
mod capture;
mod chroma_lab;
#[cfg(windows)]
mod chroma_setup;
mod control;
mod dialweave;
mod dispatch;
mod editor;
mod filedlg;
mod flight;
mod glance;
mod glue;
mod light_metadata;
mod light_render;
mod hidwatch;
mod host;
mod knockback;
mod macrokeys;
mod mark;
mod mic;
mod migrate;
mod notifs;
mod overlay;
mod prefs;
mod lat_log;
mod prof_log;
mod ui_prof;
#[cfg(windows)]
mod purge;
#[cfg(target_os = "linux")]
mod purge_linux;
mod raster;
mod reconcile;
mod runtime;
mod sound;
mod strokelab;
mod surface;
mod undo;
mod updater;
mod shutdown;
mod teleport;
mod tour;
mod tray;
// Slint expands this module from generated Rust outside our source lint policy.
#[allow(warnings, clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo)]
mod ui;
mod weave;
mod whiteboard;
mod wm;
mod worker;

#[cfg(test)]
mod apptest;
#[cfg(test)]
mod uifit;
#[cfg(test)]
mod uilint;

#[cfg(test)]
mod testsupport;

#[cfg(test)]
mod readme_shots;

use slint::ComponentHandle;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tray::{Tray, TrayAction, TraySnapshot};
use ui::{AppWindow, State};

/// Holds the retained window + its installed glue. Close hides the window; Open shows it again.
/// The LIVE dispatch runtime lives here too — it is created once, on the real app-run path, and
/// survives window close/reopen (the device-event loop must keep firing remaps even with no window).
struct Resident {
    window: Option<AppWindow>,
    shared: Option<glue::SharedRt>,
    live: Option<dispatch::LiveRuntime>,
    ui_profile: Option<slint::Timer>,
}

fn effect_names(st: &State) -> Vec<String> {
    use slint::Model;
    st.get_effects().iter().map(|effect| effect.name.to_string()).collect()
}

/// Resolve process authority before any startup path can restore a device stream.
fn initial_runtime_mode(safe: bool) -> neuron::safety::RuntimeMode {
    if safe {
        neuron::safety::RuntimeMode::Observe
    } else {
        // Keep input disarmed until the GUI is ready to start live dispatch.
        neuron::safety::RuntimeMode::Device
    }
}

/// Classify a status line onto the signal grammar. This runs on every text change and is the
/// only authority for `status-kind`: "err" (consequence: a real failure), "listen" (neuron is
/// waiting on the user), "note" (provisional: paused, unsaved, a nudge), else "info".
fn status_kind(text: &str) -> &'static str {
    // ASCII lowering keeps byte offsets, so `orig` still says where a CamelCase word starts
    let t = text.to_ascii_lowercase();
    let orig = text.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    // a word starts or ends at byte `i`: not inside a name like `my_error_app.exe`, but at the
    // seam of a Debug-printed `WriteFailed` / `HidError`
    let seam = |i: usize| i == 0 || i == orig.len() || !is_ident(orig[i - 1]) || !is_ident(orig[i])
        || (orig[i - 1].is_ascii_lowercase() && orig[i].is_ascii_uppercase());
    let has_phrase = |needle: &str| {
        let nb = needle.as_bytes();
        let check_left = nb.first().is_some_and(u8::is_ascii_alphanumeric);
        let check_right = nb.last().is_some_and(u8::is_ascii_alphanumeric);
        let mut from = 0;
        while let Some(rel) = t[from..].find(needle) {
            let start = from + rel;
            let end = start + nb.len();
            let left_ok = !check_left || seam(start);
            // "errors", "declined" and friends: a plural or past ending still ends the word
            let right_ok = !check_right || seam(end)
                || ["s", "es", "ed", "d"].iter().any(|s| t[end..].starts_with(s) && seam(end + s.len()));
            if left_ok && right_ok {
                return true;
            }
            from = start + 1;
        }
        false
    };
    let has = |needles: &[&str]| needles.iter().any(|n| has_phrase(n));
    if has(&[
        "failed",
        "invalid",
        "error",
        "internal stall",
        "couldn't",
        "declined",
        "unknown effect",
        "is gone",
    ]) {
        "err"
    } else if has(&["a macro is asking", "hold your trigger"]) {
        "listen"
    } else if has(&[
        "[gated]",
        "a trigger first",
        "writes paused",
        "not saved",
        "no device",
        "no profile",
        "required",
        "already exists",
        "recovered from a crash",
    ]) {
        "note"
    } else {
        "info"
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn should_raise_priority_class(class: u32) -> bool {
    // Windows BELOW_NORMAL_PRIORITY_CLASS (0x4000) and IDLE_PRIORITY_CLASS (0x0040)
    matches!(class, 0x0000_4000 | 0x0000_0040)
}

#[cfg(windows)]
fn normalize_process_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetPriorityClass, ProcessMemoryPriority, SetPriorityClass,
        SetProcessInformation, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL,
        NORMAL_PRIORITY_CLASS,
    };
    // SAFETY: `GetCurrentProcess` returns the current process pseudo-handle and the
    // priority-class/memory-priority APIs copy plain scalar arguments by value/reference.
    unsafe {
        let proc = GetCurrentProcess();
        let class = GetPriorityClass(proc);
        if should_raise_priority_class(class)
            && SetPriorityClass(proc, NORMAL_PRIORITY_CLASS) != 0
        {
            flight::trace("life", "raised process priority from below-normal to normal", 0);
        }
        let mem = MEMORY_PRIORITY_INFORMATION {
            MemoryPriority: MEMORY_PRIORITY_NORMAL,
        };
        let _ = SetProcessInformation(
            proc,
            ProcessMemoryPriority,
            (&raw const mem).cast::<core::ffi::c_void>(),
            std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
    }
}

fn arm_live_dispatch(safe: bool, input_supported: bool) -> bool {
    input_supported && !safe
}

/// A launch through a `neuron://` link: the URL is the first argument, and it is data. Whatever else
/// a crafted link might smuggle onto the command line is never read as a flag.
fn link_launch() -> bool {
    std::env::args().nth(1).is_some_and(|a| a.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("neuron:")))
}

/// A command-line flag, unless this is a link launch.
fn flag(name: &str) -> bool {
    !link_launch() && std::env::args().any(|a| a == name)
}

/// Hand a share on the command line to the inbox: a `neuron://` link (the code rides in it) or a
/// `.neuronshare` file, read bounded. Nothing is decoded into the app from here.
fn post_shares_from_args() {
    // a link launch carries one share, in its URL; nothing after it is read
    let args: Vec<String> = std::env::args().skip(1).take(if link_launch() { 1 } else { usize::MAX }).collect();
    for arg in args {
        let posted = if neuron::share::holds_share(&arg) {
            neuron::share::post_to_inbox(&arg)
        } else if std::path::Path::new(&arg).extension().is_some_and(|x| x.eq_ignore_ascii_case(neuron::share::FILE_EXTENSION)) {
            let text = match std::fs::File::open(&arg).map_err(|e| e.to_string())
                .and_then(|file| neuron::share::read_text(file).map_err(|e| e.to_string()))
            {
                Ok(text) => text,
                Err(e) => {
                    eprintln!("neuron-app: couldn't open {arg}: {e}");
                    continue;
                }
            };
            // opened as a share, so even one that won't read goes through, for the app to say why
            neuron::share::post_file_to_inbox(&text)
        } else {
            continue;
        };
        if let Err(e) = posted {
            eprintln!("neuron-app: {e}");
        }
    }
}

/// Standard output and error, when they are pipes, go through pipes of neuron's own that a thread
/// drains into the originals. A launcher that closes its end then costs only the output: written
/// straight to its pipe, every later `eprintln!` would panic (std panics when a print fails) and
/// take its thread with it, the shutdown that hands devices back included. std looks the handle up
/// on every write, so swapping it here covers every print after this call.
#[cfg(windows)]
fn shield_std_pipes() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, ReadFile, WriteFile, FILE_TYPE_PIPE};
    use windows_sys::Win32::System::Console::{GetStdHandle, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::Pipes::CreatePipe;
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: reads this process's own standard-handle slot.
        let original = unsafe { GetStdHandle(id) };
        if original.is_null() || original == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: `original` is a live standard handle, checked just above.
        if unsafe { GetFileType(original) } != FILE_TYPE_PIPE {
            continue;
        }
        let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: both out-pointers are valid locals; null security attributes make the handles
        // non-inheritable, and 0 asks for the default buffer size.
        if unsafe { CreatePipe(&raw mut read, &raw mut write, std::ptr::null(), 0) } == 0 {
            continue;
        }
        // Handles cross into the thread as integers: a HANDLE is a raw pointer and not Send.
        let (read_h, original_h) = (read as usize, original as usize);
        let drained = crate::worker::spawn_detached("neuron-stdio", move || {
            let (read, original) = (read_h as HANDLE, original_h as HANDLE);
            let mut buf = [0u8; 4096];
            let mut forwarding = true;
            loop {
                let mut n = 0u32;
                // SAFETY: `buf` outlives the call and `n` receives the count; synchronous read on a
                // pipe this thread alone reads.
                if unsafe { ReadFile(read, buf.as_mut_ptr(), buf.len() as u32, &raw mut n, std::ptr::null_mut()) } == 0 || n == 0 {
                    break;
                }
                if forwarding {
                    let mut done = 0u32;
                    // SAFETY: writes the `n` bytes just read from `buf`; once the original end is
                    // gone the output is dropped and the pipe keeps being drained.
                    forwarding = unsafe { WriteFile(original, buf.as_ptr(), n, &raw mut done, std::ptr::null_mut()) } != 0;
                }
            }
        });
        // SAFETY: `write` and `read` are the live handles CreatePipe returned; on failure both are
        // closed and the original handle stays in place.
        unsafe {
            if !drained || SetStdHandle(id, write) == 0 {
                CloseHandle(write);
                if !drained {
                    CloseHandle(read);
                }
            }
        }
    }
}


/// Why the focused app is unknown, when it is: on Linux the answer needs a small agent —
/// and which agent depends on the desktop. The hint is therefore built from what this
/// session IS and what IS answering, never from a hard-coded desktop name: the desktop
/// module knows what each family can be told, and this only adds the two states that are
/// about neuron's own bundled agent (installed-but-not-loaded, XWayland-only coverage).
#[cfg(target_os = "linux")]
pub(crate) fn focus_hint() -> String {
    let provider = neuron::desktop::focus_provider();
    if provider != neuron::desktop::NONE && provider != neuron::desktop::X11 {
        return String::new();
    }
    let session = neuron::desktop::Session::detect();
    let bridge_installed = bridge_enable::bridge_installed();
    const RELOGIN: &str =
        "the bridge is installed but not running — GNOME loads extensions at shell start, so log out and back in";
    const XWAYLAND_ONLY: &str =
        "XWayland windows only — an agent for this desktop adds its native windows";
    if session == neuron::desktop::Session::X11 {
        return String::new(); // EWMH sees everything here; nothing to explain
    }
    match provider {
        // Something IS answering, but only for XWayland clients: the truth is partial, and the
        // user deserves to know which half works.
        neuron::desktop::X11 => {
            if bridge_installed { RELOGIN.into() } else { XWAYLAND_ONLY.into() }
        }
        // Nothing is answering: name the agent THIS desktop would need.
        _ => session.agent_hint().to_string(),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn focus_hint() -> String {
    String::new()
}

fn main() {
    #[cfg(windows)]
    shield_std_pipes();
    if flag("--shutdown-existing") {
        std::process::exit(i32::from(!shutdown::signal_existing()));
    }
    if std::env::var_os("NEURON_LIGHT_BENCH").is_some() {
        if let Err(error) = light_render::render_latency_bench() {
            eprintln!("neuron lighting benchmark failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    // One-shot launches (self-test harnesses, the Synapse purge/scan) do their job and exit:
    // they neither take the instance slot nor count as a start of an updated version. Decided
    // HERE, before the single-instance guard below, so a one-shot launched while the resident
    // app is running still runs instead of handing over and exiting.
    let respawned = flag("--respawned");
    let elevated_purge = flag("--purge-synapse");
    let one_shot = elevated_purge
        || ["--weave-proof", "--notif-proof", "--scan-synapse"].into_iter().any(flag);
    // A share opened from outside (a `neuron://` link, a .neuronshare file) posts to the run
    // root's inbox FIRST — a second launch on Linux exits at the resident probe below, and
    // the share it carried must already be waiting for the running copy.
    if !one_shot {
        post_shares_from_args();
    }
    #[cfg(windows)]
    let shutdown_listener = match shutdown::Listener::new() {
        Ok(listener) => Some(listener),
        Err(err) => {
            eprintln!("neuron-app: graceful shutdown listener unavailable: {err}");
            None
        }
    };
    #[cfg(not(windows))]
    let shutdown_listener = if one_shot {
        None
    } else {
        // A second instance is not a warning to print and then ignore: two residents means two dispatch
        // engines, two tray icons, and two uinput writers, so every remap lands TWICE on the desktop —
        // exactly the kind of "is this a bug?" report the product exists to prevent. The probe is the
        // same ping the takeover path already trusts, so the answer is not "the file exists" but
        // "someone is bound and answering". A confirmed resident is handed the job (focused via its own
        // tray) and this process exits before any device is touched; an unbound endpoint is the
        // ordinary first-instance case and startup continues.
        // A crash respawn is the legitimate successor, not a rival: its predecessor is dying
        // (that is why it respawned), and its listener may still answer a ping for the few
        // milliseconds the fault handler takes to breadcrumb and exit. Exempt it, or the
        // respawn hands over to the corpse and is lost.
        if !respawned && shutdown::resident_answers() {
            // Hand over properly: ask the resident to show its window (a desktop double-click
            // must surface the app, not silently exit into the void).
            let _ = shutdown::request_show_existing();
            eprintln!("neuron-app: an instance is already running for this session — handing over to it");
            std::process::exit(0);
        }
        let listener = shutdown::Listener::new();
        // Said out loud, because a silent failure here is invisible in exactly the way that hurts: this
        // instance runs fine and simply cannot be asked to quit by the next one. The Windows arm above
        // reports the same fact the same way.
        if !listener.is_bound() {
            // A dead bind is not "no resident" — it is "someone else won the bind", which is the
            // check-then-bind race: two instances starting together both pass `resident_answers()`
            // (no socket bound yet), then exactly one wins `bind` and the loser lands here. The loser
            // re-probes: a resident answering means hand over and exit, and only a silent endpoint
            // means continue unbound. Without the re-probe the loser runs on as a second resident —
            // two dispatch engines, two uinput writers, every remap landing twice.
            if !respawned && shutdown::resident_answers() {
                let _ = shutdown::request_show_existing();
                eprintln!("neuron-app: an instance is already running for this session — handing over to it");
                std::process::exit(0);
            }
            eprintln!(
                "neuron-app: no shutdown endpoint — another instance is already running, or this session has no \
                 runtime dir; --shutdown-existing will not reach this one"
            );
        }
        Some(listener)
    };
    // SIGTERM/SIGINT must reach the teardown contract, not skip it. Session end, `systemctl --user
    // stop` and the autostart unit's own stop all send SIGTERM, whose default action kills the process
    // on the spot — devices left in driver mode, a keyboard left remapped to private F13–F24 keys.
    // The updater's termination watcher (the ONE owner of those signals here) runs clean_exit
    // and quits the event loop, so the normal teardown still runs.
    #[cfg(not(windows))]
    crate::updater::install_termination_watcher();
    let safe = flag("--safe");
    let startup_mode = initial_runtime_mode(safe);
    neuron::safety::set_mode(startup_mode);
    // Config never depends on the process CWD: every Neuron runtime path resolves through
    // `neuron::runroot::run_root()` (NEURON_RUN_DIR, a marked portable package, or per-user data),
    // so an autostart from C:\Windows\System32
    // and a shell launch from anywhere read the SAME config. No cwd pin — the CWD stays the
    // user's, as any CLI-adjacent process should leave it.

    // FIRST, before ANY config read: carry a build-tree config universe forward. A self-built
    // install used to keep every profile/macro/gesture in `target\release`, where a routine
    // `cargo clean` destroys them (and the `backups/` safety net with them, since it lived in
    // there too). Copies once, never clobbers, no-ops afterwards. The elevated Synapse purge skips
    // it: an administrator process must not copy along paths a limited process can redirect.
    // ONE DEVICE OWNER per session. A second launch raises the running copy instead of starting
    // a rival that fights it for every device. Claimed before the update guard counts this start,
    // so a launch that only raised the running copy is never a failed start of a new version. A
    // crash respawn may start while its predecessor is still being torn down, so it waits longer.
    // Single-instance claim. On Windows this is the named mutex + show event. On Linux the
    // stub below always claims: the real guard there is the shutdown `Listener` bind +
    // `resident_answers()` probe at startup, which hands over before this point — so the
    // "showed the running copy" path is Windows-only, and Linux second launches simply exit.
    let instance = if one_shot {
        None
    } else {
        let wait = Duration::from_secs(if respawned { 30 } else { 3 });
        let Some(instance) = shutdown::Instance::claim(wait) else {
            eprintln!("neuron-app: already running in this session; showed the running copy instead");
            return;
        };
        Some(instance)
    };
    // Keep the bundled GNOME Desktop Bridge enabled if it is installed. Cheap, silent, and only ever
    // touches neuron's own extension — see the module for why that is safe to do without asking.
    #[cfg(target_os = "linux")]
    if !std::env::args().any(|a| a == "--no-desktop-bridge") {
        bridge_enable::ensure_enabled();
    }

    match if elevated_purge { Ok(None) } else { neuron::runroot::adopt_legacy_run_root() } {
        Ok(Some((from, to))) => {
            eprintln!("[neuron] carried config forward: {} -> {}", from.display(), to.display());
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("[neuron] config migration incomplete: {err}; leaving the app closed so it cannot write partial config");
            std::process::exit(1);
        }
    }
    // A just-installed version that keeps failing to start hands off to restoring the previous one,
    // before anything here touches a device.
    if !one_shot {
        // Publish the instance before checking recovery so the CLI can defer to this owner.
        neuron::livesync::publish_app_root();
        if updater::launch_guard() {
            return;
        }
    }

    // PROFILER (inert unless NEURON_PROFILE is set): 1 Hz hot-path counters + per-thread/sidecar
    // CPU to neuron_profile.log, so a "never stops" spin localizes to a counter or a thread.
    prof_log::start();
    // Latency reporting (NEURON_LATENCY=1) — the only way the hardware-side stages of the input
    // chain can be read, since no synthetic test can press a physical macro key. See `lat_log`.
    lat_log::start();

    // SELF-TEST HARNESS: `neuron-app --weave-proof` renders every spellweaving material as actual ink
    // STROKES (a flowing stroke, a ring, a straight stroke) to PNGs in the run dir, then exits — so the
    // materials can be judged in their real ink form (the gallery only shows metaballs). No GUI/COM.
    if flag("--weave-proof") {
        weave::write_proof_sheets();
        return;
    }

    // SELF-TEST HARNESS: `neuron-app --notif-proof` drives the REAL notification engine + overlay
    // and dumps every composed frame to `<run-root>/_notif_proof/`, then exits. The entry/exit
    // animations are ~10 frames each and the surface is a click-through layered window, so this is
    // the only way to actually LOOK at them. No GUI/tray.
    if flag("--notif-proof") {
        notifs::write_proof_frames();
        return;
    }

    // SYNAPSE PURGE (elevated arm): the settings button relaunches us with `runas` + this flag when
    // it isn't already admin — Razer's services run as SYSTEM. This instance stops every Razer
    // service (so they can't respawn helpers) then terminates every Synapse process, then exits. No
    // GUI/COM/tray on this path.
    #[cfg(windows)]
    if flag("--purge-synapse") {
        purge::run_purge_and_log();
        return;
    }
    // The Linux twin: Synapse does not exist here; the purge contract is the openrazer scan
    // (report, stop the conflicting driver). Same one-shot shape — report and exit, no GUI.
    #[cfg(target_os = "linux")]
    if flag("--purge-synapse") {
        purge_linux::run_purge_and_log();
        return;
    }

    // SYNAPSE SCAN (non-destructive preview): enumerate the rat process tree + Razer services that a
    // purge WOULD evict, write them to `neuron-synapse-scan.log`, and exit. Kills nothing — used to
    // verify detection on a live machine. No GUI/COM/tray on this path.
    #[cfg(windows)]
    if flag("--scan-synapse") {
        purge::scan_and_log();
        return;
    }
    #[cfg(target_os = "linux")]
    if flag("--scan-synapse") {
        let report = purge_linux::conflict_report();
        purge_linux::write_scan_log(&report);
        println!("{report}");
        return;
    }

    flight::trim_crash_log();

    // CRASH LOGGER: capture every Rust panic (message + location + backtrace) to a file in the
    // run dir, plus the FLIGHT RECORDER's story of what led up to it, then chain to the default
    // hook. (Release builds unwind — see the workspace profile — so Drop guards run and
    // catch_unwind shells can contain a fault instead of the process dying.)
    {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(flight::crash_log_path())
            {
                let loc = info
                    .location().map_or_else(|| "?".into(), |l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
                let msg = info
                    .payload()
                    .downcast_ref::<&str>()
                    .map(std::string::ToString::to_string)
                    .or_else(|| info.payload().downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string panic>".into());
                let _ = writeln!(
                    f,
                    "[panic] {loc}\n        {msg}\n{}",
                    std::backtrace::Backtrace::force_capture()
                );
                flight::dump(&mut f);
            }
            default(info);
        }));
    }

    // ── NATIVE-FAULT BREADCRUMB + OS-LEVEL PHOENIX ────────────────────────
    // A native fault (an access violation, or a fail-fast raised inside an OS DLL — seen live:
    // CoreMessaging.dll 0xE0464645 on tray-open) never reaches the Rust panic hook: the process
    // just vanishes. Two answers, both at the OS layer:
    //   1. an UNHANDLED-EXCEPTION FILTER writes the exception code + address + the flight
    //      recorder's story to neuron-crash.log, then lets WER proceed — native deaths become
    //      diagnosable from OUR log, not just Event Viewer;
    //   2. RegisterApplicationRestart asks WINDOWS ITSELF to relaunch us after a crash or hang
    //      (the same mechanism browsers/Office use). The OS enforces the anti-crash-loop rule
    //      (only fires after 60s of uptime), we pass `--tray --respawned` so the relaunch comes
    //      back quietly and says what happened. A fault in a DLL we don't own becomes a blip:
    //      the tray icon returns, configs reload, and live dispatch re-arms.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
        };
        use windows_sys::Win32::System::Recovery::RegisterApplicationRestart;

        unsafe extern "system" fn seh_breadcrumb(info: *const EXCEPTION_POINTERS) -> i32 {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(crate::flight::crash_log_path())
            {
                let (code, addr) = unsafe {
                    if !info.is_null() && !(*info).ExceptionRecord.is_null() {
                        let r = &*(*info).ExceptionRecord;
                        (r.ExceptionCode, r.ExceptionAddress as usize)
                    } else {
                        (0, 0)
                    }
                };
                let _ = writeln!(f, "[native fault] code={code:#010x} addr={addr:#x}");
                flight::dump(&mut f);
            }
            0 // EXCEPTION_CONTINUE_SEARCH — WER (and the restart registration) still run
        }
        SetUnhandledExceptionFilter(Some(seh_breadcrumb));

        // PHOENIX — RESTART_NO_PATCH (4) | RESTART_NO_REBOOT (8): respawn on crash/hang only.
        // User-disablable (SYSTEM → RELIABILITY); the registration is a one-shot at startup, so the
        // preference is read here and takes effect from the next launch.
        if prefs::phoenix() {
            let cmd: Vec<u16> = "--tray --respawned\0".encode_utf16().collect();
            let _ = RegisterApplicationRestart(cmd.as_ptr(), 4 | 8);
        }
    }
    // The Linux phoenix — see `mod phoenix`.
    #[cfg(target_os = "linux")]
    phoenix::install();

    flight::trace("life", "app start", 0);

    // Move the historical task name and Run-key launcher into the current Limited task. The task
    // must never elevate this user-writable app and its RAW macros.
    #[cfg(windows)]
    {
        normalize_process_priority();
        autostart::migrate_legacy_task();
        autostart::migrate_legacy_run_key();
        autostart::repair_task_priority();
    }

    // ── POWER-THROTTLING OPT-OUT (Win11 background QoS) ───────────────────
    // When a fullscreen game has focus, Windows puts unfocused processes on
    // EcoQoS (efficiency cores, reduced speed) and — on Win11 — IGNORES their
    // timer-resolution requests, coarsening every `thread::sleep` to ~15.6ms.
    // This app IS a background process whose whole job is real-time while a
    // game runs: input dispatch, macro fire, and the paced device-lighting
    // writers all live on millisecond sleeps. Without this opt-out the host
    // writer blows its 33ms frame deadlines mid-game and lighting visibly
    // drops frames ("laggy in Overwatch, fine on the desktop" — diagnosed
    // live). ControlMask names both policies, StateMask 0 DISABLES them:
    // full-speed scheduling + honored timer resolution, game or no game. The
    // deliberate trade is a slightly less-eco idle; a resident input daemon
    // earns it.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetProcessInformation, ProcessPowerThrottling,
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast::<core::ffi::c_void>(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }

    // Establish the main thread's COM apartment as STA up front. winit (drag-and-drop / OLE)
    // requires STA; tray-icon and neuron-core's Core-Audio path both request MTA, and whichever
    // initializes COM first wins the apartment. Doing STA here means winit is satisfied, and the
    // later MTA requests return RPC_E_CHANGED_MODE (ignored by those crates) yet still function.
    #[cfg(windows)]
    unsafe {
        // Unify live windows, toast notifications, and Start Menu shortcuts under one AUMID.
        let aumid: Vec<u16> = "WofloLabs.Neuron\0".encode_utf16().collect();
        let _ = windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(aumid.as_ptr());
        windows_sys::Win32::System::Ole::OleInitialize(std::ptr::null_mut());
    }

    let resident = Rc::new(RefCell::new(Resident {
        window: None,
        shared: None,
        live: None,
        ui_profile: None,
    }));

    // Select before the first Slint window. Keep software compiled for hosts with no GPU context.
    select_renderer_backend();

    // Bring up the PROTOCOL HOST (if the CONNECTIONS pref opts in — default OFF)
    // before the window builds: `build_window` runs `restore_lighting`, and when
    // the host is active that saved lighting must flow through the arbiter (as
    // the animated base layer) rather than start an app-owned stream. This is
    // also what serves Chroma (54235, games) + OpenRGB (6742, tools). The SYSTEM
    // → CONNECTIONS card toggles it at runtime; `NEURON_HOST` env overrides for
    // dev. Best-effort: if it can't come up, the app streams lighting itself.
    host::start();

    // Build the window eagerly — WITHOUT showing it — so the LIVE dispatch loop has a stable
    // handle to post status into (the software renderer makes a hidden window's idle cost
    // negligible). Whether it shows is decided below, so a `--tray` boot never flashes a frame.
    if !build_window(&resident) {
        return;
    }

    // Seed the tray from the real resident runtime instead of a throwaway config load. The window is
    // still hidden, so tray-start remains headless while startup avoids duplicate runtime IO.
    let (profiles, effects, active, paused) = {
        let r = resident.borrow();
        let Some(shared) = r.shared.as_ref() else {
            return;
        };
        let s = shared.borrow();
        (
            s.rt.profiles
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
            s.rt.effects()
                .into_iter()
                .map(|(n, _, _)| n)
                .collect::<Vec<_>>(),
            s.rt.active_profile.clone(),
            neuron::writes::writes_paused(),
        )
    };
    let tray = match Tray::build(&profiles, &effects, &active, paused, false) {
        Ok(tray) => Rc::new(tray),
        Err(err) => {
            eprintln!("neuron-app: tray failed to start: {err}");
            return;
        }
    };
    {
        let wake_tray = tray.clone();
        let wake_resident = resident.clone();
        tray.install_wake(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for action in wake_tray.poll() {
                    handle_tray(&wake_resident, action);
                }
            }));
        });
    }

    // Hidden start is an AUTOSTART behaviour: `--tray` (the Run-key launch) honours the persisted
    // start-minimized preference. A deliberate double-click ALWAYS shows the window — a brand-new
    // user must never be greeted by nothing but a tray icon they don't know exists.
    // Seed lighting restore before any Slint callbacks can run.
    prefs::refresh_lighting_snapshot();
    let start_hidden = flag("--tray") && prefs::start_minimized();
    beacon::audio_cache::set_window_shown(!start_hidden);
    // An OS-relaunch after a crash announces itself honestly (and lands in the flight record).
    if respawned {
        flight::trace("life", "respawned after a crash", 0);
    }

    // ── START LIVE DISPATCH (the headline) ────────────────────────────────
    // The device-event runtime starts here, on the REAL app-run path only (never from a test —
    // tests construct State + glue but never reach main). A normal Windows launch arms input here
    // so tray remaps work after logon and after Windows crash recovery. `--safe` stays disarmed. The
    // loop installs the GamingMode hook and posts last-trigger/active-layer back to the UI.
    let input_supported = neuron::controls::live_input_available();
    let armed = arm_live_dispatch(safe, input_supported);
    // Build the weak handle + set the view inside a SHORT borrow, then start the worker and store it
    // in a SEPARATE borrow (the worker must not be created while a borrow of `resident` is held).
    let weak = {
        let r = resident.borrow();
        let Some(app) = r.window.as_ref() else {
            return;
        };
        let st = app.global::<State>();
        st.set_input_armed(armed);
        st.set_status_line(startup_status_line(safe, respawned, input_supported).into());
        app.as_weak()
    };
    // LiveRuntime holds both input gates disarmed while it verifies the stock-button baseline, then
    // mirrors the resulting gate before its worker can dispatch the first trigger.
    let live = dispatch::LiveRuntime::start(weak.clone(), armed);
    resident.borrow_mut().live = Some(live);

    // ── NOTIFICATION ENGINE ───────────────────────────────────────────
    // Register the confirmation sink (the core's structural one-way door) and hand its receiver to a
    // dedicated engine thread that owns its OWN overlay window. State-change confirmations from the
    // verified commit points (DPI / profile / polling / brightness / layer) flow here; the engine
    // gates them on the live prefs and renders the chosen card. The CORE model stays change-only (no
    // "announce" path in `confirm`); the ONE app-layer exception is a macro's own `neuron.notify()`
    // (the user's code talking), posted as a Kind::Macro card via `notifs::post_macro` onto this same
    // surface — the notif unification: everything informational is a card, only the ask wheel (which
    // you answer) stays a separate radial.
    {
        // ONE pipeline: the engine drains a single `Note` channel carrying confirmations, macro
        // notifies, AND the beacon's ask announcement (only the answer wheel stays a separate
        // surface). `confirm::set_sink` stays PURE — it still speaks `Confirmation`; a tiny forwarder
        // thread maps each into a `Note::Confirm`, so the core never learns the engine's enum.
        let (note_tx, note_rx) = std::sync::mpsc::sync_channel::<notifs::Note>(notifs::NOTE_QUEUE_CAP);
        notifs::set_note_sink(note_tx.clone()); // backs post_macro / post_ask / clear_ask
        let (conf_tx, conf_rx) = std::sync::mpsc::channel::<neuron::confirm::Confirmation>();
        neuron::confirm::set_sink(Some(conf_tx));
        crate::worker::spawn_detached("neuron-notif-fwd", move || {
            while let Ok(c) = conf_rx.recv() {
                match note_tx.try_send(notifs::Note::Confirm(c)) {
                    Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break, // the engine went away
                }
            }
        });
        crate::worker::spawn_detached("neuron-notif-engine", move || notifs::run(note_rx));
    }

    // ── HID EVENT LISTENER ────────────────────────────────────────────────
    // Listen for the device-pushed reports Synapse reads (onboard DPI/scroll-stage button → "now X")
    // and turn them into confirmations — so onboard changes earn a Neuron card, event-driven, no poll.
    // (NEURON_HIDWATCH=1 also dumps raw reports for decoding new devices.)
    // Install the weak handle FIRST — hidwatch's hardware-mute bridge posts onto the UI thread
    // through it from a reader thread that starts as soon as `hidwatch::start()` returns.
    glue::install_ui(weak.clone());
    hidwatch::start();
    // Standard-pad sources for controllers no HID path reaches (GameInput on Windows).
    neuron::pad::start_platform_sources();
    // Heal every configured device from the host's recorded feel intent at launch — the wake
    // triggers only cover sleep/wake while the app runs; a power-cycle that happened while the
    // app was down (the factory-DPI-restore incident, 2026-07-23) is only caught here.
    hidwatch::startup_reassert();

    // ── MACRO KEYS ────────────────────────────────────────────────────────
    // Put Razer keyboards into Driver Mode and read their vendor macro-key report (id 0x04), injecting
    // each held key as a bindable control — so dedicated macro keys (M1..M5/FN/…) work like any other.
    // Capability-driven + emergent: any Razer keyboard, however many macro keys (see macrokeys.rs).
    macrokeys::start();

    // ── CURTAIN LOOK ──────────────────────────────────────────────────
    // Teach the core curtain (the panic privacy screen) how to paint itself: the user's LIVE weave
    // material as procedural "signal" static. Core owns the mechanism (window / input / timing); this
    // hook owns the look, reading `live_material()` per frame so any material — current or future —
    // just works. Without this (CLI / tests) the curtain falls back to plain black.
    neuron::curtain::set_painter(Box::new(|f| {
        weave::material_static_bgra(&weave::live_material(), f.w, f.h, f.t, f.intensity)
    }));

    // WEAVE/BEACON service — the ONE owner of the cast trigger. While idle it is the LIVE
    // SPELLWEAVING watcher (hold trigger + flick/draw -> resolved through the cast engine ->
    // injected into the live dispatch Engine); when a macro asks (neuron.ask) the same thread
    // presents the binary radial instead (green=yes / red=no / vertical=pass). Live-path only,
    // like the dispatch runtime — tests never start it.
    // UPDATES — one sleeping worker: a check shortly after launch, then every ~12 h or on demand.
    updater::start(weak.clone());
    beacon::start(weak);

    // ── RECONCILER (Chunk B: mic-mute launch sync) ────────────────────────
    // Register every reconcile unit + start its worker now that hidwatch/beacon/dispatch have all
    // at least been asked to start, then fire the one launch-wide request. Each unit is itself
    // gated on its own `Readiness`-or-timeout, so it's correct even if a dependency signals before
    // or after this point — this just needs to run once, after everything above.
    glue::reconcile_setup();
    // The initial device enumeration finished long before here — `build_window` (line ~280) runs
    // `glue::install`, whose `refresh_devices` scans synchronously. State it as the fact it is, so a
    // unit that needs a real device list can wait on it rather than racing an empty registry.
    reconcile::signal_ready(reconcile::Readiness::DevicesScanned);
    reconcile::request(reconcile::Scope::All);

    if !start_hidden {
        show_window(&resident);
    }

    // Pump tray + hotkey events from the event loop, and keep the cheap truths honest each tick:
    // the LINK lamp, the ARMED pill (the gate is a process-global others can flip), the tray menu
    // (profiles/effects/checks), and the status line's freshness. Tray and hotkey actions wake
    // the UI directly, so this background refresh can use a slower cadence.
    let poll_tray = tray.clone();
    let poll_res = resident.clone();
    let timer = slint::Timer::default();
    // status-line freshness: (last text, when it appeared) — a readout that doesn't age is a lie.
    let status_seen: RefCell<(String, Instant)> = RefCell::new((String::new(), Instant::now()));
    // organ-stall surfacing: the name of the organ whose stall we've ALREADY dumped (so we dump
    // once per episode and never flood the flight ring that holds the diagnosis). None = armed.
    let stall_name: RefCell<Option<String>> = RefCell::new(None);
    // RELIABILITY panel freshness: refresh the uptime/heartbeats/crash readout ~1s (not every 60ms).
    let reliab_seen: RefCell<Instant> = RefCell::new(neuron::timing::ago(Duration::from_secs(2)));
    let slow_seen: RefCell<Instant> = RefCell::new(neuron::timing::ago(Duration::from_secs(2)));
    // CONNECTIONS event pokes: this consumer's last-seen host-bus stamp (each poller owns one so
    // two consumers can't swallow each other's wake-up).
    let host_events_seen: std::cell::Cell<u64> = std::cell::Cell::new(0);
    let tray_seen: RefCell<Instant> = RefCell::new(neuron::timing::ago(Duration::from_secs(2)));
    let status_tick_seen: RefCell<Instant> = RefCell::new(neuron::timing::ago(Duration::from_secs(2)));
    // VITALS pump edge-tracker: true once a `vitals` layer is live, so we FORCE a prompt read on the
    // rising edge (the surface just lit) and merely throttle-refresh after. false = no vitals surface up.
    let vitals_seen: RefCell<bool> = RefCell::new(false);
    // …and a ~1s steady-state gate so the pump enumerates at most ~1Hz while a vitals surface is up.
    let vitals_pump_seen: RefCell<Instant> = RefCell::new(neuron::timing::ago(Duration::from_secs(2)));
    let macro_catalog_seen = std::cell::Cell::new(false);
    // a share may be waiting from the launch that started this copy, or from a later one
    let inbox_due = std::cell::Cell::new(true);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        move || {
            if shutdown_listener.as_ref().is_some_and(shutdown::Listener::requested) {
                flight::trace("life", "graceful shutdown requested", 0);
                if let Err(err) = slint::quit_event_loop() {
                    eprintln!("neuron-app: failed to honor graceful shutdown: {err}");
                }
                return;
            }
            // ── ARMORED TICK ── a panic in this closure would unwind into winit's FFI and take
            // the whole event loop with it. Contain it: the fault is logged (panic hook + flight
            // ring) and the NEXT tick runs anyway — the heartbeat of the app must not be the
            // app's weakest point.
            let tick = std::panic::AssertUnwindSafe(|| {
                let _timing = ui_prof::Scope::new("resident_tick");
                let mut acted = false;
                for action in poll_tray.poll() {
                    acted = true;
                    handle_tray(&poll_res, action);
                }
                if shutdown_listener.as_ref().is_some_and(shutdown::Listener::show_requested)
                    || instance.as_ref().is_some_and(shutdown::Instance::show_requested)
                {
                    acted = true;
                    flight::trace("life", "window show requested (second launch)", 0);
                    show_window(&poll_res);
                    inbox_due.set(true);
                }
                let r = poll_res.borrow();
                let live = neuron::livesync::take();
                if !live.is_empty() {
                    apply_live_commands(r.window.as_ref(), r.shared.as_ref(), live);
                }
                let (Some(app), Some(shared)) = (r.window.as_ref(), r.shared.as_ref()) else {
                    return;
                };
                if inbox_due.get() && glue::open_share_inbox(app) {
                    inbox_due.set(false);
                }
                let st = app.global::<State>();
                if st.get_window_shown() {
                    glue::watch_clipboard(app);
                }
                if !macro_catalog_seen.get()
                    && st.get_window_shown()
                    && st.get_page() == 2
                    && st.get_input_view() == 0
                {
                    macro_catalog_seen.set(true);
                    crate::glue::refresh_macro_catalog(app);
                }
                let now = Instant::now();
                let slow_due = {
                    let mut seen = slow_seen.borrow_mut();
                    if acted || seen.elapsed() >= Duration::from_millis(500) {
                        *seen = now;
                        true
                    } else {
                        false
                    }
                };
                let status_due = {
                    let mut seen = status_tick_seen.borrow_mut();
                    if acted || seen.elapsed() >= Duration::from_millis(250) {
                        *seen = now;
                        true
                    } else {
                        false
                    }
                };
                let tray_due = {
                    let mut seen = tray_seen.borrow_mut();
                    if acted || seen.elapsed() >= Duration::from_millis(250) {
                        *seen = now;
                        true
                    } else {
                        false
                    }
                };

                // POCKETS: if a portable-clipboard moved (the live dispatch worker fired a `pocket`
                // action), rebuild the strip's sigils. Generation-gated, so this is a cheap counter read
                // on the overwhelming majority of ticks where nothing changed.
                crate::glue::refresh_pockets_if_changed(app);

                // a respawned boot says so, once the window exists to say it on.
                if respawned && st.get_status_line().is_empty() {
                    st.set_status_line(
                        "recovered from a crash \u{2014} the story is in neuron-crash.log".into(),
                    );
                    st.set_status_kind("note".into());
                }

                // ORGAN WATCH: a worker thread that stopped beating is surfaced while the app lives —
                // "the weave engine doesn't seem to be working" must never be a mystery again. CRITICAL:
                // dump + trace EXACTLY ONCE per stall episode (when the stalled-organ name first appears).
                // The old per-30s re-trace FLOODED the flight ring with "organ stall surfaced" entries,
                // EVICTING the very events that caused the stall — the dump became useless. One shot keeps
                // the pre-stall story intact for diagnosis; the status line still updates the age live.
                if slow_due {
                    flight::follow_stall_probe();
                    let stalls = flight::stalls(20_000);
                    let stalled = !stalls.is_empty();
                    if st.get_organ_stall() != stalled {
                        st.set_organ_stall(stalled);
                    }
                    crate::glue::refresh_undo_state(app);
                    if let Some((name, age)) = stalls.first() {
                        let mut last = stall_name.borrow_mut();
                        if last.as_deref() != Some(name) {
                            // a NEW organ went silent — capture the story ONCE, before any spam.
                            flight::dump_to_crash_log("organ stall (app alive)");
                            flight::probe_stall_threads();
                            *last = Some(name.to_string());
                        }
                        st.set_status_line(
                            format!(
                        "\u{26a0} {name} silent {}s \u{2014} internal stall (flight log armed)",
                        age / 1000
                    )
                            .into(),
                        );
                        st.set_status_kind("err".into());
                        st.set_status_stale(false);
                    } else {
                        // all organs beating again — arm for the next (different) episode.
                        *stall_name.borrow_mut() = None;
                    }
                }

                // RELIABILITY panel: repaint uptime / organ heartbeats / crash record ~1s (a readout that
                // doesn't age is a lie — the flight recorder is live, so the panel must breathe with it).
                if slow_due {
                    let mut seen = reliab_seen.borrow_mut();
                    if seen.elapsed() >= Duration::from_secs(1) {
                        *seen = Instant::now();
                        if st.get_window_shown() && st.get_page() == 3 {
                            crate::glue::refresh_reliability(app);
                        }
                        if st.get_window_shown() && st.get_page() == 2 && st.get_input_view() == 1 {
                            let connected = !neuron::haptics::devices().is_empty();
                            if st.get_pad_haptics_connected() != connected {
                                st.set_pad_haptics_connected(connected);
                            }
                        }
                        // HOST BASE RECOVERY: if the protocol-host kernel took a contained fault and
                        // was reborn, every lease was swept — including the app's own animated base
                        // layer (leases are never reborn). Re-claim any base whose kernel layer
                        // vanished so local lighting resumes on its own instead of freezing at its
                        // last latched frame. UNGATED by page: recovery can't wait for the user to
                        // open SYSTEM. No-op when the host is off or every base is still alive.
                        crate::host::heartbeat();
                        // CONNECTIONS statuses live too: the OBS connect state flips async when OBS
                        // answers, and a port can free up, so re-read the host's honest status while
                        // SYSTEM is on screen. Only when the page is up (idle cost stays zero).
                        if st.get_window_shown() && st.get_page() == 3 {
                            crate::glue::refresh_host_status(app);
                        }
                    }
                    // Event poke: a host-bus signal (client connect/disconnect/paint, layer
                    // released) refreshes CONNECTIONS immediately instead of waiting out the 1s
                    // cadence. The stamp is consumed regardless of page — the cadence above
                    // covers a page that opens later.
                    if crate::host::take_host_events_dirty(&host_events_seen)
                        && st.get_window_shown()
                        && st.get_page() == 3
                    {
                        crate::glue::refresh_host_status(app);
                    }
                }
                // VITALS provider: while a `vitals` layer is live (previewing or streaming), feed the core
                // lighting provider so the pattern has fresh battery/charge/stage. Cheap + gated — the read
                // is off-thread and further throttled to the battery cadence (never waking a sleeping mouse
                // more than the battery cards do). A FORCED read on the rising edge lights the surface
                // promptly; steady state re-reads at most ~1Hz (the device read is gated tighter still).
                if slow_due {
                    let live = shared.borrow().light_layers.iter().any(|l| l.pattern == "vitals");
                    let mut was = vitals_seen.borrow_mut();
                    let rising = live && !*was;
                    *was = live;
                    if rising {
                        shared.borrow().rt.pump_vitals(true); // prompt forced read on activation
                    } else if live {
                        let mut seen = vitals_pump_seen.borrow_mut();
                        if seen.elapsed() >= Duration::from_secs(1) {
                            *seen = Instant::now();
                            shared.borrow().rt.pump_vitals(false);
                        }
                    }
                }
                // ARMED pill: the arm gate is a process-global — re-read it so any writer (a future
                // bound disarm action, a teardown path) can't leave the pill lying.
                if slow_due {
                    let held = crate::buttonfw::arm_hold().unwrap_or_default();
                    if st.get_arm_held() != held.as_str() {
                        if !held.is_empty() {
                            st.set_status_line(format!("arming once devices answer · {held}").into());
                        }
                        st.set_arm_held(held.into());
                    }
                    let armed_now = neuron::action::input_armed();
                    if st.get_input_armed() != armed_now {
                        st.set_input_armed(armed_now);
                        neuron::macros::macro_host().set_armed(armed_now); // keep the macro sidecar's gate honest
                    }
                }

                // Status freshness: stamp on change, dim after 8s, settle to "ready" after 30s.
                if status_due {
                    let text = st.get_status_line().to_string();
                    let mut seen = status_seen.borrow_mut();
                    if text == seen.0 {
                        let age = seen.1.elapsed();
                        if age > Duration::from_secs(30) && text != "ready" {
                            st.set_status_line("ready".into());
                            st.set_status_kind("info".into());
                            st.set_status_stale(true);
                            *seen = ("ready".into(), Instant::now());
                        } else if age > Duration::from_secs(8) && !st.get_status_stale() {
                            st.set_status_stale(true);
                        }
                    } else {
                        *seen = (text.clone(), Instant::now());
                        st.set_status_kind(status_kind(&text).into());
                        st.set_status_stale(false);
                    }
                }

                // Tray sync: rebuild the menu only when the truth it renders changed (or after a menu
                // click, repairing muda's client-side check auto-toggle). Idle cost: one Vec compare.
                if tray_due {
                    let snap = {
                        let s = shared.borrow();
                        let device = st.get_selected_device_name().to_string();
                        TraySnapshot {
                            profiles: s.rt.profiles.iter().map(|p| p.name.clone()).collect(),
                            effects: effect_names(&st),
                            active: s.rt.active_profile.clone(),
                            effect: usize::try_from(st.get_applied_effect()).ok(),
                            paused: neuron::writes::writes_paused(),
                            armed: neuron::action::input_armed(),
                            hyper: st.get_hypershift_on(),
                            light: st.get_sel_can_light().then(|| (device.clone(), st.get_brightness().round() as i32)),
                            dpi: st.get_sel_can_dpi().then(|| {
                                use slint::Model;
                                (device.clone(), st.get_dpi().round() as i32, st.get_dpi_stage_nums().iter().collect())
                            }),
                            update: Some(st.get_update_phase().to_string())
                                .filter(|p| !p.is_empty())
                                .map(|p| (p, st.get_update_version().to_string(), (st.get_update_progress().clamp(0.0, 1.0) * 10.0).floor() as u8)),
                        }
                    };
                    poll_tray.sync(&snap, acted);
                }
            });
            if std::panic::catch_unwind(tick).is_err() {
                flight::trace("life", "ui tick panicked (contained)", 0);
            }
        },
    );

    // Run the loop tray-resident. `quit_event_loop` (tray Quit) is the only exit.
    if let Err(err) = slint::run_event_loop_until_quit() {
        eprintln!("neuron-app: event loop failed: {err}");
    }
    // Drop the UI tick timer FIRST, then flush. `flush_lighting_save` already stops its OWN debounce
    // timer (LIGHT_SAVE_TIMER) and runs single-threaded after the loop has ended, so no UI-timer tick
    // can fire during it — its RefCell borrow is uncontended. Dropping the tick timer here is belt-
    // and-suspenders, making the no-tick-during-flush invariant structural rather than incidental.
    drop(timer);
    drop(resident.borrow_mut().ui_profile.take());
    neuron::safety::prohibit_input_on_exit();
    let device_io = runtime::close_device_io();
    hidwatch::close_device_mutations();
    host::begin_shutdown();
    buttonfw::begin_shutdown();
    let input_finished = run_shutdown_step("input disarm", || {
        neuron::macros::macro_host().set_armed(false);
        neuron::action::arm_input(false);
        Ok(())
    });
    // Stop live dispatch first, while its worker thread still exists, so no action runs during
    // the teardown below. Left in `resident`, the runtime is reachable from the tray wake
    // thread-local and is dropped during process teardown, after ExitProcess has already killed
    // the pump, where its join panics. The join is bounded so a wedged device call cannot hang quit.
    let live = resident.borrow_mut().live.take();
    let dispatch_finished = live.is_none_or(|mut live| live.stop_within(Some(Duration::from_secs(2))));
    let lighting_stops = resident.borrow().shared.as_ref().map_or_else(Vec::new, |shared| {
        let mut state = shared.borrow_mut();
        state.rt.stop_all_animation();
        state.rt.lighting_stop_tokens()
    });
    neuron::haptics::stop_all();
    // Flush any still-debounced lighting save before teardown — a quit must never strand the last
    // edit. Bounded joins keep a wedged UI render or disk task from blocking hardware restore.
    glue::flush_lighting_save();
    light_render::shutdown();
    light_metadata::shutdown();
    let device_io_finished = device_io.is_none_or(|worker| {
        neuron_host::worker::join_bounded(worker, Duration::from_secs(2), "device I/O").is_some()
    });
    let lighting_finished = wait_for_lighting_stop(&lighting_stops, Duration::from_secs(2));
    let hotplug_finished = hidwatch::wait_for_device_mutations(Duration::from_secs(2));
    let host_finished = run_shutdown_step("host writer shutdown", host::stop_writers_for_shutdown);
    let restored = restore_hardware_on_exit(
        input_finished && device_io_finished && dispatch_finished && lighting_finished
            && hotplug_finished && host_finished,
        || run_shutdown_step("button restore", buttonfw::restore_all),
        || run_shutdown_step("custody restore", restore_devices_to_firmware),
    );
    if !restored {
        flight::trace("life", "device shutdown incomplete", 0);
        eprintln!("neuron: device shutdown incomplete");
    }
    updater::clean_exit();
    // The tray wake thread-local holds `resident`; release it while worker threads are alive.
    tray.uninstall_wake();
    // keep the tray alive for the whole loop
    drop(tray);
}

fn restore_hardware_on_exit(
    writers_finished: bool,
    restore_buttons: impl FnOnce() -> bool,
    restore_custody: impl FnOnce() -> bool,
) -> bool {
    writers_finished && restore_buttons() && restore_custody()
}

fn wait_for_lighting_stop(tokens: &[std::sync::Arc<std::sync::atomic::AtomicBool>], timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while tokens.iter().any(|done| !done.load(std::sync::atomic::Ordering::Acquire)) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn run_shutdown_step(name: &'static str, work: impl FnOnce() -> Result<(), String> + Send + 'static) -> bool {
    let worker = match worker::spawn_named(name, work) {
        Ok(worker) => worker,
        Err(e) => {
            eprintln!("neuron: could not start {name}: {e}");
            return false;
        }
    };
    match neuron_host::worker::join_bounded(worker, Duration::from_secs(2), name) {
        Some(Ok(())) => true,
        Some(Err(e)) => {
            eprintln!("neuron: {name} failed: {e}");
            false
        }
        None => false,
    }
}

/// Return each connected control plane to firmware custody after its writers have stopped.
fn restore_devices_to_firmware() -> Result<(), String> {
    let reg = neuron::registry::shared();
    let infos = neuron::transport::enumerate().map_err(|e| format!("HID enumeration failed: {e}"))?;
    let mut done = std::collections::HashSet::new();
    let mut failures = Vec::new();
    for i in &infos {
        let Some(def) = reg.find_for_pipe(i) else {
            continue;
        };
        if reg.preferred_link_for(i, &infos).is_some()
            || !done.insert((i.pid, i.instance(), def.dialect.clone()))
        {
            continue;
        }
        let release = || -> anyhow::Result<()> {
            let _gate = host::require_io_gate(i.pid)?;
            neuron::device::Device::open_path(def.clone(), i.pid, &i.path)?.release_unit_custody()
        };
        if let Err(e) = release() {
            failures.push(format!("pid={:04x} unit={}: {e}", i.pid, i.instance()));
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
}

/// Choose the Slint UI renderer before creating a window. The default prefers OpenGL;
/// `NEURON_RENDERER=software` avoids a graphics context on weak drivers, while `wgpu`
/// opts into the experimental WGPU path when compiled. Slint initializes the graphics
/// device later, when the window opens, so selection alone cannot prove it will work.
fn select_renderer_backend() {
    let request = std::env::var("NEURON_RENDERER").unwrap_or_default();
    #[cfg(not(feature = "wgpu-renderer"))]
    if request == "wgpu" {
        eprintln!("neuron: WGPU renderer requested, but this build lacks the wgpu-renderer feature");
    }
    let candidates: &[&str] = match request.as_str() {
        "wgpu" => &["femtovg-wgpu", "femtovg", "software"],
        "software" => &["software", "femtovg"],
        "" | "femtovg" => &["femtovg", "software"],
        other => {
            eprintln!("neuron: unknown renderer {other:?}; using the default");
            &["femtovg", "software"]
        }
    };
    for &renderer in candidates {
        #[cfg(not(feature = "wgpu-renderer"))]
        if renderer == "femtovg-wgpu" {
            continue;
        }
        match slint::BackendSelector::new()
            .renderer_name(renderer.into())
            .select()
        {
            Ok(()) => {
                return;
            }
            Err(err) => {
                eprintln!("neuron: {renderer} renderer unavailable ({err})");
            }
        }
    }
    eprintln!("neuron: no renderer could be selected; the UI may not open");
}

/// Create the window + install glue if not already present — WITHOUT showing it. Quick actions
/// need the runtime, not a window in the user's face.
fn build_window(resident: &Rc<RefCell<Resident>>) -> bool {
    debug_assert!(
        host::start_attempted(),
        "startup-order contract: host::start must run before build_window — restore_lighting (run inside build_window) needs the host routing decision already made (main.rs wiring)"
    );
    if resident.borrow().window.is_some() {
        return true;
    }
    let app = match AppWindow::new() {
        Ok(app) => app,
        Err(err) => {
            eprintln!("neuron-app: failed to create window: {err}");
            return false;
        }
    };
    let ui_profile = ui_prof::install(&app);
    let shared = glue::install(&app);

    // DEV: `NEURON_START_PAGE=<n>` opens directly on that page (0 = bindings, 1 = lighting, …) —
    // for verify-by-running sessions that need a specific page on screen without driving the nav.
    if let Some(p) = std::env::var("NEURON_START_PAGE").ok().and_then(|v| v.parse::<i32>().ok()) {
        app.global::<State>().set_page(p);
    }

    // Closing the window hides it (the loop lives on, tray-resident). The handle + glue are
    // retained so runtime state (selected device, paused gate, parsed import) survives a
    // reopen; the software renderer makes a hidden window's idle cost negligible.
    let close_w = app.as_weak();
    app.window().on_close_requested(move || {
        // end any in-flight press-to-bind before hiding to tray — otherwise the capture worker keeps
        // the dispatcher gated (binds dead) while hidden, and you'd return to a stuck capture overlay.
        crate::capture::cancel();
        // hidden to tray → the lighting page's render timers stand down (no compute while unseen).
        if let Some(a) = close_w.upgrade() {
            a.global::<State>().set_window_shown(false);
        }
        beacon::audio_cache::set_window_shown(false);
        slint::CloseRequestResponse::HideWindow
    });

    let mut r = resident.borrow_mut();
    r.ui_profile = ui_profile;
    r.window = Some(app);
    r.shared = Some(shared);
    true
}

/// Show + focus the (already-built) window — the deliberate "open Neuron" action.
fn show_window(resident: &Rc<RefCell<Resident>>) {
    if !build_window(resident) {
        return;
    }
    if let Some(app) = resident.borrow().window.as_ref() {
        let _ = app.show();
        app.window().set_minimized(false);
        app.global::<State>().set_window_shown(true); // on screen now → page animation timers may run
        beacon::audio_cache::set_window_shown(true);
    }
    updater::window_opened();
    // RAISE over whatever owns the foreground. A bare `show()` lands BEHIND a borderless-fullscreen
    // game, so "Open Neuron" reads as "nothing happened". Force it forward like a summon does.
    #[cfg(windows)]
    raise_self();
}

/// Find our own visible top-level "Neuron" window and force it to the front (the same focus-handoff
/// `teleport` uses for summon). Needed because `app.show()` won't beat a fullscreen game's z-order.
#[cfg(windows)]
fn raise_self() {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
        let out = &mut *(l as *mut isize);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, &raw mut pid);
        if pid == GetCurrentProcessId() && IsWindowVisible(h) != 0 {
            let mut buf = [0u16; 16];
            let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
            if String::from_utf16_lossy(&buf[..n]) == "Neuron" {
                *out = h as isize;
                return 0; // found — stop enumerating
            }
        }
        1 // keep going
    }
    let mut found: isize = 0;
    unsafe {
        EnumWindows(Some(cb), &raw mut found as LPARAM);
    }
    if found != 0 {
        crate::teleport::force_foreground(found);
    }
}

/// Act on edits the CLI handed over (`neuron::livesync`). A reload re-reads every config file the
/// window mirrors through the same refreshers the GUI's own editors use, so a CLI edit and a GUI
/// edit end in the same state; with no window built yet only the live engine needs the reload.
fn apply_live_commands(
    window: Option<&AppWindow>,
    shared: Option<&glue::SharedRt>,
    cmds: Vec<neuron::livesync::Command>,
) {
    use neuron::livesync::Command;
    for cmd in cmds {
        match (cmd, window, shared) {
            (Command::Reload, Some(app), Some(sh)) => {
                let st = app.global::<State>();
                let active = neuron::profile::restore_active();
                crate::prefs::invalidate_cache();
                sh.borrow_mut().rt.reload_profiles();
                st.invoke_reload_bindings();
                glue::refresh_app_prefs(app);
                let feel = neuron::feel::FeelConfig::load();
                st.set_feel_hold_ms(feel.hold_ms as i32);
                st.set_feel_gap_ms(feel.gap_ms as i32);
                st.set_feel_coyote_ms(feel.coyote_ms as i32);
                st.set_hypershift_mode(feel.hypershift.describe().into());
                if active.is_empty() {
                    st.set_active_profile("\u{2014}".into());
                    sh.borrow_mut().rt.active_profile.clear();
                    glue::refresh_profile_view(app, sh);
                    dispatch::request_reload();
                } else {
                    glue::note_live_profile_gen(app, &active, dispatch::bump_profile_switch_gen());
                }
                glue::refresh_app_rules(app, sh);
                glue::refresh_gestures(app, sh);
                glue::refresh_rhythms(app, sh);
                glue::refresh_badges(app, sh);
                glue::refresh_macro_catalog(app);
                glue::library::refresh_palettes(app);
            }
            (Command::Reload, _, _) => {
                neuron::profile::restore_active();
                crate::prefs::invalidate_cache();
                dispatch::request_reload();
            }
            (Command::ApplyProfile { name }, Some(app), _) => {
                app.global::<State>().invoke_apply_profile(name.into());
            }
            (Command::ApplyProfile { name }, None, _) => {
                flight::trace("live", "profile apply dropped (no window)", 0);
                eprintln!("neuron-app: cannot apply '{name}' before the window exists");
            }
            (Command::PocketRequest { request_id }, _, _) => {
                if let Err(error) = neuron::livesync::serve_pocket_request(&request_id) {
                    let _ = error;
                    flight::trace("live", "pocket request could not be served", 0);
                }
            }
            (Command::Update { op }, _, _) => updater::command(op),
        }
    }
}

/// Dispatch a tray/hotkey action. Quick toggles drive the same `State` callbacks the UI uses (so
/// tray and window stay perfectly in sync) but do NOT show the window — nudging brightness from
/// the tray mid-game must never yank a 1240px window over the game. Only Open/Settings show.
fn handle_tray(resident: &Rc<RefCell<Resident>>, action: TrayAction) {
    flight::trace("tray", "action", 0);
    // Quick actions need the hidden window's State callbacks. Keep this idempotent guard so
    // the callbacks remain reachable if window construction moves later in startup.
    if !build_window(resident) {
        return;
    }
    match action {
        TrayAction::Open => {
            flight::trace("life", "window show requested (tray)", 0);
            show_window(resident);
        }
        TrayAction::Quit => {
            flight::trace("life", "quit requested (tray)", 0);
            if let Err(err) = slint::quit_event_loop() {
                eprintln!("neuron-app: failed to quit event loop: {err}");
            }
        }
        TrayAction::GotoSettings => {
            show_window(resident);
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().invoke_goto_page(3); // SYSTEM (settings) is section index 3
            }
        }
        TrayAction::ToggleHyperShift => {
            // flip the REAL software latch on the live engine — the SHIFT pill lights from the
            // engine's held-layers via the status post (one source of truth; no UI-side write
            // that the next live event would clobber).
            let line = match dispatch::toggle_hypershift_latch() {
                Some(true) => "HyperShift ON",
                Some(false) => "HyperShift off",
                // Still queued behind a device write; the SHIFT pill shows where it lands.
                None => "HyperShift toggling",
            };
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().set_status_line(line.into());
            }
        }
        TrayAction::ToggleWritesPaused => {
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().invoke_toggle_writes_paused();
            }
        }
        TrayAction::ApplyProfile(name) => {
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().invoke_apply_profile(name.into());
            }
        }
        TrayAction::SetEffect(name) => {
            if let Some(app) = resident.borrow().window.as_ref() {
                // find the effect index and apply it
                let st = app.global::<State>();
                let effects = st.get_effects();
                use slint::Model;
                for (i, e) in effects.iter().enumerate() {
                    if e.name == name.as_str() {
                        st.invoke_apply_effect(i as i32);
                        break;
                    }
                }
            }
        }
        TrayAction::SetBrightness(v) => set_brightness(resident, v),
        TrayAction::SetDpi(v) => set_dpi(resident, v),
        TrayAction::UpdateInstall => {
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().invoke_update_install();
            }
        }
        TrayAction::UpdateRestart => updater::restart(),
        TrayAction::UpdateNotes => {
            show_window(resident);
            if let Some(app) = resident.borrow().window.as_ref() {
                app.global::<State>().set_update_notes_open(true);
            }
        }
        TrayAction::ReportBug => {
            if let Some(app) = resident.borrow().window.as_ref() {
                bugreport::start(app, String::new(), false);
            }
        }
    }
}

fn set_brightness(resident: &Rc<RefCell<Resident>>, v: f32) {
    if let Some(app) = resident.borrow().window.as_ref() {
        let st = app.global::<State>();
        if st.get_writes_paused() {
            st.set_status_line("writes paused — brightness unchanged".into());
            return; // don't move the slider to a value the device never received
        }
        let v = v.clamp(0.0, 100.0);
        st.set_brightness(v);
        st.invoke_apply_brightness(v);
    }
}

fn set_dpi(resident: &Rc<RefCell<Resident>>, v: f32) {
    if let Some(app) = resident.borrow().window.as_ref() {
        let st = app.global::<State>();
        if st.get_writes_paused() {
            st.set_status_line("writes paused — DPI unchanged".into());
            return;
        }
        let v = v.clamp(100.0, 30000.0);
        st.set_dpi(v);
        st.invoke_apply_dpi(v);
    }
}

/// Honest one-line startup status text combining safe-mode, crash-recovery, and platform backend state.
fn startup_status_line(safe: bool, respawned: bool, input_supported: bool) -> &'static str {
    if !input_supported {
        // On Linux a backend EXISTS (evdev/uinput) — unsupported there means access, and
        // the status line must say that, not that remaps need a backend that is compiled in.
        if cfg!(target_os = "linux") {
            if safe {
                "SAFE MODE \u{2014} input disarmed and device writes paused (live input unavailable: grant access to /dev/input and /dev/uinput)"
            } else {
                "live input unavailable: grant access to /dev/input and /dev/uinput"
            }
        } else if safe {
            "SAFE MODE \u{2014} device writes paused; live remaps need a Linux input backend"
        } else {
            "device settings and lighting are available; live remaps need a Linux input backend"
        }
    } else if safe && respawned {
        "recovered from a crash in SAFE MODE \u{2014} input disarmed and device writes paused"
    } else if safe {
        "SAFE MODE \u{2014} input disarmed and device writes paused"
    } else if respawned {
        dispatch::RECOVERY_ARMING_LINE
    } else {
        dispatch::ARMING_LINE
    }
}

#[cfg(test)]
mod startup_policy_tests {
    use super::*;

    #[test]
    fn hardware_shutdown_requires_each_prior_stage_to_finish() {
        assert!(!restore_hardware_on_exit(false,
            || panic!("button restore would race device I/O"),
            || panic!("custody restore would race device I/O"),
        ));
        assert!(!restore_hardware_on_exit(true, || false, || panic!("button restore still running")));
        assert!(!restore_hardware_on_exit(true, || true, || false));
        assert!(restore_hardware_on_exit(true, || true, || true));
    }

    #[test]
    fn startup_waits_for_live_dispatch_and_safe_pauses_writes() {
        assert_eq!(initial_runtime_mode(false), neuron::safety::RuntimeMode::Device);
        assert_eq!(initial_runtime_mode(true), neuron::safety::RuntimeMode::Observe);
        assert!(!initial_runtime_mode(false).state().input_armed);
        assert!(arm_live_dispatch(false, true), "normal Windows tray launch keeps remaps live");
        assert!(!arm_live_dispatch(true, true), "safe mode disarms input");
        assert!(arm_live_dispatch(false, true), "crash recovery restores normal live dispatch");
        assert!(!arm_live_dispatch(false, false), "unsupported input cannot arm");
    }

    #[test]
    fn process_priority_only_raises_below_normal_or_idle() {
        assert!(should_raise_priority_class(0x0000_4000));
        assert!(should_raise_priority_class(0x0000_0040));
        assert!(!should_raise_priority_class(0x0000_0020)); // Normal
        assert!(!should_raise_priority_class(0x0000_8000)); // Above normal
        assert!(!should_raise_priority_class(0x0000_0080)); // High
        assert!(!should_raise_priority_class(0)); // GetPriorityClass error
    }

    #[test]
    fn startup_status_line_covers_all_mode_combinations_honestly() {
        assert_eq!(startup_status_line(false, false, true), dispatch::ARMING_LINE);
        assert_eq!(
            startup_status_line(false, true, true),
            dispatch::RECOVERY_ARMING_LINE
        );
        assert_eq!(
            startup_status_line(true, false, true),
            "SAFE MODE \u{2014} input disarmed and device writes paused"
        );
        assert_eq!(
            startup_status_line(true, true, true),
            "recovered from a crash in SAFE MODE \u{2014} input disarmed and device writes paused"
        );
        // Unsupported-input wording is platform-specific: Linux names the missing access.
        let unsupported = if cfg!(target_os = "linux") {
            "live input unavailable: grant access to /dev/input and /dev/uinput"
        } else {
            "device settings and lighting are available; live remaps need a Linux input backend"
        };
        let unsupported_safe = if cfg!(target_os = "linux") {
            "SAFE MODE \u{2014} input disarmed and device writes paused (live input unavailable: grant access to /dev/input and /dev/uinput)"
        } else {
            "SAFE MODE \u{2014} device writes paused; live remaps need a Linux input backend"
        };
        assert_eq!(startup_status_line(false, false, false), unsupported);
        assert_eq!(startup_status_line(false, true, false), unsupported);
        assert_eq!(startup_status_line(true, false, false), unsupported_safe);
        assert_eq!(startup_status_line(true, true, false), unsupported_safe);
    }

    #[test]
    fn status_lines_classify_onto_the_signal_grammar() {
        assert_eq!(status_kind("DPI write failed: read-back mismatch"), "err");
        assert_eq!(status_kind("\u{26a0} weave silent 12s \u{2014} internal stall (flight log armed)"), "err");
        assert_eq!(status_kind("a macro is asking \u{2014} hold the cast trigger and flick"), "listen");
        assert_eq!(status_kind("whiteboard opening \u{2014} hold your trigger to ink"), "listen");
        assert_eq!(status_kind("SAFE MODE \u{2014} input disarmed and device writes paused"), "note");
        assert_eq!(status_kind("recovered from a crash \u{2014} the story is in neuron-crash.log"), "note");
        assert_eq!(status_kind("press-to-bind a trigger first"), "note");
        assert_eq!(status_kind("couldn't save the binding: disk full"), "err");
        assert_eq!(status_kind("UAC declined \u{2014} run Neuron as admin to purge Synapse"), "err");
        assert_eq!(status_kind("python installed"), "info");
        assert_eq!(status_kind("capture cancelled"), "info");
        assert_eq!(status_kind("ready"), "info");
        assert_eq!(status_kind("focused my_error_app.exe"), "info");
        assert_eq!(status_kind("saved unfailed_test profile"), "info");
        assert_eq!(status_kind("bound invalid-app.exe"), "info");
        assert_eq!(status_kind("3 errors in the setup file"), "err");
        assert_eq!(status_kind("lighting write: WriteFailed"), "err");
        assert_eq!(status_kind("device read: HidError(Timeout)"), "err");
    }
}

#[cfg(target_os = "linux")]
mod phoenix {
// The Linux phoenix: no OS restart manager exists for user sessions, so the process stands in for
// one. SIGSEGV/SIGBUS/SIGABRT get a handler that re-execs THIS binary with `--tray --respawned`.
//
// # The handler allocates NOTHING
//
// `fork`, `execv`, `write`, `open`, `close` and `_exit` are async-signal-safe. `malloc` is not, and
// neither is anything built on it. This handler used to `format!` a breadcrumb, build three
// `CString`s and ask `std::env::args()` for the executable — all AFTER the fork, in a process with
// dozens of live threads. If another thread held the allocator's lock when the fault arrived (or the
// fault arrived inside the allocator, which is exactly what a SIGSEGV in a hot path can be), the child
// deadlocked holding it, the respawn never happened, and the breadcrumb never got written either — the
// one thing the handler exists to leave behind. So everything is prepared before the handler is
// installed: the executable path, the argument vector, the log path and the start time all exist as
// plain data by the time a signal can arrive, and the handler's only work is syscalls.
//
// The anti-crash-loop rule the Windows restart manager enforces at 60 s is ours here: a fault inside
// the first second of uptime re-execs nothing, so a spawn-crashing binary cannot machine-gun the
// session.
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    /// Monotonic seconds since some fixed point, read with the syscall directly so the handler never
    /// touches the `Instant` machinery (which allocates its first reading per thread).
    fn monotonic_secs() -> u64 {
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: `ts` is a live, correctly aligned `timespec`, and CLOCK_MONOTONIC is one of the two
        // clocks POSIX allows a signal handler to read.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
            return 0;
        }
        ts.tv_sec as u64
    }

    /// Everything the handler needs, built once at startup and read-only afterwards.
    ///
    /// A `*const c_char` is not `Sync`, and this is the one place where saying so is correct: the
    /// pointers are written once, before any handler exists, and only read afterwards.
    struct Relaunch {
        /// Owns the strings `argv` points into. It has to: a pointer to a `CString` that has
        /// been dropped is a pointer to freed memory, and a version of this struct that kept only the
        /// vector was caught by the test below reading its own executable path back as garbage — a crash
        /// handler that execs freed memory restarts the process into nothing.
        _exe: std::ffi::CString,
        _tray: std::ffi::CString,
        _respawned: std::ffi::CString,
        _safe: Option<std::ffi::CString>,
        argv: [*const libc::c_char; 5],
        _respawn_env: std::ffi::CString,
        _environ: Vec<std::ffi::CString>,
        envp: Vec<*const libc::c_char>,
        respawns: u32,
        chain_start: u64,
        log: std::ffi::CString,
        started: u64,
    }

    // SAFETY: `argv` points into the `CString`s this struct owns, both built in `prepare` before the
    // signal handlers are installed; nothing writes to them afterwards, and `log` is only read. Both
    // traits are needed because a `static` requires `Sync`, and a static's initialiser must be `Send`.
    unsafe impl Sync for Relaunch {}
    // SAFETY: as above — the value is immutable once `prepare` returns.
    unsafe impl Send for Relaunch {}

    static RELAUNCH: OnceLock<Relaunch> = OnceLock::new();
    static PREPARED: AtomicBool = AtomicBool::new(false);

    /// Build the handler's data. Runs at startup, in the ordinary world, where allocating is fine.
    fn prepare() -> bool {
        if PREPARED.load(Ordering::Relaxed) {
            return RELAUNCH.get().is_some();
        }
        let exe = std::env::current_exe().or_else(|_| {
            std::env::args().next().map(std::path::PathBuf::from).ok_or(std::io::Error::other("no argv0"))
        });
        // `--safe` is carried into the respawn: a crash under safe mode respawning ARMED would
        // turn a diagnostics session into a synthesizing one. The flag is read here, at prepare time,
        // because the signal handler cannot allocate or read argv — everything it needs must already
        // be a C string in this struct.
        let safe = std::env::args().any(|a| a == "--safe");
        let (Ok(exe), Ok(tray), Ok(respawned), Ok(safe_flag), Ok(log)) = (
            exe.and_then(|exe| {
                std::ffi::CString::new(exe.to_string_lossy().as_bytes())
                    .map_err(|error| std::io::Error::other(error.to_string()))
            }),
            std::ffi::CString::new("--tray"),
            std::ffi::CString::new("--respawned"),
            std::ffi::CString::new("--safe"),
            std::ffi::CString::new(crate::flight::crash_log_path().to_string_lossy().as_bytes().to_vec()),
        ) else {
            eprintln!("neuron-app: crash restart unavailable (no executable path or log path)");
            return false;
        };
        let argv = if safe {
            [exe.as_ptr(), tray.as_ptr(), respawned.as_ptr(), safe_flag.as_ptr(), std::ptr::null()]
        } else {
            [exe.as_ptr(), tray.as_ptr(), respawned.as_ptr(), std::ptr::null(), std::ptr::null()]
        };
        // Crash-loop bound that survives the 1-second uptime rule: a fault at 2 s uptime
        // would otherwise respawn forever. The count rides the environment across execs
        // (a fresh launch from the desktop starts at 0; only respawned children inherit an
        // incremented one), capped at 3 within a 10-minute window — three crashes over a
        // months-long tray lifetime are recurrence, not a loop, and must not permanently
        // disarm the handler. Value format: `count:first_epoch`.
        let now_epoch = monotonic_secs();
        let (respawns, chain_start) = match std::env::var("NEURON_PHOENIX_RESPAWNS") {
            Ok(value) => {
                let (count, first) = match value.split_once(':') {
                    Some((c, f)) => (
                        c.parse::<u32>().unwrap_or(0),
                        f.parse::<u64>().unwrap_or(now_epoch),
                    ),
                    None => (value.parse().unwrap_or(0), now_epoch),
                };
                if now_epoch.saturating_sub(first) > 600 {
                    (0, now_epoch)
                } else {
                    (count, first)
                }
            }
            Err(_) => (0, now_epoch),
        };
        // No refusal here: the cap is enforced in the handler against the LIVE clock
        // (below), so a burst-child that survives past the window re-arms instead of
        // staying disarmed for its whole (possibly long) life.
        let Ok(respawn_env) =
            std::ffi::CString::new(format!("NEURON_PHOENIX_RESPAWNS={}:{}", respawns + 1, chain_start))
        else {
            return false;
        };
        // The child's environment: ours, plus the incremented counter. Built from owned
        // CStrings (the struct keeps them alive) — `libc::environ` is not exposed by the
        // pinned libc, and rebuilding from `vars_os` here is ordinary startup work.
        let environ_owned: Vec<std::ffi::CString> = std::env::vars_os()
            .filter_map(|(key, value)| {
                let mut entry = key.into_encoded_bytes();
                if std::env::var_os("NEURON_PHOENIX_RESPAWNS").is_some()
                    && entry.starts_with(b"NEURON_PHOENIX_RESPAWNS=")
                {
                    return None; // replaced by the incremented copy below
                }
                entry.push(b'=');
                entry.extend_from_slice(&value.into_encoded_bytes());
                std::ffi::CString::new(entry).ok()
            })
            .collect();
        let mut envp: Vec<*const libc::c_char> =
            environ_owned.iter().map(|entry| entry.as_ptr()).collect();
        envp.push(respawn_env.as_ptr());
        envp.push(std::ptr::null());
        let _ = RELAUNCH.set(Relaunch {
            _exe: exe,
            _tray: tray,
            _respawned: respawned,
            _respawn_env: respawn_env,
            _environ: environ_owned,
            envp,
            respawns,
            chain_start,
            _safe: Some(safe_flag),
            argv,
            log,
            started: monotonic_secs(),
        });
        PREPARED.store(true, Ordering::Relaxed);
        RELAUNCH.get().is_some()
    }

    unsafe extern "C" fn fault_relaunch(sig: libc::c_int) {
        // `get`, never `get_or_init`: a `get_or_init` here would take a lock and possibly allocate,
        // which is the thing this handler must not do.
        if let Some(relaunch) = RELAUNCH.get() {
            // Crash-chain cap, judged NOW not at startup: a process that began as the 4th
            // burst child but lived past the 10-minute anchor is armed again for a later,
            // unrelated fault.
            let chain_exhausted = relaunch.respawns >= 3
                && monotonic_secs().saturating_sub(relaunch.chain_start) <= 600;
            if !chain_exhausted && monotonic_secs().saturating_sub(relaunch.started) > 1 {
                // SAFETY: fork is async-signal-safe, and the child execs before returning.
                if libc::fork() == 0 {
                    // Signal masks survive exec: unblock the fault signals first, or the
                    // respawned process would run with SIGSEGV blocked and a second fault
                    // would never reach this handler. sigprocmask is async-signal-safe.
                    unsafe {
                        let mut set: libc::sigset_t = std::mem::zeroed();
                        libc::sigemptyset(&raw mut set);
                        for s in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT] {
                            libc::sigaddset(&raw mut set, s);
                        }
                        libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
                    }
                    // SAFETY: argv/envp are NUL-terminated and every entry points into data
                    // that outlives this call — it lives in a static.
                    unsafe { libc::execve(relaunch.argv[0], relaunch.argv.as_ptr(), relaunch.envp.as_ptr()) };
                    libc::_exit(127);
                }
            }
        }
        // One raw breadcrumb line, assembled in a stack buffer so the fault is still recorded even
        // when the respawn above was skipped or failed.
        let mut line = [0u8; 64];
        let prefix = b"[native fault] sig=";
        line[..prefix.len()].copy_from_slice(prefix);
        let mut at = prefix.len();
        let mut value = sig.unsigned_abs().max(1);
        let mut digits = [0u8; 12];
        let mut written = 0;
        while value > 0 {
            digits[written] = b'0' + (value % 10) as u8;
            written += 1;
            value /= 10;
        }
        for index in (0..written).rev() {
            line[at] = digits[index];
            at += 1;
        }
        line[at] = b'\n';
        at += 1;
        if let Some(relaunch) = RELAUNCH.get() {
            // SAFETY: open/write/close on one stack buffer — the async-signal-safe subset.
            unsafe {
                let fd = libc::open(
                    relaunch.log.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                    0o600,
                );
                if fd >= 0 {
                    libc::write(fd, line.as_ptr().cast(), at);
                    libc::close(fd);
                }
            }
        }
        libc::_exit(128 + sig);
    }

    /// Install the handlers. Called once at startup; the arm is the user's preference.
    pub(crate) fn install() {
    if crate::prefs::phoenix() && prepare() {
        for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT] {
            // SAFETY: sigaction wiring a handler whose body uses only async-signal-safe calls.
            unsafe {
                let mut mask: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&raw mut mask);
                let action = libc::sigaction {
                    sa_sigaction: fault_relaunch as *const () as libc::sighandler_t,
                    sa_mask: mask,
                    sa_flags: 0,
                    sa_restorer: None,
                };
                libc::sigaction(sig, &raw const action, std::ptr::null_mut());
            }
        }
    }
    }

#[cfg(test)]
    mod tests {
        use super::*;

        /// The respawn's argument vector is `argv[0] --tray --respawned NULL`, every entry NUL-terminated,
        /// and the executable is this binary — because a handler that execs the wrong path after a crash
        /// turns a crash into an application that never comes back.
        #[test]
        fn the_relaunch_data_is_prepared_and_points_at_this_binary() {
            assert!(prepare(), "the handler must have data, or it cannot respawn anything");
            let relaunch = RELAUNCH.get().expect("prepared");
            // SAFETY: every entry points into a `CString` built by `prepare`, so each is NUL-terminated
            // and live for the life of the process.
            let (exe, tray, respawned) = unsafe {
                (
                    std::ffi::CStr::from_ptr(relaunch.argv[0]),
                    std::ffi::CStr::from_ptr(relaunch.argv[1]),
                    std::ffi::CStr::from_ptr(relaunch.argv[2]),
                )
            };
            let exe = exe.to_string_lossy().to_string();
            // Whatever this binary is called — the app, or the test harness that borrowed its path.
            assert_eq!(
                exe,
                std::env::current_exe().expect("current_exe").to_string_lossy(),
                "the respawn path must be THIS executable, or a crash restarts into nothing"
            );
            assert_eq!(tray, c"--tray");
            assert_eq!(respawned, c"--respawned");
            assert!(relaunch.argv[3].is_null(), "the vector is NUL-terminated");
            assert!(
                !relaunch.log.as_bytes().contains(&0),
                "a NUL inside the log path would truncate it"
            );
        }
    }
}
