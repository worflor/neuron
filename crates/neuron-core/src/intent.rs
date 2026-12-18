// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Shared daemon intent execution for resident runtimes.
//!
//! `Action` stays stateless: it can describe a DPI/profile/scroll request, but it has no device
//! handle and no active-profile cursor. GUI and CLI runtimes provide those here, so the device and
//! profile intent behavior has one implementation while app/window/instrument intents remain with
//! the resident app.

use crate::action::Intent;
use crate::capability as cap;
use crate::device::{Device, DeviceSession};
use crate::profile::{self, Profile};

pub trait ProfileCursor {
    fn active_profile(&self) -> String;
    fn set_active_profile(&mut self, name: &str);
}

pub struct ProcessProfileCursor;

impl ProfileCursor for ProcessProfileCursor {
    fn active_profile(&self) -> String {
        profile::active()
    }

    fn set_active_profile(&mut self, name: &str) {
        profile::set_active(name);
    }
}

/// The next DPI for a [`Intent::DpiCycle`]: WITH `stages` it's the next stage's value (snap current to
/// the nearest stage, step, wrap); WITHOUT, a ±200 nudge so a stage-less setup still moves. Pure +
/// testable — the cycle's whole policy in one place.
fn next_dpi(cur: u16, step: i32, stages: &[u16]) -> u16 {
    if stages.is_empty() {
        return (i32::from(cur) + step * 200).clamp(100, 30_000) as u16;
    }
    let idx = stages
        .iter()
        .enumerate()
        .min_by_key(|(_, &s)| (i32::from(s) - i32::from(cur)).abs())
        .map_or(0, |(i, _)| i);
    let n = stages.len() as i32;
    let next = (idx as i32 + step).rem_euclid(n) as usize;
    stages[next].clamp(100, 30_000)
}

/// Run the shared device/profile subset of [`Intent`].
///
/// Returns `None` for app/window/instrument intents that only `neuron-app` can satisfy.
///
/// `cause` says WHERE this intent came from, and only the caller can know: the same `DpiSet` is a
/// macro verb here and a bound key there, and the onboard DPI button arrives as a `DpiCycle` that is
/// the user's thumb rather than software. It is threaded into every DPI write this runs (see
/// [`crate::dpi_origin`]) so the announce those writes provoke is recognised as ours, and it decides
/// whether the result becomes durable intent.
pub fn run_shared_intent(
    devices: &mut DeviceSession<'_>,
    cursor: &mut impl ProfileCursor,
    intent: &Intent,
    cause: crate::dpi_origin::Cause,
) -> Option<String> {
    run_shared_intent_observe(devices, cursor, intent, cause, |_| {})
}

/// Like [`run_shared_intent`], with the verified profile apply report delivered to the caller.
/// Rejected intents, paused writes, and unavailable profiles never invoke the observer.
pub fn run_shared_intent_observe(
    devices: &mut DeviceSession<'_>,
    cursor: &mut impl ProfileCursor,
    intent: &Intent,
    cause: crate::dpi_origin::Cause,
    on_profile_applied: impl FnMut(&crate::profile::ApplyReport),
) -> Option<String> {
    run_intent(devices, cursor, intent, cause, None, on_profile_applied, |_, _, _| {})
}

/// Run a firmware button's shared intent. Single-device intents use the open device that
/// emitted the press. Profile cycling retains its process-wide settings scope.
pub fn run_deferred_button_intent(
    devices: &mut DeviceSession<'_>,
    cursor: &mut impl ProfileCursor,
    intent: &Intent,
    source: &Device,
) -> Option<String> {
    run_deferred_button_intent_observe_dpi(devices, cursor, intent, source, |_, _, _| {})
}

/// Like [`run_deferred_button_intent`], and reports a verified DPI change to the caller.
/// The observer runs only after a successful write/read-back and only when the DPI changed.
pub fn run_deferred_button_intent_observe_dpi(
    devices: &mut DeviceSession<'_>,
    cursor: &mut impl ProfileCursor,
    intent: &Intent,
    source: &Device,
    on_dpi_applied: impl FnMut(u16, String, u16),
) -> Option<String> {
    run_intent(
        devices,
        cursor,
        intent,
        crate::dpi_origin::Cause::UserCycled,
        Some(source),
        |_| {},
        on_dpi_applied,
    )
}

fn with_target_device<T>(
    devices: &mut DeviceSession<'_>,
    source: Option<&Device>,
    cmd: &str,
    mut op: impl FnMut(&Device) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match source {
        Some(device) => {
            anyhow::ensure!(device.def.has_command(cmd), "device has no '{cmd}' command");
            op(device)
        }
        None => devices.with_writable(cmd, op),
    }
}

fn run_intent(
    devices: &mut DeviceSession<'_>,
    cursor: &mut impl ProfileCursor,
    intent: &Intent,
    cause: crate::dpi_origin::Cause,
    source: Option<&Device>,
    mut on_profile_applied: impl FnMut(&crate::profile::ApplyReport),
    mut on_dpi_applied: impl FnMut(u16, String, u16),
) -> Option<String> {
    use Intent::{Teleport, Whiteboard, Knockback, Glance, Summon, Banish, Pin, Kill, Tether, Dial, Control, Echo, DpiSet, DpiCycle, ScrollStageCycle, GameMode, ProfileSwitch, ProfileCycle, LightingLayer, Undo};

    match intent {
        Teleport | Whiteboard | Knockback | Glance(_) | Summon(..) | Banish(_) | Pin(_)
        | Kill(_) | Tether(..) | Dial(_) | Control => return None,
        LightingLayer(_) => return Some("lighting layer unavailable: this runtime has no active lighting compositor".into()),
        Undo => return Some("undo unavailable: this runtime has no session restore adapter".into()),
        Echo => return Some("echo is handled by the dispatch executor".into()),
        _ => {}
    }

    if crate::writes::writes_paused() {
        return Some("[writes paused]".into());
    }

    Some(match intent {
        DpiSet(dpi) => {
            // Clamp to the device's sane range (same band the cycle uses) so a stray config value
            // can't ask the mouse for an impossible sensitivity.
            let dpi = (*dpi).clamp(100, 30_000);
            match with_target_device(devices, source, "set_dpi", |d| {
                // Volatile, as DpiCycle: a bind or macro loop must not wear onboard flash, and the
                // durable intent this records is what wake reasserts heal from.
                cap::set_dpi(d, dpi, dpi, cap::Store::Volatile, cause)?;
                Ok((d.pid, d.dpi_unit.clone())) // preserve the selected physical unit in the confirm baseline
            }) {
                Ok((pid, unit)) => {
                    // confirmation fires ONLY past the committed write (set is absolute — no prior
                    // read, so no old→new).
                    crate::confirm::dpi_unit(pid, &unit, u32::from(dpi), None);
                    on_dpi_applied(pid, unit, dpi);
                    format!("DPI -> {dpi}")
                }
                Err(e) => format!("DPI set failed: {e}"),
            }
        }
        DpiCycle(dir) => {
            // The CONTRACT is "cycle the user's CONFIGURED stages", resolved in trust order:
            //   1. the active profile's `dpi_stages` (explicit config wins);
            //   2. else the DEVICE's persisted onboard stage table — what the FEEL page writes and
            //      what the firmware itself walks in normal mode. This tier keeps the DPI button
            //      IDENTICAL across the custody line: in driver mode the firmware defers the button
            //      to us, and "own the buttons" means walking the device's own stages, not a
            //      software-only list (the empty-profile ±200-nudge regression, 2026-07-08);
            //   3. else a ±200 nudge, so a genuinely stage-less setup still does something sensible.
            let profile_stages: Vec<u16> = Profile::load(&cursor.active_profile())
                .map(|p| p.dpi_stages)
                .unwrap_or_default();
            let result = with_target_device(devices, source, "set_dpi", |d| {
                let stages = if profile_stages.is_empty() {
                    crate::writes::read_persisted_dpi_stages(d)
                } else {
                    profile_stages.clone()
                };
                let cur = cap::dpi(d).map(|(x, _)| x)?;
                let next = next_dpi(cur, dir.step(), &stages);
                cap::set_dpi(d, next, next, cap::Store::Volatile, cause)?;
                Ok((d.pid, d.dpi_unit.clone(), cur, next))
            });
            match result {
                Ok((pid, unit, cur, next)) => {
                    // the read-back gave us the prior DPI too — a true old→new confirmation.
                    crate::confirm::dpi_unit(pid, &unit, u32::from(next), Some(u32::from(cur)));
                    if cur != next {
                        on_dpi_applied(pid, unit, next);
                    }
                    format!("DPI cycle {} -> {next}", dir.label())
                }
                Err(e) => format!("DPI cycle skipped ({e})"),
            }
        }
        ScrollStageCycle(dir) => {
            // Current stage and enabled count both come from the device: the firmware walks the
            // stage itself in normal mode, so a host-side cursor goes stale and then asks for a
            // stage the device rejects on every press.
            match with_target_device(devices, source, "set_scroll_stage", |d| {
                let (from, to, count) = crate::writes::cycle_device_scroll_stage(d, dir.step())?;
                Ok((d.pid, from, to, count))
            }) {
                Ok((pid, from, to, count)) => {
                    crate::confirm::scroll(pid, u32::from(to), u32::from(count), Some(u32::from(from)));
                    format!("scroll stage {} -> {to}", dir.label())
                }
                Err(e) => format!("scroll stage skipped ({e})"),
            }
        }
        GameMode => match with_target_device(devices, source, "set_game_mode", |d| {
            let on = !cap::game_mode(d)?;
            cap::set_game_mode(d, on)?;
            Ok(on)
        }) {
            Ok(true) => "game mode on · Win key off".into(),
            Ok(false) => "game mode off".into(),
            Err(e) => format!("game mode skipped ({e})"),
        },
        ProfileSwitch(name) => match Profile::load(name) {
            Ok(p) => {
                let prev = cursor.active_profile();
                // paint_lighting = false: an auto-switch applies device SETTINGS; lighting is left to
                // the caller's live compositor (the GUI streams it) so we never fight a running stream
                // for the device here. (Lighting-on-auto-switch in a headless daemon is a follow-up.)
                let rep = p.apply_with_session(devices, false);
                cursor.set_active_profile(name);
                on_profile_applied(&rep);
                profile::note_apply_report(name, &rep);
                // The gaming-mode guards are HOST-side policy, not a device write, so applying the
                // profile does not install them — this does. Without it an auto-switch (or a bound
                // profile key) changed your DPI but left the previous profile's Alt+Tab/Win
                // suppression exactly as it was: a game profile that never guarded anything, or a
                // guard that stayed on after you left the game. Set here, in the ONE place every
                // client switches through, rather than in each front end.
                crate::hook::set_policy(rep.gaming_mode);
                // ONE confirmation for the action you took (switching profiles), not one per field
                // the profile applied — those are its consequence, not a separate act.
                crate::confirm::profile(name, Some(&prev));
                format!("profile -> {name}: {}", rep.summary())
            }
            Err(e) => format!("profile '{name}': {e}"),
        },
        ProfileCycle(dir) => {
            // loadable profiles only — a file that won't parse is not somewhere to cycle TO.
            let names = profile::cycle_candidates();
            if names.is_empty() {
                return Some("profile cycle: none saved".into());
            }
            let idx = profile::cycle_index(&names, &cursor.active_profile(), dir.step());
            let name = names[idx].clone();
            match Profile::load(&name) {
                Ok(p) => {
                    let prev = cursor.active_profile();
                    let rep = p.apply_with_session(devices, false); // settings only (see ProfileSwitch)
                    cursor.set_active_profile(&name);
                    on_profile_applied(&rep);
                    profile::note_apply_report(&name, &rep);
                    crate::hook::set_policy(rep.gaming_mode); // see ProfileSwitch
                    crate::confirm::profile(&name, Some(&prev));
                    format!("profile cycle {} -> {name}: {}", dir.label(), rep.summary())
                }
                Err(e) => format!("profile cycle '{name}': {e}"),
            }
        }
        Teleport | Whiteboard | Knockback | Glance(_) | Summon(..) | Banish(_) | Pin(_)
        | Kill(_) | Echo | Tether(..) | Dial(_) | Control | LightingLayer(_) | Undo => {
            unreachable!("handled before shared write gate")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Intent, WindowPick};
    use crate::registry::Registry;

    #[derive(Default)]
    struct Cursor(String);

    impl ProfileCursor for Cursor {
        fn active_profile(&self) -> String {
            self.0.clone()
        }

        fn set_active_profile(&mut self, name: &str) {
            self.0 = name.to_string();
        }
    }

    #[test]
    fn app_intents_stay_with_the_resident_app() {
        let reg = Registry {
            devices: Vec::new(),
        };
        let mut devices = DeviceSession::new(&reg);
        let mut cursor = Cursor::default();

        let result = run_shared_intent(
            &mut devices,
            &mut cursor,
            &Intent::Banish(WindowPick::Focused),
            crate::dpi_origin::Cause::UserApplied,
        );
        assert_eq!(result, None);
    }

    #[test]
    fn dpi_cycle_walks_the_stage_list_and_wraps() {
        let stages = [800u16, 1600, 3200];
        assert_eq!(next_dpi(800, 1, &stages), 1600);
        assert_eq!(next_dpi(1600, 1, &stages), 3200);
        assert_eq!(next_dpi(3200, 1, &stages), 800, "wrap up");
        assert_eq!(next_dpi(800, -1, &stages), 3200, "wrap down");
        // a value between stages snaps to the nearest, then steps from there
        assert_eq!(next_dpi(1500, 1, &stages), 3200, "nearest 1600 -> next 3200");
        // no stages -> ±200 nudge, clamped to the device band
        assert_eq!(next_dpi(1000, 1, &[]), 1200);
        assert_eq!(next_dpi(100, -1, &[]), 100, "clamp floor");
    }

    #[test]
    fn writes_paused_short_circuits_device_intents_before_opening_hardware() {
        let _serial = crate::transport::mock::test_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gate = crate::safety::GATE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = crate::writes::writes_paused();
        crate::writes::set_writes_paused(true);
        let reg = Registry {
            devices: Vec::new(),
        };
        let mut devices = DeviceSession::new(&reg);
        let mut cursor = Cursor::default();

        let dpi_result = run_shared_intent(
            &mut devices,
            &mut cursor,
            &Intent::DpiSet(800),
            crate::dpi_origin::Cause::UserApplied,
        );
        let mut observed = 0;
        let result = run_shared_intent_observe(
            &mut devices,
            &mut cursor,
            &Intent::ProfileSwitch("unavailable-profile".into()),
            crate::dpi_origin::Cause::UserApplied,
            |_| observed += 1,
        );

        crate::writes::set_writes_paused(saved);
        assert_eq!(dpi_result.as_deref(), Some("[writes paused]"));
        assert_eq!(result.as_deref(), Some("[writes paused]"));
        assert_eq!(observed, 0, "a refused profile intent cannot invalidate a held DPI snapshot");
    }

    #[test]
    fn deferred_dpi_set_and_game_mode_target_the_emitting_twin() {
        use crate::transport::{
            self,
            mock::{test_lock, Fault, MockBackend, MockDevice},
            DevicePath,
        };
        let _serial = test_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gate = crate::safety::GATE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mouse_def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        let kbd_def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-blackwidow-chroma-v2.toml")).unwrap();
        let reg = Registry { devices: vec![mouse_def.clone(), kbd_def.clone()] };

        let mut backend = MockBackend::new();
        let mut mouse = |unit: &str| {
            let mut d = MockDevice::razer(0x00A7, "Naga V2 Pro")
                .answering(0x00, 0x84, &[0x03, 0])
                .answering(0x04, 0x05, &[])
                .answering(0x04, 0x85, &[0, 0x06, 0x40, 0x06, 0x40]);
            d.info.usage_page = 1;
            d.info.usage = 2;
            d.info.path = DevicePath::from_str_for_tests(&format!(r"\\?\hid#vid_1532&pid_00a7&mi_02#{unit}"));
            backend.with(d)
        };
        let mouse_a = mouse("mouse-a");
        let mouse_b = mouse("mouse-b");

        let mut kbd = |unit: &str| {
            let mut d = MockDevice::razer(0x0221, "BlackWidow Chroma V2")
                .answering(0x03, 0x80, &[0x00, 0x08, 0x01])
                .answering(0x03, 0x00, &[])
                .faulting(Fault::ReplyBody(vec![0x00, 0x08, 0x00]));
            d.info.usage_page = 1;
            d.info.usage = 2;
            d.info.path = DevicePath::from_str_for_tests(&format!(r"\\?\hid#vid_1532&pid_0221&mi_02#{unit}"));
            backend.with(d)
        };
        let kbd_a = kbd("kbd-a");
        let kbd_b = kbd("kbd-b");
        let _bus = transport::install_backend(std::sync::Arc::new(backend));

        let mut devices = DeviceSession::new(&reg);
        let mut cursor = Cursor::default();

        let dev_mouse_b = Device::open_path(mouse_def, 0x00A7, &mouse_b.info.path).unwrap();
        let res = run_deferred_button_intent(&mut devices, &mut cursor, &Intent::DpiSet(1600), &dev_mouse_b);
        assert_eq!(res.as_deref(), Some("DPI -> 1600"));
        assert!(mouse_a.asked().is_empty(), "first mouse twin must not receive deferred DpiSet");
        assert!(mouse_b.asked().contains(&(0x04, 0x05)), "source mouse twin must receive DpiSet");

        let dev_kbd_b = Device::open_path(kbd_def, 0x0221, &kbd_b.info.path).unwrap();
        let res = run_deferred_button_intent(&mut devices, &mut cursor, &Intent::GameMode, &dev_kbd_b);
        assert_eq!(res.as_deref(), Some("game mode on · Win key off"));
        assert!(kbd_a.asked().is_empty(), "first keyboard twin must not receive deferred GameMode");
        assert_eq!(kbd_b.asked(), [(0x03, 0x80), (0x03, 0x00), (0x03, 0x80)]);
    }
}
