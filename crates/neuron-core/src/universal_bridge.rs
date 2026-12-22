// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Unified universal peripheral bridge into Neuron's single `Trigger -> Action` spine.
//!
//! Architecture invariant: Neuron NEVER creates a parallel dispatch loop for fringe hardware.
//! Every universal peripheral input — Stream Deck keys/dials/touch, TourBox buttons/rotaries,
//! SpaceMouse 6-DoF buttons/axes, Plover steno chords, OpenTrack head/gaze transitions, Surface
//! Dial rotation/press, HID Sensor presence/ambient thresholds, and Hall-Effect analog edges —
//! projects deterministically onto [`Trigger::Input`] on dedicated synthetic usage pages
//! (`0xFF80..=0xFF8D`), so every existing `Rule`, `HyperShift` layer, macro, and `Action` works
//! uniformly across all hardware.

use crate::engine::Trigger;
use crate::fringe_hid::{AmbientBand, HidSensorEdge, HidSensorReading, RadialDialEvent};
use crate::hall_effect::AnalogEdgeEvent;
use crate::midi::MidiMessage;
use crate::opentrack::OpenTrackEvent;
use crate::razer_universal::{NagaSidePlate, RazerPushEvent};
use crate::registry::CanonicalPid;
use crate::streamdeck::{StreamDeckInput, TouchEvent};
use crate::env_desk::AirQualityBand;
use crate::studio_control::SpeedEditorEvent;
use crate::tourbox::{TourBoxEvent, TourBoxRotary};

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
pub const PAGE_RAZER_PUSH: u16 = 0xFF89;
pub const PAGE_AIR_QUALITY: u16 = 0xFF8A;
pub const PAGE_MIC_MUTE: u16 = 0xFF8B;
pub const PAGE_SPEED_EDITOR: u16 = 0xFF8C;
pub const PAGE_KVM_SWITCH: u16 = 0xFF8D;
pub const PAGE_DUALSENSE: u16 = 0xFF8E;
pub const PAGE_NINTENDO: u16 = 0xFF8F;
pub const PAGE_MCU_SURFACE: u16 = 0xFF90;
pub const PAGE_XKEYS: u16 = 0xFF91;
pub const PAGE_POS_SCANNER: u16 = 0xFF92;
pub const PAGE_FRINGE_CORP: u16 = 0xFF93;
pub const PAGE_FOOT_SWITCH: u16 = 0xFF94;

/// Unified edge event emitted by any universal peripheral decoder before spine projection.
#[derive(Debug, Clone, PartialEq)]
pub enum UniversalInputEvent {
    /// Standard HID 1.11 / BLE HOGP `(usage_page, usage)` press.
    HidUsage { page: u16, usage: u16 },
    /// Stream Deck key press (`0..key_count`), dial push (`0x0100 + dial`), dial CW/CCW (`0x0200` / `0x0300`), or touch (`0x0400..0x0402`).
    /// Boxed so `UniversalInputEvent` stays 16 bytes for every 8 kHz mouse/keyboard/HID event.
    StreamDeck(Box<StreamDeckInput>),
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
    /// HID Sensor Page `0x20` raw presence/illuminance reading.
    HidSensor(HidSensorReading),
    /// HID Sensor Page `0x20` hysteresis-filtered edge transition from [`crate::fringe_hid::HidSensorTracker`].
    HidSensorEdge(HidSensorEdge),
    /// Hall-Effect keyboard software Rapid-Trigger / actuation press edge.
    HallEffect(AnalogEdgeEvent),
    /// MIDI 1.0 NoteOn (`0x0000 | ch<<8 | note`) or ControlChange (`0x1000 | ch<<8 | cc`).
    Midi(MidiMessage),
    /// Razer vendor HID push events (Naga side plates, Mouse Dock Pro dock/undock, DualLink wake, BW V4 Pro dial).
    RazerPush(RazerPushEvent),
    /// Environmental air-quality band transition (CO2Mini / Aranet4 BLE).
    AirQuality(AirQualityBand),
    /// Physical microphone mute edge (HyperX QuadCast 2 / USB-IF HID Telephony).
    MicMuteEdge { muted: bool },
    /// Blackmagic DaVinci Resolve Speed Editor jog/keys (`0x1EDB:0xDA0E`).
    SpeedEditor(SpeedEditorEvent),
    /// Hardware KVM active port switch (TESMart TCP/RS-232, 1-based port `1..=16`).
    KvmPortChanged { port: u8 },
    /// DualSense button press bitmask (`0..15` mapped to `PAGE_DUALSENSE`).
    DualSenseButtons { button_mask: u16 },
    /// Nintendo controller button bitmask (`PAGE_NINTENDO`).
    NintendoButtons { button_mask: u32 },
    /// Mackie Control Universal surface event (`PAGE_MCU_SURFACE`).
    McuSurfaceButton { note: u8 },
    /// X-keys programmable keypad button index (`PAGE_XKEYS`).
    XKeysButton { button_idx: u16 },
    /// HID POS barcode scan hash (`PAGE_POS_SCANNER`).
    PosBarcodeScan { hash: u16 },
    /// Contour Shuttle / Olympus / fringe corporate input button mask (`PAGE_FRINGE_CORP`).
    FringeCorpButton { button_idx: u16 },
    /// USB foot switch / pedal bitmask (`PAGE_FOOT_SWITCH`).
    FootSwitchPedal { pedal_mask: u8 },
}

/// Project any [`UniversalInputEvent`] onto Neuron's single [`Trigger::Input`] spine.
/// Zero-allocation visitor projecting any [`UniversalInputEvent`] onto Neuron's single
/// `Trigger::Input` spine without allocating intermediate `Vec<Trigger>` buffers.
pub fn visit_triggers(
    event: &UniversalInputEvent,
    pid: Option<CanonicalPid>,
    mut emit: impl FnMut(Trigger),
) {
    match event {
        UniversalInputEvent::HidUsage { page, usage } => {
            emit(Trigger::Input {
                page: *page,
                usage: *usage,
                pid,
            });
        }
        UniversalInputEvent::StreamDeck(sd) => match sd.as_ref() {
            StreamDeckInput::Keys(keys) => {
                for (i, &pressed) in keys.iter().take(256).enumerate() {
                    if pressed {
                        emit(Trigger::Input {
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
                        emit(Trigger::Input {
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
                        emit(Trigger::Input {
                            page: PAGE_STREAMDECK,
                            usage: 0x0200u16.saturating_add(i as u16),
                            pid,
                        });
                    } else if delta < 0 {
                        emit(Trigger::Input {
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
                emit(Trigger::Input {
                    page: PAGE_STREAMDECK,
                    usage,
                    pid,
                });
            }
        },
        UniversalInputEvent::TourBox(tb) => match tb {
            TourBoxEvent::Button { button, pressed: true } => {
                emit(Trigger::Input {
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
                emit(Trigger::Input {
                    page: PAGE_TOURBOX,
                    usage,
                    pid,
                });
            }
            _ => {}
        },
        UniversalInputEvent::SpaceMouseButton { button_idx } => {
            emit(Trigger::Input {
                page: PAGE_SPACEMOUSE,
                usage: u16::from(*button_idx),
                pid,
            });
        }
        UniversalInputEvent::PloverChord { chord_mask } if *chord_mask != 0 => {
            // Deterministic FNV-1a 16-bit fold of the 64-bit steno chord bitmask
            let hash = fold_u64_to_u16(*chord_mask);
            emit(Trigger::Input {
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
            emit(Trigger::Input {
                page: PAGE_OPENTRACK,
                usage,
                pid,
            });
        }
        UniversalInputEvent::RadialDial(d) => {
            if d.button_pressed {
                emit(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0001,
                    pid,
                });
            }
            if d.rotation_delta > 0 {
                emit(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0002,
                    pid,
                });
            } else if d.rotation_delta < 0 {
                emit(Trigger::Input {
                    page: PAGE_RADIAL_DIAL,
                    usage: 0x0003,
                    pid,
                });
            }
        }
        UniversalInputEvent::HidSensor(reading) => match reading {
            HidSensorReading::HumanPresence(present) => {
                emit(Trigger::Input {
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
                emit(Trigger::Input {
                    page: PAGE_HID_SENSOR,
                    usage,
                    pid,
                });
            }
            HidSensorReading::IlluminanceLux(_) => {}
        },
        UniversalInputEvent::HidSensorEdge(edge) => {
            let usage = match edge {
                HidSensorEdge::HumanPresence(true) => 0x0001,
                HidSensorEdge::HumanPresence(false) => 0x0002,
                HidSensorEdge::AmbientBand(AmbientBand::Dark) => 0x0010,
                HidSensorEdge::AmbientBand(AmbientBand::Dim) => 0x0011,
                HidSensorEdge::AmbientBand(AmbientBand::Bright) => 0x0012,
            };
            emit(Trigger::Input {
                page: PAGE_HID_SENSOR,
                usage,
                pid,
            });
        }
        UniversalInputEvent::Midi(msg) => match msg {
            MidiMessage::NoteOn { channel, note, velocity } if *velocity > 0 => {
                emit(Trigger::Input {
                    page: PAGE_MIDI,
                    usage: (u16::from(*channel & 0x0F) << 8) | u16::from(*note & 0x7F),
                    pid,
                });
            }
            MidiMessage::ControlChange { channel, controller, value } if *value > 0 => {
                emit(Trigger::Input {
                    page: PAGE_MIDI,
                    usage: 0x1000 | (u16::from(*channel & 0x0F) << 8) | u16::from(*controller & 0x7F),
                    pid,
                });
            }
            _ => {}
        },
        UniversalInputEvent::HallEffect(edge) if edge.pressed => {
            emit(Trigger::Input {
                page: PAGE_HALL_EFFECT,
                usage: edge.scancode,
                pid,
            });
        }
        UniversalInputEvent::RazerPush(ev) => {
            let usage = match ev {
                RazerPushEvent::NagaSidePlate(NagaSidePlate::Detached) => 0x0000,
                RazerPushEvent::NagaSidePlate(NagaSidePlate::TwoButton) => 0x0001,
                RazerPushEvent::NagaSidePlate(NagaSidePlate::SixButton) => 0x0002,
                RazerPushEvent::NagaSidePlate(NagaSidePlate::TwelveButton) => 0x0003,
                RazerPushEvent::NagaSidePlate(NagaSidePlate::Unknown(c)) => 0x0400 | u16::from(*c),
                RazerPushEvent::DockState { docked: true } => 0x0101,
                RazerPushEvent::DockState { docked: false } => 0x0100,
                RazerPushEvent::DockNearbyScan => 0x0102,
                RazerPushEvent::DualLinkConnected { device_type, .. } => {
                    use crate::razer_universal::DualLinkDeviceType;
                    let code = match device_type {
                        DualLinkDeviceType::Mouse => 1u8,
                        DualLinkDeviceType::Keyboard => 2u8,
                        DualLinkDeviceType::Headset => 3u8,
                        DualLinkDeviceType::GameController(c) | DualLinkDeviceType::Unknown(c) => *c,
                    };
                    0x0200 | u16::from(code)
                }
                RazerPushEvent::CommandDialPress => 0x0300,
            };
            emit(Trigger::Input {
                page: PAGE_RAZER_PUSH,
                usage,
                pid,
            });
        }
        UniversalInputEvent::AirQuality(band) => {
            let usage = match band {
                AirQualityBand::Good => 0x0001,
                AirQualityBand::Moderate => 0x0002,
                AirQualityBand::Poor => 0x0003,
                AirQualityBand::Critical => 0x0004,
            };
            emit(Trigger::Input {
                page: PAGE_AIR_QUALITY,
                usage,
                pid,
            });
        }
        UniversalInputEvent::MicMuteEdge { muted } => {
            emit(Trigger::Input {
                page: PAGE_MIC_MUTE,
                usage: if *muted { 0x0001 } else { 0x0002 },
                pid,
            });
        }
        UniversalInputEvent::SpeedEditor(ev) => match ev {
            SpeedEditorEvent::Keys(keys) => {
                for &kc in keys {
                    if kc != 0 && kc < 0x8000 {
                        emit(Trigger::Input {
                            page: PAGE_SPEED_EDITOR,
                            usage: kc,
                            pid,
                        });
                    }
                }
            }
            SpeedEditorEvent::Jog { mode, value } => {
                let base = match *mode {
                    1 => 0x8010, // shuttle
                    2 => 0x8020, // scroll
                    _ => 0x8000, // jog
                };
                if *value > 0 {
                    let ticks = (*value as u32).min(8);
                    for _ in 0..ticks {
                        emit(Trigger::Input {
                            page: PAGE_SPEED_EDITOR,
                            usage: base,
                            pid,
                        });
                    }
                } else if *value < 0 {
                    let ticks = value.unsigned_abs().min(8);
                    for _ in 0..ticks {
                        emit(Trigger::Input {
                            page: PAGE_SPEED_EDITOR,
                            usage: base + 1,
                            pid,
                        });
                    }
                }
            }
            SpeedEditorEvent::Battery { .. } => {}
        },
        UniversalInputEvent::KvmPortChanged { port } if *port > 0 => {
            emit(Trigger::Input {
                page: PAGE_KVM_SWITCH,
                usage: u16::from(*port),
                pid,
            });
        }
        UniversalInputEvent::DualSenseButtons { button_mask } => {
            for bit in 0..16u16 {
                if (button_mask & (1u16 << bit)) != 0 {
                    emit(Trigger::Input {
                        page: PAGE_DUALSENSE,
                        usage: bit,
                        pid,
                    });
                }
            }
        }
        UniversalInputEvent::NintendoButtons { button_mask } => {
            for bit in 0..32u16 {
                if (button_mask & (1u32 << bit)) != 0 {
                    emit(Trigger::Input {
                        page: PAGE_NINTENDO,
                        usage: bit,
                        pid,
                    });
                }
            }
        }
        UniversalInputEvent::McuSurfaceButton { note } => {
            emit(Trigger::Input {
                page: PAGE_MCU_SURFACE,
                usage: u16::from(*note),
                pid,
            });
        }
        UniversalInputEvent::XKeysButton { button_idx } => {
            emit(Trigger::Input {
                page: PAGE_XKEYS,
                usage: *button_idx,
                pid,
            });
        }
        UniversalInputEvent::PosBarcodeScan { hash } => {
            emit(Trigger::Input {
                page: PAGE_POS_SCANNER,
                usage: *hash,
                pid,
            });
        }
        UniversalInputEvent::FringeCorpButton { button_idx } => {
            emit(Trigger::Input {
                page: PAGE_FRINGE_CORP,
                usage: *button_idx,
                pid,
            });
        }
        UniversalInputEvent::FootSwitchPedal { pedal_mask } => {
            for bit in 0..8u16 {
                if (pedal_mask & (1u8 << bit)) != 0 {
                    emit(Trigger::Input {
                        page: PAGE_FOOT_SWITCH,
                        usage: bit,
                        pid,
                    });
                }
            }
        }
        _ => {}
    }
}

#[must_use]
pub fn project_to_triggers(
    event: &UniversalInputEvent,
    pid: Option<CanonicalPid>,
) -> Vec<Trigger> {
    let mut out = Vec::new();
    visit_triggers(event, pid, |t| out.push(t));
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

pub use crate::zone_resample::mean_rgb;


/// Edge-detecting tracker for Blackmagic Speed Editor 6KRO key reports (`0x04`).
/// Diffs current vs. previous snapshots so held keys never re-fire as fresh presses.
#[derive(Debug, Default, Clone)]
pub struct SpeedEditorTracker {
    prev_keys: [u16; 6],
}

impl SpeedEditorTracker {
    /// Zero-allocation 6KRO edge detector returning `(pressed_array, count)`.
    #[must_use]
    pub fn update_keys_array(&mut self, keys: [u16; 6]) -> ([u16; 6], usize) {
        let mut out = [0u16; 6];
        let mut count = 0usize;
        for &kc in &keys {
            if kc != 0 && !self.prev_keys.contains(&kc) && !out[..count].contains(&kc) {
                out[count] = kc;
                count += 1;
            }
        }
        self.prev_keys = keys;
        (out, count)
    }

    /// Update with a decoded 6KRO key snapshot and return only newly pressed keycodes.
    pub fn update_keys(&mut self, keys: [u16; 6]) -> Vec<u16> {
        let (arr, count) = self.update_keys_array(keys);
        arr[..count].to_vec()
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
            &UniversalInputEvent::StreamDeck(Box::new(StreamDeckInput::DialTurn(vec![0, -1, 2, 0]))),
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
