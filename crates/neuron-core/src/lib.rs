// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::float_cmp, clippy::drop_non_drop, clippy::field_reassign_with_default))]
// Windows `Instant` counts from boot, so `Instant - Duration` panics early in a session; use
// `timing::ago`. This crate does not inherit the workspace lint table, so the guard lives here.
#![cfg_attr(not(test), warn(clippy::unchecked_time_subtraction))]

//! Neuron — open, lightweight control for Razer devices. The anti-Synapse.
//!
//! Design principle: **semantics in code, wiring in data**. Capability *types* live in
//! Rust (typed, testable); every device-specific detail (VID/PIDs, transaction-id,
//! command class/id, control interface) lives in `devices/*.toml`. New device = plug it
//! in: [`synth`] probes its getter space and writes `devices/auto/<dialect>-<pid>.toml` for it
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
pub mod assist;
pub mod badge;
pub mod artnet;
pub mod atlas;
pub mod audio;
pub mod audio_level;
pub mod audio_spectrum;
pub mod authoring;
pub mod backup;
pub mod bindings;
pub mod buttons;
pub mod calibrate;
pub mod capability;
pub mod capture;
pub mod cast;
pub mod clipboard;
pub mod clipboard_transform;
pub mod confirm;
pub mod compat;
pub mod controls;
pub mod curtain;
pub mod defcheck;
pub mod device;
pub mod device_visual;
pub mod dialect;
pub mod dpi_origin;
pub mod devcheck;
pub mod dynlight;
pub mod family;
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
pub mod sensa;
pub mod gwyph;
pub mod ble_hid;
pub mod facet;
pub mod bench_assistive;
pub mod desk_hardware;
pub mod desk_rescue;
pub mod legacy_surfaces;
pub mod nintendo;
pub mod physical_world;
pub mod pos_rhythm_scales;
pub mod remote_control;
pub mod retro_adapters;
pub mod retro_bus;
pub mod dualsense;
pub mod fringe_hid;
pub mod hall_effect;
pub mod opentrack;
pub mod razer_universal;
pub mod router;
pub mod status_beacon;
pub mod streamdeck;
pub mod wled;
pub mod haptics_universal;
pub mod hidpp;
pub mod lamparray;
pub mod via;
pub mod honesty;
pub mod hook;
pub mod import;
pub mod intent;
pub mod knob;
pub mod intercept;
pub mod latency;
pub mod livesync;
pub mod layers;
pub mod layout;
pub mod lighting;
pub mod lightprobe;
pub mod logos;
pub mod macros;
pub mod manage;
pub mod mic_state;
pub mod midi;
pub mod midi_transport;
pub mod obs_hook;
pub mod pad;
pub mod pairing;
pub mod pattern;
pub mod pocket;
pub mod prof;
pub mod profile;
pub mod protocol;
pub mod radial;
pub mod registry;
pub mod report;
pub mod rhythm;
pub mod runroot;
pub mod salvage;
pub mod safety;
pub mod session_undo;
pub mod scene;
pub mod screenshot;
pub mod screen_ambient;
pub mod sensors;
pub mod setup;
pub mod shapes;
pub mod spectrum;
pub mod spellweaving;
pub mod stacksense;
pub mod synapse;
pub mod synth;
pub mod sys_stats;
pub mod timing;
pub mod tone;
pub mod tourbox;
pub mod transport;
pub mod twin;
pub mod universal_bridge;
pub mod universal_runtime;
pub mod update;
pub mod palettes;
pub mod share;
pub mod user_effects;
pub mod vitals;
pub mod worker;
pub mod writes;
pub mod budget_peripherals;
pub mod ddcci;
pub mod elgato_light;
pub mod hid_telephony;
pub mod hid_ups;
pub mod lan_lights;
pub mod hid_digitizer;
pub mod mcu_surface;
pub mod mqtt;
pub mod uvc_camera;
pub mod corp_desk;
pub mod flight_panels;
pub mod sim_telemetry;
pub mod visca;
pub mod ambient_workplace;
pub mod hid_pos_scanner;
pub mod xkeys;
pub mod ambient_lan_rgb;
pub mod fringe_corp_input;
pub mod env_desk;
pub mod studio_control;
pub mod argb_ecosystem;
pub mod signal;
pub mod eink_industrial;
pub mod open_desk;
pub mod hardware_forensics;
pub mod host_diag;
pub mod oem_rgb;
pub mod semantic_display;
pub mod osc;
pub mod wyvrn_catalog;
pub mod zone_resample;
