// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::float_cmp, clippy::drop_non_drop, clippy::field_reassign_with_default))]

//! Neuron — open, lightweight control for Razer devices. The anti-Synapse.
//!
//! Design principle: **semantics in code, wiring in data**. Capability *types* live in
//! Rust (typed, testable); every device-specific detail (VID/PIDs, transaction-id,
//! command class/id, control interface) lives in `devices/*.toml`. New device = plug it
//! in: [`synth`] probes its getter space and writes `devices/auto/<pid>.toml` for it
//! automatically — the TOML is per-device *config* (editable, curatable), not a
//! prerequisite for discovery.
//!
//! ## The unified spine
//! Every input source — device buttons, hotkeys, [`spellweaving`] (drawn glyphs *and* their
//! degenerate subset, radial flicks), app focus, the mic tap, a held HyperShift layer — is a
//! [`engine::Trigger`]; everything it can do is an [`action::Action`]. The [`engine::Engine`]
//! dispatcher binds the two. Bindings, the spellweaving engine, and the run-daemon are all the
//! same primitive expressed through this spine. Rich macros are `Action::Sequence`; scripted
//! power-macros are `Action::Script` resolved by the [`macros`] engine.
//!
//! ## Spellweaving (and radial, its simplest case)
//! [`spellweaving`] is the held-stroke → action engine: hold a trigger, weave a stroke, release.
//! **Radial is a subset of it**, not a sibling — the degenerate weave where only net direction
//! matters (a sector pick). Glyphs are the rich end. The facets ([`glyph`], [`gesture`],
//! [`radial`], [`cast`]) are re-exported under [`spellweaving`] as the canonical surface.

pub mod action;
pub mod analog;
pub mod app;
pub mod app_focus;
pub mod badge;
pub mod audio;
pub mod audio_level;
pub mod audio_spectrum;
pub mod authoring;
pub mod backup;
pub mod bindings;
pub mod buttons;
pub mod capability;
pub mod capture;
#[cfg(target_os = "linux")]
pub mod bridge;
pub mod cast;
pub mod clipboard;

/// The suite's lock for process-global seams.
///
/// Several seams in this crate are process-global by nature — the IPC spawn policy
/// ([`ipc`]), the GNOME Desktop Bridge transport ([`bridge`]), the desktop-act command recorder
/// ([`desktop_act`]) — because that is the only shape a real desktop has. Tests that install one of
/// them take THIS lock, and the lock is the reason there is one: two guards over one global is a
/// flake that presents as a product bug, and a test that silently runs against another test's stub is
/// how a broken reply parser stays green.
///
/// Test-only: every user is inside `#[cfg(test)]` in this crate, and no `tests/` integration test
/// takes it (the earlier comment claimed one did; none does). Gated so the seam lock does not ship in
/// release — the same rule `ipc`'s transport seam follows.
#[cfg(test)]
#[doc(hidden)]
pub mod testkit {
    use std::sync::{Mutex, OnceLock};

    /// Take it before installing a process-global seam, and hold it for the whole test.
    pub fn seam_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
/// One bounded subprocess helper for every Linux seam that shells out (see [`ipc`]).
pub mod ipc;
pub mod clipboard_transform;
#[cfg(target_os = "linux")]
pub(crate) mod clipboard_linux;
pub mod confirm;
pub mod controls;
pub mod curtain;
pub mod device;
#[cfg(target_os = "linux")]
pub mod desktop;
#[cfg(target_os = "linux")]
pub mod desktop_act;
#[cfg(target_os = "linux")]
pub mod screenshot_tools;
#[cfg(target_os = "linux")]
pub mod desktop_verify;
#[cfg(target_os = "linux")]
pub mod pad_linux;
#[cfg(target_os = "linux")]
pub mod pad_rumble_linux;
#[cfg(target_os = "linux")]
pub mod x11_wm;
pub mod dialect;
pub mod dpi_origin;
pub mod discover;
pub mod effects;
pub mod engine;
pub mod executor;
pub mod failpoint;
pub mod feel;
pub mod feel_intent;
#[cfg(windows)]
pub mod gameinput;
#[cfg(windows)]
pub mod hid_haptics;
pub mod gesture;
pub mod glyph;
pub mod haptics;
pub mod gwyph;
pub mod hidpp;
pub mod honesty;
pub mod hook;
pub mod import;
pub mod intent;
pub mod knob;
pub mod intercept;
#[cfg(target_os = "linux")]
pub mod linux_input;
pub mod latency;
pub mod livesync;
pub mod layers;
pub mod layout;
pub mod lighting;
pub mod logos;
pub mod macros;
pub mod manage;
pub mod mic_state;
pub mod obs_hook;
pub mod pad;
pub mod pattern;
pub mod pocket;
pub mod prof;
pub mod profile;
pub mod protocol;
pub mod radial;
pub mod registry;
pub mod rhythm;
pub mod runroot;
pub mod salvage;
pub mod safety;
pub mod session_undo;
pub mod scene;
pub mod screenshot;
#[cfg(target_os = "linux")]
mod screenshot_linux;
pub mod screen_ambient;
pub mod sensors;
pub mod setup;
pub mod shapes;
pub mod spectrum;
pub mod spellweaving;
pub mod synapse;
pub mod synth;
pub mod sys_stats;
pub mod timing;
pub mod tone;
pub mod transport;
pub mod twin;
pub mod user_effects;
pub mod vitals;
pub mod worker;
pub mod writes;
