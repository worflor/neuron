// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Interhaptics `.haps` JSON codec and WYVRN Sensa HD haptics mixer.
//!
//! Schema verified against `WyvrnOfficial/hapsSamples` (`HapticEffects/*.haps`)
//! and `doc.wyvrn.com/docs/wyvrn-sdk/wyvrn-configuration/haptics/`.
//!
//! This module is pure std + serde: no hardware I/O, no threads, no clock reads.
//! It parses `.haps` JSON assets, evaluates melodies/notes/transients/keyframes
//! at an injected timestamp, resolves WYVRN priority/mixing/33-target body
//! spatialization rules, and emits both wideband [`HapticFrame`] samples (for
//! Sensa HD devices such as Kraken V4 Pro) and downmixed [`GamepadRumbleHint`]
//! frames (for standard 4-motor gamepads).

#![forbid(unsafe_code)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// 5-tier priority shared by `Chroma_Events` and `Haptic_Events` in `WYVRN.config`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WyvrnPriority {
    VeryLow = 0,
    Low = 1,
    #[default]
    Medium = 2,
    High = 3,
    VeryHigh = 4,
}

impl WyvrnPriority {
    /// Parse a priority string case-insensitively.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "verylow" | "very_low" => Some(Self::VeryLow),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "veryhigh" | "very_high" => Some(Self::VeryHigh),
            _ => None,
        }
    }
}

/// Mixing policy for simultaneous `Haptic_Events` at equal highest priority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HapticMixing {
    /// Stops all other haptic effects on the target.
    #[default]
    Override,
    /// Mixes simultaneously with other active effects at equal priority.
    Merge,
}

impl HapticMixing {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "override" => Some(Self::Override),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }
}

/// Lateral spatialization for a `Haptic_Events[].Targeting[]` entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Spatialization {
    #[default]
    Global,
    Left,
    Right,
}

impl Spatialization {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "global" => Some(Self::Global),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Complete 33-variant body-part `Target` enum from `WYVRN.config` (`Haptic_Events[].Targeting[]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HapticTarget {
    #[default]
    All,
    Top,
    Down,
    Arm,
    Head,
    Chest,
    Waist,
    Leg,
    UpperArm,
    LowerArm,
    Hand,
    Skull,
    Neck,
    UpperLeg,
    LowerLeg,
    Foot,
    Palm,
    Finger,
    Sole,
    Toe,
    Thumb,
    Index,
    Middle,
    Ring,
    Pinky,
    Hallux,
    IndexToe,
    MiddleToe,
    RingToe,
    PinkyToe,
    First,
    Second,
    Third,
}

impl HapticTarget {
    /// Parse a WYVRN target name case-insensitively.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "top" => Some(Self::Top),
            "down" => Some(Self::Down),
            "arm" => Some(Self::Arm),
            "head" => Some(Self::Head),
            "chest" => Some(Self::Chest),
            "waist" | "wasit" => Some(Self::Waist),
            "leg" => Some(Self::Leg),
            "upper_arm" | "upperarm" => Some(Self::UpperArm),
            "lower_arm" | "lowerarm" => Some(Self::LowerArm),
            "hand" => Some(Self::Hand),
            "skull" => Some(Self::Skull),
            "neck" => Some(Self::Neck),
            "upper_leg" | "upperleg" => Some(Self::UpperLeg),
            "lower_leg" | "lowerleg" => Some(Self::LowerLeg),
            "foot" => Some(Self::Foot),
            "palm" => Some(Self::Palm),
            "finger" => Some(Self::Finger),
            "sole" => Some(Self::Sole),
            "toe" => Some(Self::Toe),
            "thumb" => Some(Self::Thumb),
            "index" => Some(Self::Index),
            "middle" => Some(Self::Middle),
            "ring" => Some(Self::Ring),
            "pinky" => Some(Self::Pinky),
            "hallux" => Some(Self::Hallux),
            "index_toe" | "indextoe" => Some(Self::IndexToe),
            "middle_toe" | "middletoe" => Some(Self::MiddleToe),
            "ring_toe" | "ringtoe" => Some(Self::RingToe),
            "pinky_toe" | "pinkytoe" => Some(Self::PinkyToe),
            "first" => Some(Self::First),
            "second" => Some(Self::Second),
            "third" => Some(Self::Third),
            _ => None,
        }
    }

    /// True when `self` (an effect's target) activates `device_target` according to WYVRN's
    /// body-part hierarchy (e.g., `All` -> everything, `Top` -> `Head`/`Chest`/`Arm`, `Arm` ->
    /// `UpperArm`/`LowerArm`/`Hand`, `Head` -> `Skull`/`Neck`, `Leg` -> `UpperLeg`/`LowerLeg`/`Foot`).
    /// True when `self` covers the entire target domain of `other` (directional: `All` subsumes
    /// `Hand`, `Hand` subsumes `Palm`, but `Hand` does NOT subsume `All`).
    pub fn subsumes(self, other: Self) -> bool {
        if self == other || self == Self::All {
            return true;
        }
        if other == Self::All {
            return false;
        }
        self.matches_device(other)
    }

    pub fn matches_device(self, device_target: Self) -> bool {
        if self == device_target || self == Self::All || device_target == Self::All {
            return true;
        }
        match self {
            Self::Top => matches!(
                device_target,
                Self::Head
                    | Self::Skull
                    | Self::Neck
                    | Self::Chest
                    | Self::Arm
                    | Self::UpperArm
                    | Self::LowerArm
                    | Self::Hand
                    | Self::Palm
                    | Self::Finger
                    | Self::Thumb
                    | Self::Index
                    | Self::Middle
                    | Self::Ring
                    | Self::Pinky
            ),
            Self::Down => matches!(
                device_target,
                Self::Waist
                    | Self::Leg
                    | Self::UpperLeg
                    | Self::LowerLeg
                    | Self::Foot
                    | Self::Sole
                    | Self::Toe
                    | Self::Hallux
                    | Self::IndexToe
                    | Self::MiddleToe
                    | Self::RingToe
                    | Self::PinkyToe
            ),
            Self::Head => matches!(device_target, Self::Skull | Self::Neck),
            Self::Arm => matches!(
                device_target,
                Self::UpperArm
                    | Self::LowerArm
                    | Self::Hand
                    | Self::Palm
                    | Self::Finger
                    | Self::Thumb
                    | Self::Index
                    | Self::Middle
                    | Self::Ring
                    | Self::Pinky
            ),
            Self::Hand => matches!(
                device_target,
                Self::Palm
                    | Self::Finger
                    | Self::Thumb
                    | Self::Index
                    | Self::Middle
                    | Self::Ring
                    | Self::Pinky
            ),
            Self::Finger => matches!(
                device_target,
                Self::Thumb | Self::Index | Self::Middle | Self::Ring | Self::Pinky
            ),
            Self::Leg => matches!(
                device_target,
                Self::UpperLeg
                    | Self::LowerLeg
                    | Self::Foot
                    | Self::Sole
                    | Self::Toe
                    | Self::Hallux
                    | Self::IndexToe
                    | Self::MiddleToe
                    | Self::RingToe
                    | Self::PinkyToe
            ),
            Self::Foot => matches!(
                device_target,
                Self::Sole
                    | Self::Toe
                    | Self::Hallux
                    | Self::IndexToe
                    | Self::MiddleToe
                    | Self::RingToe
                    | Self::PinkyToe
            ),
            Self::Toe => matches!(
                device_target,
                Self::Hallux | Self::IndexToe | Self::MiddleToe | Self::RingToe | Self::PinkyToe
            ),
            _ => false,
        }
    }
}

/// Targeting specification attached to a haptic playback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HapticTargeting {
    pub target: HapticTarget,
    pub spatialization: Spatialization,
    /// `0.0..=1.0`, default `1.0`.
    pub gain: f32,
}

impl Default for HapticTargeting {
    fn default() -> Self {
        Self {
            target: HapticTarget::All,
            spatialization: Spatialization::Global,
            gain: 1.0,
        }
    }
}

/// Top-level `.haps` JSON file (Interhaptics v5 and v6).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsFile {
    #[serde(default, alias = "version")]
    pub m_version: String,
    #[serde(default, alias = "name")]
    pub m_name: Option<String>,
    #[serde(default, alias = "description")]
    pub m_description: Option<String>,
    #[serde(rename = "m_HDFlag", default)]
    pub m_hd_flag: Option<i32>,
    #[serde(default)]
    pub m_time_unit: Option<i32>,
    #[serde(default)]
    pub m_length_unit: Option<i32>,
    #[serde(default = "default_one", alias = "gain")]
    pub m_gain: f32,
    #[serde(default, alias = "vibration")]
    pub m_vibration: HapsPerception,
    #[serde(default, alias = "texture")]
    pub m_texture: HapsPerception,
    #[serde(default, alias = "stiffness")]
    pub m_stiffness: HapsPerception,
}

fn default_one() -> f32 {
    1.0
}

fn de_bool_or_i32<'de, D>(de: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoolOrI32;
    impl serde::de::Visitor<'_> for BoolOrI32 {
        type Value = i32;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a boolean or number")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(i32::from(v))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(v.min(i32::MAX as u64) as i32)
        }
        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
            Ok(if v.is_finite() { v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32 } else { 0 })
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(0)
        }
    }
    de.deserialize_any(BoolOrI32)
}

/// Interhaptics v6 frequency range mapping normalized pitch `[0.0..=1.0]` to Hz.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct HapsFreqRange {
    #[serde(default)]
    pub min: f32,
    #[serde(default)]
    pub max: f32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsPerception {
    #[serde(default = "default_one", alias = "gain")]
    pub m_gain: f32,
    #[serde(default, alias = "loop", deserialize_with = "de_bool_or_i32")]
    pub m_loop: i32,
    #[serde(default = "default_one", alias = "maximum")]
    pub m_maximum: f32,
    #[serde(rename = "m_signalEvaluationMethod", default)]
    pub m_signal_evaluation_method: i32,
    #[serde(default)]
    pub frequency_range: Option<HapsFreqRange>,
    #[serde(default, alias = "melodies")]
    pub m_melodies: Vec<HapsMelody>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsMelody {
    #[serde(default = "default_one", alias = "gain")]
    pub m_gain: f32,
    #[serde(default, alias = "mute", deserialize_with = "de_bool_or_i32")]
    pub m_mute: i32,
    #[serde(default, alias = "notes")]
    pub m_notes: Vec<HapsNote>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsNote {
    #[serde(default = "default_one", alias = "gain")]
    pub m_gain: f32,
    #[serde(default, alias = "length")]
    pub m_length: f32,
    #[serde(default, alias = "priority")]
    pub m_priority: i32,
    #[serde(rename = "m_startingPoint", default, alias = "position")]
    pub m_starting_point: f32,
    #[serde(rename = "m_hapticEffect", default)]
    pub m_haptic_effect: HapsEffect,
    /// Interhaptics v6 inline amplitude curve (promoted into `m_haptic_effect` during parse).
    #[serde(default, skip_serializing)]
    amplitude: Option<HapsCurve>,
    /// Interhaptics v6 inline pitch curve (promoted into `m_haptic_effect` during parse).
    #[serde(default, skip_serializing)]
    pitch: Option<HapsCurve>,
}

/// Either a transient (`m_type` present) or continuous effect (amplitude/frequency curves).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsEffect {
    #[serde(default, alias = "type")]
    pub m_type: Option<i32>,
    #[serde(rename = "m_amplitudeModulation", default)]
    pub m_amplitude_modulation: Option<HapsCurve>,
    #[serde(rename = "m_frequencyModulation", default)]
    pub m_frequency_modulation: Option<HapsCurve>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsCurve {
    #[serde(rename = "m_extrapolationStrategy", default)]
    pub m_extrapolation_strategy: i32,
    #[serde(default, alias = "keyframes")]
    pub m_keyframes: Vec<HapsKeyframe>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HapsKeyframe {
    #[serde(default, alias = "position")]
    pub m_time: f32,
    #[serde(default, alias = "value")]
    pub m_value: f32,
    #[serde(rename = "m_inSlope", default, alias = "slope")]
    pub m_in_slope: Option<f32>,
    #[serde(rename = "m_outSlope", default)]
    pub m_out_slope: Option<f32>,
}

/// Instantaneous evaluated wideband haptic sample from a `.haps` file or mixer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HapticSample {
    /// Continuous vibration amplitude (`0.0..=1.0`).
    pub amplitude: f32,
    /// Dominant vibration frequency in Hz (`0.0` when silent).
    pub frequency_hz: f32,
    /// Transient shock impulse (`0.0..=1.0`).
    pub transient: f32,
    /// Adaptive trigger / stiffness level (`0.0..=1.0`).
    pub stiffness: f32,
    /// Texture perception level (`0.0..=1.0`).
    pub texture: f32,
}

impl HapticSample {
    /// True when all perception channels are silent.
    pub fn is_silent(self) -> bool {
        self.amplitude <= 0.001
            && self.transient <= 0.001
            && self.stiffness <= 0.001
            && self.texture <= 0.001
    }
}

/// Defensive caps on `.haps` structure complexity to keep 30 Hz evaluation bounded.
pub const MAX_HAPS_MELODIES: usize = 128;
pub const MAX_HAPS_NOTES: usize = 2048;
pub const MAX_HAPS_TOTAL_NOTES: usize = 4096;
pub const MAX_HAPS_KEYFRAMES: usize = 4096;

fn soft_clip(x: f32, knee: f32) -> f32 {
    let x = if x.is_finite() && x > 0.0 { x } else { 0.0 };
    let k = knee.clamp(0.05, 0.95);
    if x <= k {
        x
    } else {
        let y = (x - k) / (1.0 - k);
        if !y.is_finite() {
            return 1.0;
        }
        (k + (1.0 - k) * (y / (1.0 + y))).clamp(0.0, 1.0)
    }
}

fn vibrotactile_sensitivity(hz: f32) -> f32 {
    if !hz.is_finite() || hz <= 0.0 {
        return 0.75;
    }
    let ln_f = hz.clamp(10.0, 600.0).ln();
    let d_pc = (ln_f - 200.0_f32.ln()) / 0.55;
    let w_pc = (-0.5 * d_pc * d_pc).exp();
    let d_me = (ln_f - 40.0_f32.ln()) / 0.65;
    let w_me = 0.62 * (-0.5 * d_me * d_me).exp();
    w_pc.max(w_me).clamp(0.15, 1.0)
}

fn log_frequency_crossover(hz: f32) -> (f32, f32) {
    if !hz.is_finite() || hz <= 0.0 {
        return (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2);
    }
    let t = ((hz.clamp(10.0, 600.0).ln() - 110.0_f32.ln()) / 0.45).clamp(-6.0, 6.0);
    let high_power = 1.0 / (1.0 + (-t).exp());
    ((1.0 - high_power).max(0.0).sqrt(), high_power.sqrt())
}

fn stereo_rms(left: f32, right: f32) -> f32 {
    let l = if left.is_finite() && left > 0.0 { left } else { 0.0 };
    let r = if right.is_finite() && right > 0.0 { right } else { 0.0 };
    (l.hypot(r) * std::f32::consts::FRAC_1_SQRT_2).max(l.max(r) * 0.85)
}

const MAX_HAPS_JSON_BYTES: usize = 4 * 1024 * 1024;

impl HapsFile {
    /// Parse a `.haps` JSON document.
    pub fn parse_json(text: &str) -> Result<Self, serde_json::Error> {
        if text.len() > MAX_HAPS_JSON_BYTES {
            return Err(serde::de::Error::custom("haps JSON exceeds 4 MiB safety limit"));
        }
        let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut parsed: Self = serde_json::from_str(clean)?;
        let mut total_notes_left = MAX_HAPS_TOTAL_NOTES;
        for p in [&mut parsed.m_vibration, &mut parsed.m_texture, &mut parsed.m_stiffness] {
            p.m_melodies.truncate(MAX_HAPS_MELODIES);
            for m in &mut p.m_melodies {
                let allow = MAX_HAPS_NOTES.min(total_notes_left);
                m.m_notes.truncate(allow);
                total_notes_left = total_notes_left.saturating_sub(m.m_notes.len());
                for n in &mut m.m_notes {
                    if n.m_haptic_effect.m_amplitude_modulation.is_none() {
                        if let Some(c) = n.amplitude.take() {
                            n.m_haptic_effect.m_amplitude_modulation = Some(c);
                        }
                    }
                    if n.m_haptic_effect.m_frequency_modulation.is_none() {
                        if let Some(c) = n.pitch.take() {
                            n.m_haptic_effect.m_frequency_modulation = Some(c);
                        }
                    }
                    if let Some(c) = &mut n.m_haptic_effect.m_amplitude_modulation {
                        c.m_keyframes.retain(|k| k.m_time.is_finite());
                        c.m_keyframes.truncate(MAX_HAPS_KEYFRAMES);
                        c.m_keyframes.sort_by(|a, b| a.m_time.total_cmp(&b.m_time));
                    }
                    if let Some(c) = &mut n.m_haptic_effect.m_frequency_modulation {
                        c.m_keyframes.retain(|k| k.m_time.is_finite());
                        c.m_keyframes.truncate(MAX_HAPS_KEYFRAMES);
                        c.m_keyframes.sort_by(|a, b| a.m_time.total_cmp(&b.m_time));
                    }
                }
            }
        }
        Ok(parsed)
    }

    /// Total duration of one pass in seconds across all perceptions.
    pub fn duration_secs(&self) -> f32 {
        let mut max_end = 0.0_f32;
        for p in [&self.m_vibration, &self.m_texture, &self.m_stiffness] {
            for m in &p.m_melodies {
                if m.m_mute != 0 {
                    continue;
                }
                for n in &m.m_notes {
                    let end = n.m_starting_point.max(0.0) + n.m_length.max(0.0);
                    if end.is_finite() && end > max_end {
                        max_end = end;
                    }
                }
            }
        }
        max_end
    }

    /// Evaluate all three perceptions at `elapsed_secs`.
    pub fn evaluate(&self, elapsed_secs: f32) -> HapticSample {
        if !elapsed_secs.is_finite() || elapsed_secs < 0.0 {
            return HapticSample::default();
        }
        let master = finite_or_zero(self.m_gain).max(0.0);
        let (vib_amp, vib_freq, vib_trans) = evaluate_perception(&self.m_vibration, elapsed_secs);
        let (tex_amp, _, _) = evaluate_perception(&self.m_texture, elapsed_secs);
        let (stiff_amp, _, _) = evaluate_perception(&self.m_stiffness, elapsed_secs);

        HapticSample {
            amplitude: soft_clip(vib_amp * master, 0.78),
            frequency_hz: finite_or_zero(vib_freq).max(0.0),
            transient: soft_clip(vib_trans * master, 0.80),
            stiffness: soft_clip(stiff_amp * master, 0.80),
            texture: soft_clip(tex_amp * master, 0.80),
        }
    }
}

fn evaluate_perception(p: &HapsPerception, t: f32) -> (f32, f32, f32) {
    let p_gain = finite_or_zero(p.m_gain).max(0.0);
    let max_cap = if p.m_maximum.is_finite() && p.m_maximum > 0.0 {
        p.m_maximum.min(4.0)
    } else {
        1.0
    };
    let mut amp_sum = 0.0_f32;
    let mut trans_max = 0.0_f32;
    let mut freq_weighted = 0.0_f32;
    let mut freq_weight_total = 0.0_f32;

    for melody in &p.m_melodies {
        if melody.m_mute != 0 {
            continue;
        }
        let m_gain = finite_or_zero(melody.m_gain).max(0.0);
        for note in &melody.m_notes {
            let start = finite_or_zero(note.m_starting_point).max(0.0);
            let len = finite_or_zero(note.m_length).max(0.0);
            if t < start || t > start + len || len <= 0.0 {
                continue;
            }
            let local_t = t - start;
            let n_gain = f64::from(finite_or_zero(note.m_gain).max(0.0));
            let raw_gain = f64::from(p_gain) * f64::from(m_gain) * n_gain;
            let gain = if raw_gain.is_infinite() && raw_gain.is_sign_positive() {
                max_cap
            } else if raw_gain.is_finite() {
                (raw_gain as f32).clamp(0.0, max_cap)
            } else {
                0.0
            };
            if note.m_haptic_effect.m_type.is_some() {
                // Transient shock note (e.g., 22 ms impulse).
                let env = 1.0 - (local_t / len).clamp(0.0, 1.0);
                let val = (gain * env).clamp(0.0, max_cap);
                if val > trans_max {
                    trans_max = val;
                }
            } else {
                let amp = note
                    .m_haptic_effect
                    .m_amplitude_modulation
                    .as_ref()
                    .map_or(0.0, |c| eval_curve(c, local_t, len));
                let weighted_amp = (amp.max(0.0) * gain).min(max_cap);
                amp_sum += weighted_amp;
                if let Some(fc) = &note.m_haptic_effect.m_frequency_modulation {
                    let raw = eval_curve(fc, local_t, len);
                    let hz = match p.frequency_range {
                        Some(fr) if fr.max > fr.min && fr.min.is_finite() && fr.max.is_finite() => {
                            let scale = if fr.max <= 1.0 { 1000.0 } else { 1.0 };
                            ((fr.min + raw.clamp(0.0, 1.0) * (fr.max - fr.min)) * scale)
                                .clamp(0.0, 2000.0)
                        }
                        _ => raw.clamp(0.0, 2000.0),
                    };
                    if weighted_amp > 0.0 && hz > 0.0 {
                        freq_weighted += hz * weighted_amp;
                        freq_weight_total += weighted_amp;
                    }
                }
            }
        }
    }

    let freq_hz = if freq_weight_total > 0.0 {
        freq_weighted / freq_weight_total
    } else {
        0.0
    };
    (soft_clip(amp_sum / max_cap, 0.78) * max_cap, freq_hz, trans_max.clamp(0.0, max_cap))
}

fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn eval_curve(curve: &HapsCurve, local_t: f32, note_len: f32) -> f32 {
    let kfs = &curve.m_keyframes;
    if kfs.is_empty() || !local_t.is_finite() {
        return 0.0;
    }
    if kfs.len() == 1 {
        return finite_or_zero(kfs[0].m_value);
    }
    // Handle real-world `.haps` quirk (observed in `Body Hit.haps`): last keyframe `m_time` can
    // exceed `m_length` (~2x), so scale `local_t` proportionally when `last_t > note_len`.
    let last_t = finite_or_zero(kfs.last().map_or(0.0, |k| k.m_time));
    let scale = if note_len > 0.0 { last_t / note_len } else { 1.0 };
    let sample_t = if note_len > 0.0 && last_t > note_len * 1.01 && scale.is_finite() {
        finite_or_zero(local_t * scale)
    } else {
        local_t
    };

    let first_t = finite_or_zero(kfs[0].m_time);
    if sample_t <= first_t {
        return finite_or_zero(kfs[0].m_value);
    }
    if sample_t >= last_t {
        return finite_or_zero(kfs[kfs.len() - 1].m_value);
    }

    for pair in kfs.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let at = finite_or_zero(a.m_time);
        let bt = finite_or_zero(b.m_time);
        if sample_t >= at && sample_t <= bt {
            let av = finite_or_zero(a.m_value);
            let bv = finite_or_zero(b.m_value);
            let dt_f64 = f64::from(bt) - f64::from(at);
            if dt_f64 <= 1e-6 {
                return bv;
            }
            let u = ((f64::from(sample_t) - f64::from(at)) / dt_f64).clamp(0.0, 1.0) as f32;
            let dt = dt_f64 as f32;
            if let (Some(m0), Some(m1)) = (a.m_out_slope, b.m_in_slope) {
                if m0.is_finite() && m1.is_finite() {
                    let u2 = u * u;
                    let u3 = u2 * u;
                    let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
                    let h10 = u3 - 2.0 * u2 + u;
                    let h01 = -2.0 * u3 + 3.0 * u2;
                    let h11 = u3 - u2;
                    return finite_or_zero(h00 * av + h10 * dt * m0 + h01 * bv + h11 * dt * m1);
                }
            }
            return finite_or_zero(av + (bv - av) * u);
        }
    }
    finite_or_zero(kfs[kfs.len() - 1].m_value)
}

/// Active haptic playback entry managed by [`HapticMixer`].
#[derive(Clone, Debug)]
struct ActiveHaptic {
    command_id: String,
    haps: HapsFile,
    duration_secs: f32,
    priority: WyvrnPriority,
    mixing: HapticMixing,
    /// `> 0`: exact total passes; `-1`: infinite loop.
    loop_count: i32,
    targeting: Vec<HapticTargeting>,
    started_at_secs: f64,
}

/// Per-target evaluated haptic frame emitted by [`HapticMixer`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HapticFrame {
    pub left: HapticSample,
    pub right: HapticSample,
}

/// Downmixed 4-motor rumble values suitable for `neuron::haptics::Rumble`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GamepadRumbleHint {
    pub low: f32,
    pub high: f32,
    pub left_trigger: f32,
    pub right_trigger: f32,
}

/// Defensive cap on simultaneously active haptic playbacks.
pub const MAX_ACTIVE_HAPTICS: usize = 32;

/// Pure, clock-injected WYVRN haptics playback mixer.
#[derive(Clone, Debug, Default)]
pub struct HapticMixer {
    active: Vec<ActiveHaptic>,
}

impl HapticMixer {
    pub fn new() -> Self {
        Self { active: Vec::new() }
    }

    /// Number of currently active haptic playbacks.
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Start a haptic playback according to WYVRN priority & mixing semantics.
    pub fn trigger(
        &mut self,
        command_id: &str,
        haps: HapsFile,
        priority: WyvrnPriority,
        mixing: HapticMixing,
        loop_count: i32,
        targeting: Vec<HapticTargeting>,
        now_secs: f64,
    ) {
        if !now_secs.is_finite() {
            return;
        }
        let targeting = if targeting.is_empty() {
            vec![HapticTargeting::default()]
        } else {
            targeting
        };
        if mixing == HapticMixing::Override {
            // Stop existing effects with <= priority whose targets are fully subsumed by the new
            // effect (so an `All` Override replaces everything, while a narrow `Hand` Override
            // never deletes a body-wide `All` explosion).
            self.active.retain(|existing| {
                if existing.priority > priority {
                    return true;
                }
                let subsumed = !existing.targeting.is_empty()
                    && existing
                        .targeting
                        .iter()
                        .all(|et| targeting.iter().any(|nt| nt.target.subsumes(et.target)));
                !subsumed
            });
        }
        let duration_secs = haps.duration_secs();
        self.prune(now_secs);
        if self.active.len() >= MAX_ACTIVE_HAPTICS {
            // Evict the oldest lowest-priority active haptic playback.
            if let Some((drop_idx, _)) = self
                .active
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| a.started_at_secs.total_cmp(&b.started_at_secs))
                })
            {
                self.active.remove(drop_idx);
            }
        }
        self.active.push(ActiveHaptic {
            command_id: command_id.to_string(),
            haps,
            duration_secs,
            priority,
            mixing,
            loop_count: if loop_count == -1 {
                -1
            } else if loop_count <= 0 {
                1
            } else {
                loop_count
            },
            targeting,
            started_at_secs: now_secs,
        });
    }

    /// Stop all active playbacks whose `command_id` is in `ids` (case-insensitive).
    pub fn interrupt_commands(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.active.retain(|a| {
            !ids.iter().any(|id| id.eq_ignore_ascii_case(&a.command_id))
        });
    }

    /// Stop every active haptic playback (`SetEventName("")`, `Interrupts_Commands: "All"`, or unload).
    pub fn stop_all(&mut self) {
        self.active.clear();
    }

    /// Prune finished non-looping playbacks at `now_secs`.
    pub fn prune(&mut self, now_secs: f64) {
        if !now_secs.is_finite() {
            return;
        }
        self.active.retain(|a| {
            if a.loop_count == -1 {
                return true;
            }
            if a.duration_secs <= 0.0 {
                return false;
            }
            let elapsed = (now_secs - a.started_at_secs).max(0.0);
            elapsed < f64::from(a.duration_secs) * f64::from(a.loop_count)
        });
    }

    /// Evaluate the mixed stereo [`HapticFrame`] for a specific hardware body target
    /// (e.g., `HapticTarget::Head` for Kraken V4 Pro, `HapticTarget::Hand` for controllers,
    /// `HapticTarget::Chest`/`Waist`/`Leg` for Freyja).
    pub fn sample_for_target(&mut self, device_target: HapticTarget, now_secs: f64) -> HapticFrame {
        if !now_secs.is_finite() {
            return HapticFrame::default();
        }
        if device_target == HapticTarget::All {
            return self.sample_body_frame(now_secs);
        }
        self.prune(now_secs);

        // Collect all active entries targeting `device_target`, along with highest priority.
        let mut max_prio: Option<WyvrnPriority> = None;
        for a in &self.active {
            if a.targeting.iter().any(|t| t.target.matches_device(device_target)) {
                max_prio = Some(max_prio.map_or(a.priority, |p| p.max(a.priority)));
            }
        }
        let Some(top_prio) = max_prio else {
            return HapticFrame::default();
        };

        // Highest priority silences lower priority before mixing is evaluated.
        let mut left = HapticSample::default();
        let mut right = HapticSample::default();
        let mut l_freq_w = 0.0_f32;
        let mut l_w = 0.0_f32;
        let mut r_freq_w = 0.0_f32;
        let mut r_w = 0.0_f32;

        // If any top-priority effect uses `Override`, only the most recent `Override` plays.
        let last_override_idx = self
            .active
            .iter()
            .enumerate()
            .rev()
            .find(|(_, a)| {
                a.priority == top_prio
                    && a.mixing == HapticMixing::Override
                    && a.targeting.iter().any(|t| t.target.matches_device(device_target))
            })
            .map(|(i, _)| i);

        for (idx, a) in self.active.iter().enumerate() {
            if a.priority != top_prio {
                continue;
            }
            if let Some(ov) = last_override_idx {
                if idx < ov {
                    continue;
                }
            }
            if !a.targeting.iter().any(|t| t.target.matches_device(device_target)) {
                continue;
            }
            let elapsed_f64 = (now_secs - a.started_at_secs).max(0.0);
            let sample_t = if a.duration_secs > 0.0 {
                if a.loop_count == 1 {
                    (elapsed_f64.min(f64::from(a.duration_secs))) as f32
                } else {
                    (elapsed_f64 % f64::from(a.duration_secs)) as f32
                }
            } else {
                0.0
            };
            let s = a.haps.evaluate(sample_t);
            for tgt in a.targeting.iter().filter(|t| t.target.matches_device(device_target)) {
                let g = finite_or_zero(tgt.gain).clamp(0.0, 1.0);
                let apply_left = matches!(tgt.spatialization, Spatialization::Global | Spatialization::Left);
                let apply_right = matches!(tgt.spatialization, Spatialization::Global | Spatialization::Right);
                if apply_left {
                    accumulate_sample(&mut left, &mut l_freq_w, &mut l_w, s, g);
                }
                if apply_right {
                    accumulate_sample(&mut right, &mut r_freq_w, &mut r_w, s, g);
                }
            }
        }

        if l_w > 0.0 {
            left.frequency_hz = l_freq_w / l_w;
        }
        if r_w > 0.0 {
            right.frequency_hz = r_freq_w / r_w;
        }
        HapticFrame { left, right }
    }

    /// Single-pass aggregation across active body targets (`Hand`, `All`, `Chest`, `Head`) without
    /// double-counting `Hand` or quadruple-counting `All` targets, and without letting a subtle
    /// `Hand` texture mask a full-scale `Chest` explosion.
    pub fn sample_body_frame(&mut self, now_secs: f64) -> HapticFrame {
        self.prune(now_secs);
        if self.active.is_empty() || !now_secs.is_finite() {
            return HapticFrame::default();
        }
        let target_weight = |t: HapticTarget| -> f32 {
            if t == HapticTarget::All || t.matches_device(HapticTarget::Hand) {
                1.0
            } else if t.matches_device(HapticTarget::Chest) || t.matches_device(HapticTarget::Waist) {
                0.90
            } else if t.matches_device(HapticTarget::Head) {
                0.75
            } else {
                0.70
            }
        };

        // `dominator` subsumes `victim` iff every target in `victim` is covered by at least one
        // target in `dominator` (e.g. `All` subsumes `Hand`, `Hand` subsumes `Hand`, but a narrow
        // `Hand` click does NOT subsume a body-wide `All` explosion).
        let targets_subsume = |dominator: &[HapticTargeting], victim: &[HapticTargeting]| -> bool {
            !victim.is_empty()
                && victim.iter().all(|v| {
                    dominator.iter().any(|d| d.target.subsumes(v.target))
                })
        };

        let mut left = HapticSample::default();
        let mut right = HapticSample::default();
        let mut l_fw = 0.0_f32;
        let mut l_wt = 0.0_f32;
        let mut r_fw = 0.0_f32;
        let mut r_wt = 0.0_f32;

        for (idx, a) in self.active.iter().enumerate() {
            // Respect per-target priority silencing and Override only when the newer/higher
            // effect actually subsumes all of `a`'s targets (so a narrow Hand click never drops
            // a disjoint Chest or body-wide All explosion).
            let silenced_by_higher = self.active.iter().any(|other| {
                other.priority > a.priority && targets_subsume(&other.targeting, &a.targeting)
            });
            if silenced_by_higher {
                continue;
            }
            let masked_by_override = self.active.iter().enumerate().any(|(j, other)| {
                j > idx
                    && other.priority == a.priority
                    && other.mixing == HapticMixing::Override
                    && targets_subsume(&other.targeting, &a.targeting)
            });
            if masked_by_override {
                continue;
            }
            let elapsed_f64 = (now_secs - a.started_at_secs).max(0.0);
            let sample_t = if a.duration_secs > 0.0 {
                if a.loop_count == 1 {
                    (elapsed_f64.min(f64::from(a.duration_secs))) as f32
                } else {
                    (elapsed_f64 % f64::from(a.duration_secs)) as f32
                }
            } else {
                0.0
            };
            let s = a.haps.evaluate(sample_t);
            // Compute peak left/right gain across this effect's declared targets once (never
            // accumulating the same effect multiple times across overlapping body slots).
            let mut best_l = 0.0_f32;
            let mut best_r = 0.0_f32;
            for tgt in &a.targeting {
                let g = finite_or_zero(tgt.gain).clamp(0.0, 1.0) * target_weight(tgt.target);
                if matches!(tgt.spatialization, Spatialization::Global | Spatialization::Left) {
                    best_l = best_l.max(g);
                }
                if matches!(tgt.spatialization, Spatialization::Global | Spatialization::Right) {
                    best_r = best_r.max(g);
                }
            }
            if best_l > 0.0 {
                accumulate_sample(&mut left, &mut l_fw, &mut l_wt, s, best_l);
            }
            if best_r > 0.0 {
                accumulate_sample(&mut right, &mut r_fw, &mut r_wt, s, best_r);
            }
        }
        if l_wt > 0.0 {
            left.frequency_hz = l_fw / l_wt;
        }
        if r_wt > 0.0 {
            right.frequency_hz = r_fw / r_wt;
        }
        HapticFrame { left, right }
    }

    /// Perceptually downmix Sensa haptics into 4-motor gamepad rumble (low/high + stereo L/R
    /// triggers) using Pacinian/Meissner frequency weighting, constant-power 110 Hz crossover,
    /// RMS stereo downmix, Stevens' power-law loudness, and soft-knee dynamic compression.
    pub fn sample_gamepad_rumble(&mut self, now_secs: f64) -> GamepadRumbleHint {
        let frame = self.sample_body_frame(now_secs);
        let mono_amp = stereo_rms(frame.left.amplitude, frame.right.amplitude);
        let mono_trans = stereo_rms(frame.left.transient, frame.right.transient);
        let mono_tex = stereo_rms(frame.left.texture, frame.right.texture);
        let mono_stiff = stereo_rms(frame.left.stiffness, frame.right.stiffness);

        let mut fw = 0.0_f32;
        let mut wt = 0.0_f32;
        if frame.left.frequency_hz > 0.0 && frame.left.amplitude > 0.0 {
            fw += frame.left.frequency_hz * frame.left.amplitude;
            wt += frame.left.amplitude;
        }
        if frame.right.frequency_hz > 0.0 && frame.right.amplitude > 0.0 {
            fw += frame.right.frequency_hz * frame.right.amplitude;
            wt += frame.right.amplitude;
        }
        let dom_hz = if wt > 0.0 { fw / wt } else { frame.left.frequency_hz.max(frame.right.frequency_hz) };

        let eq_gain = (1.0 / vibrotactile_sensitivity(dom_hz)).clamp(0.78, 1.55);
        let sub_rolloff = if dom_hz > 0.0 && dom_hz < 25.0 {
            let r = dom_hz / 25.0;
            r * r
        } else {
            1.0
        };
        let (g_low, g_high) = log_frequency_crossover(dom_hz);
        let eq_amp = soft_clip(mono_amp * eq_gain, 0.72);

        let raw_low = soft_clip(eq_amp * g_low * sub_rolloff + mono_stiff * 0.12 + mono_trans * 0.32, 0.75);
        let raw_high = soft_clip(eq_amp * g_high * sub_rolloff + mono_tex * 0.18 + mono_trans * 0.78, 0.75);
        let low = if raw_low <= 0.005 { 0.0 } else { raw_low.powf(0.68).clamp(0.0, 1.0) };
        let high = if raw_high <= 0.005 { 0.0 } else { raw_high.powf(0.68).clamp(0.0, 1.0) };
        let lt_raw = soft_clip(frame.left.stiffness.max(frame.left.texture * 0.35), 0.78);
        let rt_raw = soft_clip(frame.right.stiffness.max(frame.right.texture * 0.35), 0.78);
        let lt = if lt_raw <= 0.005 { 0.0 } else { lt_raw.powf(0.68).clamp(0.0, 1.0) };
        let rt = if rt_raw <= 0.005 { 0.0 } else { rt_raw.powf(0.68).clamp(0.0, 1.0) };
        GamepadRumbleHint { low, high, left_trigger: lt, right_trigger: rt }
    }

    /// Snapshot summary of active effect names per target (for diagnostics / bus telemetry).
    pub fn active_summary(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for a in &self.active {
            *counts.entry(a.command_id.clone()).or_insert(0) += 1;
        }
        counts
    }
}

fn accumulate_sample(
    dst: &mut HapticSample,
    freq_w: &mut f32,
    w_total: &mut f32,
    src: HapticSample,
    gain: f32,
) {
    let amp = finite_or_zero(src.amplitude * gain).max(0.0);
    dst.amplitude = soft_clip(dst.amplitude + amp, 0.78);
    dst.transient = soft_clip(dst.transient.hypot(finite_or_zero(src.transient * gain).max(0.0)), 0.82);
    dst.stiffness = dst.stiffness.max(finite_or_zero(src.stiffness * gain).clamp(0.0, 1.0));
    dst.texture = soft_clip(dst.texture + finite_or_zero(src.texture * gain).max(0.0), 0.78);
    if amp > 0.0 && src.frequency_hz > 0.0 {
        *freq_w += src.frequency_hz * amp;
        *w_total += amp;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY_HIT_HAPS: &str = r#"{
      "m_gain": 1,
      "m_length_unit": 7,
      "m_stiffness": { "m_gain": 1, "m_loop": 0, "m_maximum": 1, "m_melodies": [], "m_signalEvaluationMethod": 3 },
      "m_texture": { "m_gain": 1, "m_loop": 0, "m_maximum": 1, "m_melodies": [], "m_signalEvaluationMethod": 3 },
      "m_version": "5",
      "m_vibration": {
        "m_gain": 1,
        "m_loop": 0,
        "m_maximum": 1,
        "m_melodies": [
          {
            "m_gain": 1,
            "m_mute": 0,
            "m_notes": [
              { "m_gain": 0.89418, "m_hapticEffect": { "m_type": 0 }, "m_length": 0.022, "m_priority": 0, "m_startingPoint": 0.223184 }
            ]
          },
          {
            "m_gain": 1,
            "m_mute": 0,
            "m_notes": [
              {
                "m_gain": 1,
                "m_hapticEffect": {
                  "m_amplitudeModulation": {
                    "m_extrapolationStrategy": 0,
                    "m_keyframes": [
                      { "m_inSlope": 0.000207, "m_outSlope": 0.000207, "m_time": 0, "m_value": 0 },
                      { "m_time": 0.223458, "m_value": 0.632275 },
                      { "m_time": 1.682333, "m_value": 0.0 }
                    ]
                  },
                  "m_frequencyModulation": {
                    "m_extrapolationStrategy": 0,
                    "m_keyframes": [
                      { "m_time": 0, "m_value": 515.625 },
                      { "m_time": 0.275, "m_value": 23.4375 }
                    ]
                  }
                },
                "m_length": 0.841167,
                "m_priority": 1,
                "m_startingPoint": 0.012516
              }
            ]
          }
        ],
        "m_signalEvaluationMethod": 3
      },
      "m_name": "Body Hit"
    }"#;

    #[test]
    fn parses_real_body_hit_haps_and_evaluates_transient_and_continuous() {
        let haps = HapsFile::parse_json(BODY_HIT_HAPS).unwrap();
        assert_eq!(haps.m_version, "5");
        assert_eq!(haps.m_name.as_deref(), Some("Body Hit"));
        assert!((haps.duration_secs() - 0.853_683).abs() < 1e-4);

        // At t = 0.225s, both the transient (starts 0.223184s) and continuous note are active.
        let s = haps.evaluate(0.225);
        assert!(s.transient > 0.7, "expected transient impulse, got {}", s.transient);
        assert!(s.amplitude > 0.1, "expected continuous amplitude, got {}", s.amplitude);
        assert!(s.frequency_hz > 20.0, "expected frequency Hz, got {}", s.frequency_hz);

        // After end of effect, silent.
        assert!(haps.evaluate(1.5).is_silent());
    }

    #[test]
    fn priority_silences_lower_and_spatialization_splits_channels() {
        let haps = HapsFile::parse_json(BODY_HIT_HAPS).unwrap();
        let mut mixer = HapticMixer::new();
        mixer.trigger(
            "ambient",
            haps.clone(),
            WyvrnPriority::Low,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting {
                target: HapticTarget::Head,
                spatialization: Spatialization::Global,
                gain: 1.0,
            }],
            0.0,
        );
        mixer.trigger(
            "hit_left",
            haps,
            WyvrnPriority::High,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting {
                target: HapticTarget::Head,
                spatialization: Spatialization::Left,
                gain: 0.8,
            }],
            0.0,
        );
        let frame = mixer.sample_for_target(HapticTarget::Head, 0.225);
        assert!(frame.left.transient > 0.5);
        // Right channel is silent because High-priority left-only silenced Low-priority global.
        assert!(frame.right.is_silent());
    }

    #[test]
    fn target_hierarchy_matches_subgroups() {
        assert!(HapticTarget::All.matches_device(HapticTarget::Head));
        assert!(HapticTarget::Top.matches_device(HapticTarget::Head));
        assert!(HapticTarget::Arm.matches_device(HapticTarget::Hand));
        assert!(HapticTarget::Head.matches_device(HapticTarget::Skull));
        assert!(!HapticTarget::Head.matches_device(HapticTarget::Foot));
    }

    #[test]
    fn body_frame_aggregates_chest_explosion_alongside_subtle_hand_texture() {
        let subtle_hand = HapsFile::parse_json(
            r#"{
                "m_gain": 0.02,
                "m_vibration": {
                    "m_gain": 1, "m_maximum": 1,
                    "m_melodies": [{"m_gain": 1, "m_notes": [{
                        "m_gain": 1, "m_startingPoint": 0, "m_length": 1.0,
                        "m_hapticEffect": { "m_amplitudeModulation": { "m_keyframes": [
                            {"m_time": 0, "m_value": 1.0}, {"m_time": 1.0, "m_value": 1.0}
                        ]}}
                    }]}]
                }
            }"#,
        )
        .unwrap();
        let big_chest = HapsFile::parse_json(BODY_HIT_HAPS).unwrap();
        let mut mixer = HapticMixer::new();
        mixer.trigger(
            "hand_tex",
            subtle_hand,
            WyvrnPriority::Medium,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting { target: HapticTarget::Hand, ..Default::default() }],
            0.0,
        );
        mixer.trigger(
            "chest_boom",
            big_chest,
            WyvrnPriority::Medium,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting { target: HapticTarget::Chest, ..Default::default() }],
            0.0,
        );
        let rumble = mixer.sample_gamepad_rumble(0.225);
        assert!(
            rumble.high > 0.5,
            "subtle Hand texture must not mask Chest explosion, got {rumble:?}"
        );

        // NaN timestamp must not panic or corrupt mixer state
        mixer.trigger(
            "nan_hit",
            HapsFile::parse_json(BODY_HIT_HAPS).unwrap(),
            WyvrnPriority::High,
            HapticMixing::Override,
            1,
            vec![],
            f64::NAN,
        );
        mixer.prune(f64::NAN);
    }

    #[test]
    fn sample_body_frame_does_not_quadruple_count_all_target() {
        let single_half = HapsFile::parse_json(
            r#"{
                "m_gain": 0.4,
                "m_vibration": {
                    "m_gain": 1, "m_maximum": 1,
                    "m_melodies": [{"m_gain": 1, "m_notes": [{
                        "m_gain": 1, "m_startingPoint": 0, "m_length": 1.0,
                        "m_hapticEffect": { "m_amplitudeModulation": { "m_keyframes": [
                            {"m_time": 0, "m_value": 1.0}, {"m_time": 1.0, "m_value": 1.0}
                        ]}}
                    }]}]
                }
            }"#,
        )
        .unwrap();
        let mut mixer = HapticMixer::new();
        mixer.trigger(
            "all_half",
            single_half,
            WyvrnPriority::Medium,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting { target: HapticTarget::All, ..Default::default() }],
            0.0,
        );
        let frame = mixer.sample_body_frame(0.5);
        assert!(
            (0.30..=0.41).contains(&frame.left.amplitude),
            "All target must be counted once (expected ~0.4, got {})",
            frame.left.amplitude
        );
    }

    #[test]
    fn sample_body_frame_disjoint_hand_override_does_not_drop_chest_explosion() {
        let chest_boom = HapsFile::parse_json(BODY_HIT_HAPS).unwrap();
        let hand_click = HapsFile::parse_json(
            r#"{
                "m_gain": 0.05,
                "m_vibration": {
                    "m_gain": 1, "m_maximum": 1,
                    "m_melodies": [{"m_gain": 1, "m_notes": [{
                        "m_gain": 1, "m_startingPoint": 0, "m_length": 1.0,
                        "m_hapticEffect": { "m_amplitudeModulation": { "m_keyframes": [
                            {"m_time": 0, "m_value": 1.0}, {"m_time": 1.0, "m_value": 1.0}
                        ]}}
                    }]}]
                }
            }"#,
        )
        .unwrap();
        let mut mixer = HapticMixer::new();
        mixer.trigger(
            "chest_boom",
            chest_boom,
            WyvrnPriority::Medium,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting { target: HapticTarget::Chest, ..Default::default() }],
            0.0,
        );
        mixer.trigger(
            "hand_click",
            hand_click,
            WyvrnPriority::Medium,
            HapticMixing::Override,
            1,
            vec![HapticTargeting { target: HapticTarget::Hand, ..Default::default() }],
            0.01,
        );
        let body = mixer.sample_body_frame(0.225);
        assert!(
            body.left.transient > 0.5,
            "disjoint Hand Override must not silence Chest explosion, got {:?}",
            body.left
        );
    }

    #[test]
    fn sample_body_frame_narrow_hand_high_priority_does_not_silence_all_explosion() {
        let mut mixer = HapticMixer::new();
        let boom = HapsFile::parse_json(
            r#"{
              "m_gain": 1.0,
              "m_vibration": {
                "m_gain": 1, "m_maximum": 1,
                "m_melodies": [{ "m_gain": 1, "m_notes": [{
                  "m_gain": 1.0, "m_startingPoint": 0.0, "m_length": 0.5,
                  "m_hapticEffect": {
                    "m_amplitudeModulation": { "m_keyframes": [
                      { "m_time": 0.0, "m_value": 1.0 }, { "m_time": 0.5, "m_value": 1.0 }
                    ]}
                  }
                }]}]
              }
            }"#,
        )
        .unwrap();
        let click = HapsFile::parse_json(
            r#"{
              "m_gain": 0.2,
              "m_vibration": {
                "m_gain": 1, "m_maximum": 1,
                "m_melodies": [{ "m_gain": 1, "m_notes": [{
                  "m_gain": 1.0, "m_startingPoint": 0.0, "m_length": 0.5,
                  "m_hapticEffect": {
                    "m_amplitudeModulation": { "m_keyframes": [
                      { "m_time": 0.0, "m_value": 0.2 }, { "m_time": 0.5, "m_value": 0.2 }
                    ]}
                  }
                }]}]
              }
            }"#,
        )
        .unwrap();
        mixer.trigger(
            "all_boom",
            boom,
            WyvrnPriority::Medium,
            HapticMixing::Merge,
            1,
            vec![HapticTargeting {
                target: HapticTarget::All,
                gain: 1.0,
                spatialization: Spatialization::Global,
            }],
            0.0,
        );
        mixer.trigger(
            "hand_click",
            click,
            WyvrnPriority::High,
            HapticMixing::Override,
            1,
            vec![HapticTargeting {
                target: HapticTarget::Hand,
                gain: 1.0,
                spatialization: Spatialization::Global,
            }],
            0.0,
        );
        let frame = mixer.sample_body_frame(0.1);
        assert!(
            frame.left.amplitude >= 0.8,
            "narrow Hand High/Override click must not silence body-wide All explosion: {frame:?}"
        );
    }

    #[test]
    fn overflowing_gain_on_silent_note_never_emits_full_scale_vibration() {
        let haps = HapsFile::parse_json(
            r#"{
              "m_gain": 1.0,
              "m_vibration": {
                "m_gain": 1e20, "m_maximum": 1.0,
                "m_melodies": [{ "m_gain": 1e20, "m_notes": [{
                  "m_gain": 1.0, "m_startingPoint": 0.0, "m_length": 0.5,
                  "m_hapticEffect": {
                    "m_amplitudeModulation": { "m_keyframes": [
                      { "m_time": 0.0, "m_value": 0.0 }, { "m_time": 0.5, "m_value": 0.0 }
                    ]}
                  }
                }]}]
              }
            }"#,
        )
        .unwrap();
        let s = haps.evaluate(0.1);
        assert!(s.amplitude.is_finite() && s.amplitude == 0.0, "expected exact 0.0, got {s:?}");
    }

    #[test]
    fn parses_interhaptics_v6_haps_with_frequency_range_and_wasit_typo() {
        assert_eq!(HapticTarget::from_name("Wasit"), Some(HapticTarget::Waist));
        let v6 = HapsFile::parse_json(
            r#"{
              "description": "",
              "gain": 1.0,
              "version": "6",
              "vibration": {
                "frequency_range": { "min": 0.0, "max": 1000.0 },
                "gain": 1.0,
                "loop": false,
                "melodies": [{
                  "gain": 1.0,
                  "mute": false,
                  "notes": [{
                    "position": 0.0,
                    "length": 1.0,
                    "m_gain": 1.0,
                    "amplitude": {
                      "keyframes": [
                        { "position": 0.0, "value": 0.5 },
                        { "position": 1.0, "value": 0.5 }
                      ]
                    },
                    "pitch": {
                      "keyframes": [
                        { "position": 0.0, "value": 0.065 },
                        { "position": 1.0, "value": 0.18 }
                      ]
                    }
                  }]
                }]
              }
            }"#,
        )
        .unwrap();
        assert!((v6.duration_secs() - 1.0).abs() < 1e-4);
        let sample = v6.evaluate(0.0);
        assert!((sample.amplitude - 0.5).abs() < 1e-3, "got {sample:?}");
        assert!((sample.frequency_hz - 65.0).abs() < 1.0, "expected ~65 Hz, got {sample:?}");

        // Verify normalized sub-unit frequency_range ({ min: 0.03, max: 0.05 } -> 30..50 Hz).
        let v6_sub = HapsFile::parse_json(
            r#"{
              "version": "6",
              "vibration": {
                "frequency_range": { "min": 0.03, "max": 0.05 },
                "melodies": [{ "notes": [{
                  "position": 0.0, "length": 1.0,
                  "amplitude": { "keyframes": [{ "position": 0.0, "value": 0.5 }, { "position": 1.0, "value": 0.5 }] },
                  "pitch": { "keyframes": [{ "position": 0.0, "value": 0.5 }, { "position": 1.0, "value": 0.5 }] }
                }] }]
              }
            }"#,
        )
        .unwrap();
        let s_sub = v6_sub.evaluate(0.0);
        assert!((s_sub.frequency_hz - 40.0).abs() < 1.0, "expected ~40 Hz, got {s_sub:?}");
    }

    #[test]
    fn soft_clip_and_stereo_rms_stay_finite_on_extreme_inputs() {
        for x in [1e38_f32, f32::MAX] {
            assert_eq!(soft_clip(x, 0.7), 1.0);
        }
        for x in [f32::INFINITY, f32::NAN, -1.0] {
            assert_eq!(soft_clip(x, 0.7), 0.0);
        }
        let rms = stereo_rms(1e30, 1e30);
        assert!(rms.is_finite() && rms > 0.0);
    }

    proptest::proptest! {
        #[test]
        fn haps_parse_json_never_panics_and_evaluates_finitely(
            raw in ".*",
            t in -5.0f32..10.0f32,
        ) {
            if let Ok(haps) = HapsFile::parse_json(&raw) {
                let dur = haps.duration_secs();
                proptest::prop_assert!(dur.is_finite() && dur >= 0.0);
                let sample = haps.evaluate(t);
                proptest::prop_assert!(sample.amplitude.is_finite() && (0.0..=1.0).contains(&sample.amplitude));
                proptest::prop_assert!(sample.transient.is_finite() && (0.0..=1.0).contains(&sample.transient));
                proptest::prop_assert!(sample.stiffness.is_finite() && (0.0..=1.0).contains(&sample.stiffness));
                proptest::prop_assert!(sample.texture.is_finite() && (0.0..=1.0).contains(&sample.texture));
                proptest::prop_assert!(sample.frequency_hz.is_finite() && sample.frequency_hz >= 0.0);
            }
        }
    }
}
