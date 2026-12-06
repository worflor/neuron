// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Rumble for Linux gamepads, over the kernel's force-feedback interface.
//!
//! # Why evdev's own FF interface
//!
//! Linux has no per-vendor haptics API to bind: every pad with motors exposes them through the same
//! force-feedback interface the kernel implements on top of each vendor driver, and its `Rumble`
//! effect carries BOTH motor strengths in one effect — `strong` (the heavy, low-frequency motor) and
//! `weak` (the light, high-frequency one). That is exactly the pair [`crate::haptics::Rumble`] carries,
//! so one sink covers every pad with motors instead of one sink per vendor: the same argument the pad
//! *reading* side makes for `BTN_SOUTH`.
//!
//! # One effect per pad, reused
//!
//! The FF protocol wants an effect uploaded (`EVIOCSFF`) before it can be played, and the kernel frees
//! an effect when its fd closes. So the upload is kept in a process-wide slot keyed by pad and reused:
//! a later strength change is an `update` on the same effect rather than a fresh upload, which spends
//! one of the device's finite effect slots once instead of once per rumble. `crate::haptics`'s
//! `topology_changed` hook drops the cache when the hardware moves under it.
//!
//! # No motors, no claim
//!
//! A pad whose driver publishes no `EV_FF` capability cannot be asked, and one whose node the user cannot
//! open for writing cannot be written to. Both are answered by "this sink does not own that pad", which
//! is what makes `neuron rumble` report "no motor backend" rather than promise a buzz.
//!
//! # What a Linux pad cannot do that a Windows pad can
//!
//! **Trigger motors.** An Xbox-protocol pad's triggers are rumble motors in their own right, and the
//! HID PID layer that reports them does not expose the FF knobs they need — a pad with four motors
//! still answers this interface with two. So [`crate::haptics::Rumble`]'s trigger values are accepted
//! and NOT driven here, rather than quietly mapped onto the wrong motor.

use crate::haptics::{Rumble, Sink};
use evdev::{AttributeSetRef, Device, FFEffect, FFEffectCode, FFEffectData, FFEffectKind, FFReplay, FFTrigger};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One pad's uploaded effect. The effect owns its node's fd, and the kernel frees the effect when that
/// fd closes — so the handle IS the resource, and it is kept alive here rather than dropped between
/// rumbles.
type Effect = Arc<Mutex<FFEffect>>;

/// The effects this sink has uploaded, keyed by the same key [`crate::pad_linux`] publishes a pad's
/// sticks under.
static EFFECTS: std::sync::OnceLock<Mutex<Option<HashMap<String, Effect>>>> = std::sync::OnceLock::new();

fn slots() -> &'static Mutex<Option<HashMap<String, Effect>>> {
    EFFECTS.get_or_init(|| Mutex::new(None))
}

fn with_slots<R>(body: impl FnOnce(&mut HashMap<String, Effect>) -> R) -> R {
    let mut guard = slots()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    body(guard.get_or_insert_with(HashMap::new))
}

/// Forget every uploaded effect, which ends their playback. For the topology-change hook: a pad that
/// went away must stop rumbling without waiting for a process to close its fd.
pub fn forget_all() {
    with_slots(std::collections::HashMap::clear);
}

/// The kernel's two motor strengths from a rumble request, each 0..=65535.
///
/// Normalising by the LOUDER motor rather than clipping is what keeps the mix: a request of
/// `(2.0, 1.0)` — more than full on both, the shape `neuron rumble --over` produces — becomes `(1.0,
/// 0.5)` and the caller's 2:1 ratio reaches the hardware instead of becoming `(1.0, 1.0)`. A request
/// inside the range passes through untouched.
#[must_use]
pub fn magnitudes(rumble: &Rumble) -> (u16, u16) {
    let loudest = rumble.low.max(rumble.high).max(0.0);
    let (strong, weak) = if loudest <= 1.0 {
        (rumble.low.clamp(0.0, 1.0), rumble.high.clamp(0.0, 1.0))
    } else {
        (rumble.low / loudest, rumble.high / loudest)
    };
    let scale = |share: f32| (share * f32::from(u16::MAX)).round().clamp(0.0, f32::from(u16::MAX)) as u16;
    (scale(strong), scale(weak))
}

/// The upload for one pad: an `FF_RUMBLE` effect, which is the one effect type that carries both
/// motor strengths.
fn data(rumble: &Rumble) -> FFEffectData {
    let (strong_magnitude, weak_magnitude) = magnitudes(rumble);
    FFEffectData {
        direction: 0,
        trigger: FFTrigger::default(),
        replay: FFReplay::default(),
        kind: FFEffectKind::Rumble {
            strong_magnitude,
            weak_magnitude,
        },
    }
}

/// A pad's node, if this process can ask it about motors at all.
fn open(device: &str) -> Option<Device> {
    let node = crate::pad_linux::Pad::node_of(device)?;
    let device = Device::open(node).ok()?;
    // evdev's open falls back to a READ-ONLY fd when write access is denied — and FF upload
    // on a read-only fd always fails. Treat that as "cannot drive this pad" here rather
    // than reporting motor ownership the write path can never cash.
    use std::os::fd::AsRawFd;
    let flags = unsafe { libc::fcntl(device.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE == libc::O_RDONLY {
        return None;
    }
    Some(device)
}

/// Does this pad publish force feedback at all? A pad whose driver implements no FF effect has an empty
/// capability set, which is the honest "this pad has no motors".
fn has_motors(device: &Device) -> bool {
    device
        .supported_ff()
        .is_some_and(|set: &AttributeSetRef<FFEffectCode>| set.iter().any(|effect| effect == FFEffectCode::FF_RUMBLE))
}

/// The Linux force-feedback sink.
///
/// Zero-sized: the pad's uploaded effect lives in the slot above, and the node is opened only when an
/// effect has to be uploaded.
pub struct FfSink;

impl Sink for FfSink {
    /// Whether this pad's motors can be asked for, checked without writing to it.
    fn owns(&self, device: &str) -> bool {
        open(device).is_some_and(|node| has_motors(&node))
    }

    fn set(&self, device: &str, rumble: Rumble) -> bool {
        let silent = rumble.low <= f32::EPSILON && rumble.high <= f32::EPSILON;
        if silent {
            // Trigger-only requests drive NOTHING on this interface (two side motors only):
            // reporting them delivered would be a lie the caller folds into its own verdict.
            if unfulfilled(&rumble).is_some() {
                return false;
            }
            // Stopping does not need the node at all: the effect's own handle plays and stops it, and
            // silencing something that was never started must succeed — for a pad this sink owns.
            // A device with no effect and no motors owns nothing here, and must not claim the write.
            return match with_slots(|map| map.get(device).cloned()) {
                Some(effect) => effect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .stop()
                    .is_ok(),
                None => self.owns(device),
            };
        }
        // The effect is uploaded once per pad and updated thereafter.
        let existing = with_slots(|map| map.get(device).cloned());
        let effect = if let Some(effect) = existing {
            effect
        } else {
            let Some(mut node) = open(device) else { return false };
            if !has_motors(&node) {
                return false;
            }
            match node.upload_ff_effect(data(&rumble)) {
                Ok(uploaded) => {
                    let effect = Arc::new(Mutex::new(uploaded));
                    with_slots(|map| map.insert(device.to_string(), effect.clone()));
                    effect
                }
                Err(_) => return false,
            }
        };
        let mut guard = effect.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // An update first, then a play: the level and the playback are two separate requests, and a pad
        // that has stopped needs both to hear the new strength.
        guard.update(data(&rumble)).is_ok() && guard.play(1).is_ok()
    }
}

/// The sink to register, beside the Windows one.
pub fn sink() -> Box<dyn Sink> {
    Box::new(FfSink)
}

/// What a Linux rumble could not do, for a caller that wants to say more than "sent".
///
/// Trigger motors are the answer for every pad here: the force-feedback interface this arm speaks sets
/// two motor strengths, and an Xbox-protocol pad's triggers are neither of them.
#[must_use]
pub fn unfulfilled(rumble: &Rumble) -> Option<&'static str> {
    if rumble.left_trigger > 0.0 || rumble.right_trigger > 0.0 {
        Some("Linux force feedback drives the two side motors only; trigger motors are not driven")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two motor strengths are the whole point of `Rumble`, and this interface carries them
    /// separately: a heavy-only rumble must leave the light motor silent, not at a third of full.
    #[test]
    fn both_motors_travel_separately() {
        assert_eq!(magnitudes(&Rumble::OFF), (0, 0));
        let heavy = Rumble { low: 1.0, high: 0.0, left_trigger: 0.0, right_trigger: 0.0 };
        let light = Rumble { low: 0.0, high: 1.0, left_trigger: 0.0, right_trigger: 0.0 };
        assert_eq!(magnitudes(&heavy), (u16::MAX, 0), "heavy only: the light motor is silent");
        assert_eq!(magnitudes(&light), (0, u16::MAX), "light only: the heavy motor is silent");
        assert_eq!(
            magnitudes(&Rumble { low: 1.0, high: 1.0, left_trigger: 0.0, right_trigger: 0.0 }),
            (u16::MAX, u16::MAX)
        );
        assert_eq!(
            magnitudes(&Rumble { low: 0.5, high: 0.0, left_trigger: 0.0, right_trigger: 0.0 }),
            ((0.5 * f32::from(u16::MAX)).round() as u16, 0),
            "half of a 65535 range rounds up: 32767.5 is 32768"
        );
    }

    /// Asking for more than full on both axes scales them together rather than clipping one: the ratio
    /// a caller asked for is the ratio the hardware gets.
    #[test]
    fn over_full_scales_the_two_motors_together() {
        let (strong, weak) = magnitudes(&Rumble { low: 2.0, high: 1.0, left_trigger: 0.0, right_trigger: 0.0 });
        assert!(strong > weak, "the heavier axis keeps the larger share: {strong} vs {weak}");
        assert_eq!(strong, u16::MAX, "the louder axis takes the full range");
        assert_eq!(
            weak,
            (0.5 * f32::from(u16::MAX)).round() as u16,
            "and the quieter one keeps half of it, which is the 2:1 the caller asked for"
        );
        // And a normal request is untouched by that scaling.
        let (strong, weak) = magnitudes(&Rumble { low: 0.25, high: 0.75, left_trigger: 0.0, right_trigger: 0.0 });
        assert!(strong < weak, "the light motor was asked for more: {strong} vs {weak}");
        assert_eq!(
            strong,
            (0.25 * f32::from(u16::MAX)).round() as u16,
            "a request inside the range passes through unchanged"
        );
    }

    /// The upload is an `FF_RUMBLE` effect, because that is the one effect type that carries both motor
    /// strengths — a constant effect has a single level and would collapse them into one.
    #[test]
    fn the_upload_is_a_two_motor_rumble_effect() {
        let uploaded = data(&Rumble { low: 1.0, high: 0.0, left_trigger: 0.0, right_trigger: 0.0 });
        assert_eq!(
            FFEffectCode::from(uploaded.kind),
            FFEffectCode::FF_RUMBLE,
            "a constant effect cannot address the two motors separately"
        );
    }

    /// A device this sink has never heard of is not owned, and setting it changes nothing. Silencing it
    /// succeeds, because "stop something that was never started" is not a failure.
    #[test]
    fn an_unknown_device_is_never_claimed() {
        let sink = FfSink;
        assert!(!sink.owns("not a pad key"));
        assert!(!sink.owns("PowerA Xbox One wired controller [/dev/input/event29]"));
        assert!(!sink.set(
            "not a pad key",
            Rumble { low: 1.0, high: 1.0, left_trigger: 0.0, right_trigger: 0.0 }
        ));
        // `haptics::set`'s contract is "false when no backend owns the device" — that holds
        // for OFF too: an owned pad's silence succeeds, an unknown device owns nothing here.
        assert!(!sink.set("not a pad key", Rumble::OFF));
    }

    /// Trigger motors are named rather than mapped onto the wrong motor, because a pad with four motors
    /// still answering this interface with two is a real thing and a silent remap would be a lie.
    #[test]
    fn trigger_motors_are_named_as_not_driven() {
        let side_only = Rumble { low: 1.0, high: 0.5, left_trigger: 0.0, right_trigger: 0.0 };
        assert!(unfulfilled(&side_only).is_none());
        let with_trigger = Rumble { low: 1.0, high: 0.5, left_trigger: 1.0, right_trigger: 0.0 };
        let reason = unfulfilled(&with_trigger).expect("a trigger was asked for");
        assert!(reason.contains("trigger"), "{reason}");
    }
}