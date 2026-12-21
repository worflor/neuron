// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Unified universal peripheral bridge into Neuron's single `Trigger -> Action` spine and
//! protocol-agnostic [`UniversalLightingSink`].
//!
//! Architecture invariant: Neuron NEVER creates a parallel dispatch loop for fringe hardware.
//! Every universal peripheral input — Stream Deck keys/dials/touch, TourBox buttons/rotaries,
//! SpaceMouse 6-DoF buttons/axes, Plover steno chords, OpenTrack head/gaze transitions, Surface
//! Dial rotation/press, HID Sensor presence/ambient thresholds, and Hall-Effect analog edges —
//! projects deterministically onto [`Trigger::Input`] on dedicated synthetic usage pages
//! (`0xFF80..=0xFF88`), so every existing `Rule`, `HyperShift` layer, macro, and `Action` works
//! uniformly across all hardware.

use std::net::UdpSocket;

use anyhow::Result;

use crate::dualsense::{DualSenseBackend, DualSenseOutputState};
use crate::engine::Trigger;
use crate::fringe_hid::{HidSensorReading, RadialDialEvent};
use crate::hall_effect::AnalogEdgeEvent;
use crate::midi::MidiMessage;
use crate::opentrack::OpenTrackEvent;
use crate::registry::CanonicalPid;
use crate::status_beacon::StatusBeaconBackend;
use crate::streamdeck::{StreamDeckInput, TouchEvent};
use crate::tourbox::{TourBoxEvent, TourBoxRotary};
use crate::wled::WledBackend;

/// Synthetic non-colliding HID Usage Pages for projecting universal peripherals onto `Trigger::Input`.
pub const PAGE_STREAMDECK: u16 = 0xFF80;
pub const PAGE_TOURBOX: u16 = 0xFF81;
pub const PAGE_SPACEMOUSE: u16 = 0xFF82;
pub const PAGE_PLOVER_STENO: u16 = 0xFF83;
pub const PAGE_OPENTRACK: u16 = 0xFF84;
pub const PAGE_RADIAL_DIAL: u16 = 0xFF85;
pub const PAGE_HID_SENSOR: u16 = 0xFF86;
pub const PAGE_HALL_EFFECT: u16 = 0xFF87;
pub const PAGE_MIDI: u16 = 0xFF88;

/// Unified edge event emitted by any universal peripheral decoder before spine projection.
#[derive(Debug, Clone, PartialEq)]
pub enum UniversalInputEvent {
    /// Standard HID 1.11 / BLE HOGP `(usage_page, usage)` press.
    HidUsage { page: u16, usage: u16 },
    /// Stream Deck key press (`0..key_count`), dial push (`0x0100 + dial`), dial CW/CCW (`0x0200` / `0x0300`), or touch (`0x0400..0x0402`).
    StreamDeck(StreamDeckInput),
    /// TourBox button press or rotary CW/CCW tick.
    TourBox(TourBoxEvent),
    /// SpaceMouse button press (`0..31`).
    SpaceMouseButton { button_idx: u8 },
    /// Plover HID completed steno chord (hashed into a stable 16-bit chord usage ID).
    PloverChord { chord_mask: u64 },
    /// OpenTrack 6-DoF head/gaze edge transition.
    OpenTrack(OpenTrackEvent),
    /// Surface Dial / HID Radial Controller press or CW/CCW rotation.
    RadialDial(RadialDialEvent),
    /// HID Sensor Page `0x20` presence/illuminance reading.
    HidSensor(HidSensorReading),
    /// Hall-Effect keyboard software Rapid-Trigger / actuation press edge.
    HallEffect(AnalogEdgeEvent),
    /// MIDI 1.0 NoteOn (`0x0000 | ch<<8 | note`) or ControlChange (`0x1000 | ch<<8 | cc`).
    Midi(MidiMessage),
}

/// Project any [`UniversalInputEvent`] onto Neuron's single [`Trigger::Input`] spine.
/// Returns `Vec<Trigger>` because a single report (e.g. Stream Deck simultaneous keys or dial
/// turns) can fire multiple independent triggers.
#[must_use]
pub fn project_to_triggers(
    event: &UniversalInputEvent,
    pid: Option<CanonicalPid>,
) -> Vec<Trigger> {
    let mut out = Vec::new();
    match event {
        UniversalInputEvent::HidUsage { page, usage } => {
            out.push(Trigger::Input {
                page: *page,
                usage: *usage,
                pid,
            });
        }
        UniversalInputEvent::StreamDeck(sd) => match sd {
            StreamDeckInput::Keys(keys) => {
                for (i, &pressed) in keys.iter().take(256).enumerate() {
                    if pressed {
                        out.push(Trigger::Input {
                            page: PAGE_STREAMDECK,
                            usage: i as u16,
                            pid,
                        });
                    }
                }
            }
            StreamDeckInput::DialPush(dials) => {
                for (i, &pressed) in dials.iter().take(256).enumerate() {
                    if pressed {
                        out.push(Trigger::Input {
                            page: PAGE_STREAMDECK,
                            usage: 0x0100u16.saturating_add(i as u16),
                            pid,
                        });
                    }
                }
            }
            StreamDeckInput::DialTurn(deltas) => {
                for (i, &delta) in deltas.iter().take(256).enumerate() {
                    if delta > 0 {
                        out.push(Trigger::Input {
                            page: PAGE_STREAMDECK,
                            usage: 0x0200u16.saturating_add(i as u16),
                            pid,
                        });
                    } else if delta < 0 {
                        out.push(Trigger::Input {
                            page: PAGE_STREAMDECK,
                            usage: 0x0300u16.saturating_add(i as u16),
                            pid,
                        });
                    }
                }
            }
            StreamDeckInput::Touch(t) => {
                let usage = match t {
                    TouchEvent::ShortPress { .. } => 0x0400,
                    TouchEvent::LongPress { .. } => 0x0401,
                    TouchEvent::Drag { .. } => 0x0402,
                };
                out.push(Trigger::Input {
                    page: PAGE_STREAMDECK,
                    usage,
                    pid,
                });
            }
        },
        UniversalInputEvent::TourBox(tb) => match tb {
            TourBoxEvent::Button { button, pressed: true } => {
                out.push(Trigger::Input {
                    page: PAGE_TOURBOX,
                    usage: u16::from(*button as u8),
                    pid,
                });
            }
            TourBoxEvent::Rotate { rotary, delta } if *delta != 0 => {
                let base = match rotary {
                    TourBoxRotary::Knob => 0x0100,
                    TourBoxRotary::Scroll => 0x0110,
                    TourBoxRotary::Dial => 0x0120,
                };
                let usage = if *delta > 0 { base + 1 } else { base + 2 };
                out.push(Trigger::Input {
                    page: PAGE_TOURBOX,
                    usage,
                    pid,
                });
            }
            _ => {}
        },
        UniversalInputEvent::SpaceMouseButton { button_idx } => {
            out.push(Trigger::Input {
                page: PAGE_SPACEMOUSE,
                usage: u16::from(*button_idx),
                pid,
            });
        }
        UniversalInputEvent::PloverChord { chord_mask } if *chord_mask != 0 => {
            // Deterministic FNV-1a 16-bit fold of the 64-bit steno chord bitmask
            let hash = fold_u64_to_u16(*chord_mask);
            out.push(Trigger::Input {
                page: PAGE_PLOVER_STENO,
                usage: hash,
                pid,
            });
        }
        UniversalInputEvent::OpenTrack(ev) => {
            let usage = match ev {
                OpenTrackEvent::LeanInEntered => 0x0001,
                OpenTrackEvent::LeanInExited => 0x0002,
                OpenTrackEvent::GazeAwayEntered => 0x0003,
                OpenTrackEvent::GazeAwayExited => 0x0004,
            };
            out.push(Trigger::Input {
                page: PAGE_OPENTRACK,
                usage,
                pid,
            });
        }
        UniversalInputEvent::RadialDial(d) => {
            if d.button_pressed {
                out.push(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0001,
                    pid,
                });
            }
            if d.rotation_delta > 0 {
                out.push(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0002,
                    pid,
                });
            } else if d.rotation_delta < 0 {
                out.push(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0003,
                    pid,
                });
            }
        }
        UniversalInputEvent::HidSensor(reading) => match reading {
            HidSensorReading::HumanPresence(present) => {
                out.push(Trigger::Input {
                    page: PAGE_HID_SENSOR,
                    usage: if *present { 0x0001 } else { 0x0002 },
                    pid,
                });
            }
            HidSensorReading::IlluminanceLux(lux) if lux.is_finite() && *lux >= 0.0 => {
                // Quantize into coarse ambient bands (dark < 20 lux, dim < 150, bright >= 150)
                let usage = if *lux < 20.0 {
                    0x0010
                } else if *lux < 150.0 {
                    0x0011
                } else {
                    0x0012
                };
                out.push(Trigger::Input {
                    page: PAGE_HID_SENSOR,
                    usage,
                    pid,
                });
            }
            HidSensorReading::IlluminanceLux(_) => {}
        },
        UniversalInputEvent::Midi(msg) => match msg {
            MidiMessage::NoteOn { channel, note, velocity } if *velocity > 0 => {
                out.push(Trigger::Input {
                    page: PAGE_MIDI,
                    usage: (u16::from(*channel & 0x0F) << 8) | u16::from(*note & 0x7F),
                    pid,
                });
            }
            MidiMessage::ControlChange { channel, controller, value } if *value > 0 => {
                out.push(Trigger::Input {
                    page: PAGE_MIDI,
                    usage: 0x1000 | (u16::from(*channel & 0x0F) << 8) | u16::from(*controller & 0x7F),
                    pid,
                });
            }
            _ => {}
        },
        UniversalInputEvent::HallEffect(edge) if edge.pressed => {
            out.push(Trigger::Input {
                page: PAGE_HALL_EFFECT,
                usage: edge.scancode,
                pid,
            });
        }
        _ => {}
    }
    out
}

/// Deterministic 16-bit FNV-1a fold for 64-bit steno chord masks (never returns `0`).
#[must_use]
pub fn fold_u64_to_u16(mask: u64) -> u16 {
    let mut h: u32 = 0x811C_9DC5;
    for b in mask.to_be_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let folded = ((h >> 16) ^ (h & 0xFFFF)) as u16;
    if folded == 0 { 1 } else { folded }
}

// ============================================================================
// Universal Lighting Sink (WLED + Status Beacons + DualSense Lightbar)
// ============================================================================

/// Compute the mean RGB color of a frame for single-zone sinks (beacons, DualSense lightbar).
#[must_use]
pub fn mean_rgb(pixels: &[[u8; 3]]) -> [u8; 3] {
    if pixels.is_empty() {
        return [0, 0, 0];
    }
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    for &[pr, pg, pb] in pixels {
        r += u64::from(pr);
        g += u64::from(pg);
        b += u64::from(pb);
    }
    let n = pixels.len() as u64;
    [(r / n) as u8, (g / n) as u8, (b / n) as u8]
}

/// Protocol-agnostic lighting sink unifying LAN WLED strips/matrices, USB HID status beacons,
/// and DualSense lightbars behind a single `push_frame(&[[u8; 3]])` call.
pub enum UniversalLightingSink {
    Wled { backend: WledBackend, socket: UdpSocket },
    StatusBeacon(StatusBeaconBackend),
    DualSense(DualSenseBackend),
}

impl UniversalLightingSink {
    /// Push a rendered RGB frame to the underlying peripheral, downsampling to mean RGB for
    /// single-zone beacons and controller lightbars.
    pub fn push_frame(&self, pixels: &[[u8; 3]]) -> Result<()> {
        match self {
            Self::Wled { backend, socket } => {
                let _ = backend.send_frame(socket, pixels)?;
                Ok(())
            }
            Self::StatusBeacon(beacon) => {
                let [r, g, b] = mean_rgb(pixels);
                beacon.set_rgb(r, g, b)
            }
            Self::DualSense(ds) => {
                let rgb = mean_rgb(pixels);
                ds.write_state(DualSenseOutputState {
                    lightbar_rgb: Some(rgb),
                    ..DualSenseOutputState::default()
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tourbox::TourBoxButton;

    #[test]
    fn projects_fringe_events_onto_single_trigger_input_spine() {
        let tb = project_to_triggers(
            &UniversalInputEvent::TourBox(TourBoxEvent::Button {
                button: TourBoxButton::Tall,
                pressed: true,
            }),
            None,
        );
        assert_eq!(tb, vec![Trigger::Input { page: PAGE_TOURBOX, usage: 0x00, pid: None }]);

        let sd = project_to_triggers(
            &UniversalInputEvent::StreamDeck(StreamDeckInput::DialTurn(vec![0, -1, 2, 0])),
            None,
        );
        assert_eq!(
            sd,
            vec![
                Trigger::Input { page: PAGE_STREAMDECK, usage: 0x0301, pid: None },
                Trigger::Input { page: PAGE_STREAMDECK, usage: 0x0202, pid: None },
            ]
        );

        let ot = project_to_triggers(
            &UniversalInputEvent::OpenTrack(OpenTrackEvent::GazeAwayEntered),
            None,
        );
        assert_eq!(ot, vec![Trigger::Input { page: PAGE_OPENTRACK, usage: 0x0003, pid: None }]);

        let he = project_to_triggers(
            &UniversalInputEvent::HallEffect(AnalogEdgeEvent { scancode: 0x1A, pressed: true }),
            None,
        );
        assert_eq!(he, vec![Trigger::Input { page: PAGE_HALL_EFFECT, usage: 0x1A, pid: None }]);
    }

    #[test]
    fn mean_rgb_handles_empty_and_multi_pixel_frames() {
        assert_eq!(mean_rgb(&[]), [0, 0, 0]);
        assert_eq!(mean_rgb(&[[255, 0, 0], [0, 255, 0], [0, 0, 255]]), [85, 85, 85]);
    }
}
