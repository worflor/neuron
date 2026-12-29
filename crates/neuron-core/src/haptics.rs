// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Vibration, on any device a platform backend can drive. Backends register a [`Sink`]; callers
//! name a device (the same path its controls and sticks are published under) and never see which
//! API moves the motors.
//!
//! Also provides [`HapticGamutState`] — a deterministic, zero-dependency perceptual tactile gamut
//! mapper (analogous to Luma-T for color) that translates hardware-independent [`TactileIntent`]
//! frames into capability-matched [`Rumble`] and [`WidebandHaptic`] outputs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// Motor strengths 0..1: the two body motors (heavy low-frequency, light high-frequency) and the
/// trigger motors pads that have them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rumble {
    pub low: f32,
    pub high: f32,
    pub left_trigger: f32,
    pub right_trigger: f32,
}

impl Rumble {
    pub const OFF: Rumble = Rumble { low: 0.0, high: 0.0, left_trigger: 0.0, right_trigger: 0.0 };
}

/// A platform backend that can move some devices' motors.
pub trait Sink: Send + Sync {
    /// Whether this sink can move `device`'s motors, found without writing to it.
    fn owns(&self, device: &str) -> bool;
    /// Set `device`'s motors; `false` when this sink doesn't own the device.
    fn set(&self, device: &str, rumble: Rumble) -> bool;
}

static SINKS: Mutex<Vec<std::sync::Arc<dyn Sink>>> = Mutex::new(Vec::new());
/// Per device, bumped per pulse so an older pulse's stop never cuts a newer one short on the same
/// device (and never spares another device's motors).
static GENERATION: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn bump(device: &str) -> u64 {
    let mut g = GENERATION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let n = g.get_or_insert_with(HashMap::new).entry(device.to_string()).or_default();
    *n += 1;
    *n
}

fn current(device: &str, generation: u64) -> bool {
    GENERATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|m| m.get(device))
        == Some(&generation)
}

/// Maximum duration of a single `pulse()` or `play()` step so a bad caller cannot pin a worker
/// thread and motor indefinitely.
const MAX_PULSE_MS: u64 = 60_000;

/// Register a backend.
pub fn register(sink: Box<dyn Sink>) {
    SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(std::sync::Arc::from(sink));
}

/// Set a device's motors until changed, through every backend that owns it (an API can accept a
/// device and still not reach its motors, so none is trusted to be the only one). `false` when no
/// backend owns the device. Releases the global registry lock before invoking any sink I/O so a
/// stalled HID write never freezes `stop_all()` or other backends.
pub fn set(device: &str, rumble: Rumble) -> bool {
    let sinks: Vec<std::sync::Arc<dyn Sink>> = SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    sinks
        .iter()
        .fold(false, |owned, s| s.set(device, rumble) | owned)
}

/// Vibrate `device` for `ms` milliseconds, then stop. A newer pulse supersedes an older one.
pub fn pulse(device: &str, rumble: Rumble, ms: u64) -> bool {
    let ms = ms.min(MAX_PULSE_MS);
    let generation = bump(device);
    if !set(device, rumble) {
        return false;
    }
    let dev = device.to_string();
    if !crate::worker::spawn_detached("neuron-haptics", move || {
        std::thread::sleep(Duration::from_millis(ms));
        if current(&dev, generation) {
            set(&dev, Rumble::OFF);
        }
    }) {
        // Fail-safe: never leave motors latched ON when the stop timer thread could not spawn.
        if current(device, generation) {
            set(device, Rumble::OFF);
        }
        return false;
    }
    true
}

/// Play a pattern on `device`: each step holds its strengths for its duration, then the motors
/// stop. Runs on its own thread; a newer pulse or pattern supersedes it mid-way.
const MAX_PULSE_STEPS: usize = 256;

pub fn play(device: &str, mut steps: Vec<(Rumble, u64)>) -> bool {
    steps.truncate(MAX_PULSE_STEPS);
    let Some((first, _)) = steps.first() else { return false };
    let generation = bump(device);
    if !set(device, *first) {
        return false;
    }
    let dev = device.to_string();
    if !crate::worker::spawn_detached("neuron-haptics", move || {
        for (i, (r, ms)) in steps.iter().enumerate() {
            if !current(&dev, generation) {
                return;
            }
            if i > 0 {
                set(&dev, *r);
            }
            std::thread::sleep(Duration::from_millis((*ms).min(MAX_PULSE_MS)));
        }
        if current(&dev, generation) {
            set(&dev, Rumble::OFF);
        }
    }) {
        if current(device, generation) {
            set(device, Rumble::OFF);
        }
        return false;
    }
    true
}

/// Stop every motor neuron can reach — both gamepad rumble sinks and wideband Sensa actuators
/// (app exit / crashed-game teardown: a GameInput pad or Sensa headset keeps whatever it was last
/// told unless explicitly zeroed).
pub fn stop_all() {
    for d in devices() {
        bump(&d);
        set(&d, Rumble::OFF);
    }
    for d in wideband_devices() {
        set_wideband(&d, WidebandHaptic::OFF);
    }
}

/// Every device with sticks that a backend can move the motors of, for callers that just want
/// "the pad". Asks the backends; writes nothing.
#[must_use]
pub fn devices() -> Vec<String> {
    let mut out: Vec<String> = crate::analog::sticks().into_iter().map(|(p, _)| p).collect();
    out.sort();
    out.dedup();
    let sinks: Vec<std::sync::Arc<dyn Sink>> = SINKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    out.retain(|d| sinks.iter().any(|s| s.owns(d)));
    out
}

/// Wideband Sensa HD haptic command (frequency + amplitude + transient impulse) for non-gamepad
/// actuators such as headsets (Kraken V4 Pro) and haptic cushions (Freyja).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WidebandHaptic {
    pub amplitude: f32,
    pub frequency_hz: f32,
    pub transient: f32,
}

impl WidebandHaptic {
    pub const OFF: Self = Self { amplitude: 0.0, frequency_hz: 0.0, transient: 0.0 };
}

/// Platform backend for wideband Sensa HD haptic actuators (not restricted to `analog::sticks()`).
pub trait WidebandSink: Send + Sync {
    fn owns_wideband(&self, device: &str) -> bool;
    fn set_wideband(&self, device: &str, sample: WidebandHaptic) -> bool;
    fn wideband_devices(&self) -> Vec<String>;
}

static WIDEBAND_SINKS: Mutex<Vec<std::sync::Arc<dyn WidebandSink>>> = Mutex::new(Vec::new());

/// Register a wideband Sensa HD haptics backend.
pub fn register_wideband(sink: Box<dyn WidebandSink>) {
    WIDEBAND_SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(std::sync::Arc::from(sink));
}

/// Drive a wideband Sensa actuator on `device`. Returns `false` if no wideband sink owns it.
/// Clones the registered `Arc` handles and releases the global registry lock before invoking
/// any sink I/O so a stalled wireless USB/HID write never freezes `stop_all()` or other sinks.
pub fn set_wideband(device: &str, sample: WidebandHaptic) -> bool {
    let sinks: Vec<std::sync::Arc<dyn WidebandSink>> = WIDEBAND_SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    sinks
        .iter()
        .fold(false, |owned, s| s.set_wideband(device, sample) | owned)
}

/// Enumerate all connected wideband Sensa haptic devices across registered backends.
#[must_use]
pub fn wideband_devices() -> Vec<String> {
    let sinks: Vec<std::sync::Arc<dyn WidebandSink>> = WIDEBAND_SINKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut out = Vec::new();
    for s in &sinks {
        out.extend(s.wideband_devices());
    }
    out.sort();
    out.dedup();
    out
}

// ============================================================================
// Perceptual Tactile Gamut Mapping ("Luma-T's tactile cousin")
// ============================================================================

/// Hardware actuator topology ("gamut") to map wideband tactile intent into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TactileProfile {
    /// Wideband LRA / voice-coil (e.g., Razer Kraken V4 Pro, Freyja): continuous frequency band.
    WidebandLra { min_hz: u16, max_hz: u16, resonant_hz: u16 },
    /// Standard 2-motor ERM gamepad (heavy low + light high).
    DualErmGamepad,
    /// 4-motor Xbox/XInput-HID gamepad (heavy low + light high + L/R trigger motors).
    QuadTriggerGamepad,
    /// Single eccentric or LRA motor (mobile / legacy pad).
    SingleMotor,
}

impl TactileProfile {
    /// Default Razer Kraken V4 Pro wideband actuator profile (40–250 Hz, 120 Hz nominal center).
    pub const KRAKEN_V4_PRO: Self =
        Self::WidebandLra { min_hz: 40, max_hz: 250, resonant_hz: 120 };
    /// Nintendo Switch Pro / Joy-Con dual ALPS linear resonant actuators (41–1253 Hz, 160 Hz nominal center).
    pub const SWITCH_HD_RUMBLE: Self =
        Self::WidebandLra { min_hz: 41, max_hz: 1253, resonant_hz: 160 };
}

/// Hardware-independent perceptual tactile frame (analogous to OKLab in Luma-T).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TactileIntent {
    /// Continuous vibration amplitude on left/right channels (0..=1+ pre-compression).
    pub amp_left: f32,
    pub amp_right: f32,
    /// Dominant vibration frequency on left/right channels (Hz; 0.0 when unpitched/silent).
    pub freq_left_hz: f32,
    pub freq_right_hz: f32,
    /// Sharp transient shock impulse (0..=1+), left/right preserved.
    pub transient_l: f32,
    pub transient_r: f32,
    /// Surface texture / high-frequency grain (0..=1+).
    pub texture_l: f32,
    pub texture_r: f32,
    /// Adaptive trigger / stiffness (0..=1+).
    pub stiffness_l: f32,
    pub stiffness_r: f32,
}

/// Result of perceptual gamut mapping for a single frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MappedTactile {
    pub rumble: Rumble,
    pub wideband: WidebandHaptic,
}

/// Stateful tactile gamut mapper owning ERM spin-up boost and rotor-velocity tracking.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HapticGamutState {
    /// Estimated normalized rotor velocity for low/high ERMs (0.0 = stopped, 1.0 = full speed).
    pub est_vel_low: f32,
    pub est_vel_high: f32,
    /// Remaining spin-up kick envelope (0.0..=1.0), strictly decays to 0.0.
    pub kick_low: f32,
    pub kick_high: f32,
    /// Last evaluation timestamp in seconds (monotonic guard).
    pub last_secs: Option<f64>,
}

#[inline]
fn clean_pos(x: f32) -> f32 {
    if x.is_finite() && x > 0.0 { x } else { 0.0 }
}

/// Smooth, strictly monotonic rational soft-clipper with unity slope up to `knee` and asymptote
/// `1.0`. Preserves transient contrast over dense multi-melody ambient beds instead of hard-clipping.
#[must_use]
pub fn soft_clip(x: f32, knee: f32) -> f32 {
    let x = clean_pos(x);
    let k = if knee.is_finite() { knee.clamp(0.05, 0.95) } else { 0.70 };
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

/// Approximated human cutaneous vibrotactile sensitivity (normalized `0.15..=1.0`) combining
/// Pacinian corpuscles (~200 Hz peak) and Meissner corpuscles (~40 Hz shelf) in log-frequency space.
#[must_use]
pub fn vibrotactile_sensitivity(hz: f32) -> f32 {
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

/// Constant-power log-frequency crossover at 110 Hz (0.9-octave slope).
/// Returns `(g_low, g_high)` such that `g_low^2 + g_high^2 == 1.0`.
#[must_use]
pub fn log_frequency_crossover(hz: f32) -> (f32, f32) {
    if !hz.is_finite() || hz <= 0.0 {
        return (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2);
    }
    let t = ((hz.clamp(10.0, 600.0).ln() - 110.0_f32.ln()) / 0.45).clamp(-6.0, 6.0);
    let high_power = 1.0 / (1.0 + (-t).exp());
    let low_power = (1.0 - high_power).max(0.0);
    (low_power.sqrt(), high_power.sqrt())
}

/// Energy-preserving stereo-to-mono downmix avoiding the 6 dB drop of arithmetic mean on hard pans.
#[must_use]
pub fn stereo_rms(left: f32, right: f32) -> f32 {
    let l = clean_pos(left);
    let r = clean_pos(right);
    let rms = l.hypot(r) * std::f32::consts::FRAC_1_SQRT_2;
    rms.max(l.max(r) * 0.85)
}

/// Stevens' power-law vibrotactile loudness curve (`a^0.68`) with optional ERM static-friction
/// deadzone lift (strictly `0.0` when `a <= 0.005` so silence is guaranteed exact zero).
#[must_use]
pub fn perceptual_loudness(amp: f32, deadzone: f32) -> f32 {
    let a = clean_pos(amp).min(1.0);
    if a <= 0.005 {
        return 0.0;
    }
    let d0 = if deadzone.is_finite() { deadzone.clamp(0.0, 0.30) } else { 0.0 };
    let perceived = a.powf(0.68);
    (d0 + (1.0 - d0) * perceived).clamp(0.0, 1.0)
}

impl HapticGamutState {
    /// Reset motor velocity and spin-up kick state (e.g., on unload, crash, or device replug).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Map a hardware-independent [`TactileIntent`] into capability-matched [`Rumble`] and
    /// [`WidebandHaptic`] outputs for `profile` at timestamp `now_secs`.
    #[must_use]
    pub fn map(&mut self, intent: TactileIntent, profile: TactileProfile, now_secs: f64) -> MappedTactile {
        let first_call = self.last_secs.is_none();
        let dt = match self.last_secs {
            Some(prev) if now_secs.is_finite() && prev.is_finite() && now_secs >= prev => {
                (now_secs - prev).min(0.25) as f32
            }
            _ => 0.0,
        };
        if now_secs.is_finite() && self.last_secs.is_none_or(|prev| now_secs >= prev) {
            self.last_secs = Some(now_secs);
        }

        let al = clean_pos(intent.amp_left);
        let ar = clean_pos(intent.amp_right);
        let tl = clean_pos(intent.transient_l);
        let tr = clean_pos(intent.transient_r);
        let txl = clean_pos(intent.texture_l);
        let txr = clean_pos(intent.texture_r);
        let stl = clean_pos(intent.stiffness_l);
        let str_ = clean_pos(intent.stiffness_r);

        let mono_amp = stereo_rms(al, ar);
        let mono_trans = stereo_rms(tl, tr);
        let mono_tex = stereo_rms(txl, txr);
        let mono_stiff = stereo_rms(stl, str_);

        // Amplitude-weighted dominant frequency across stereo channels (f64 to avoid overflow).
        let fl = clean_pos(intent.freq_left_hz);
        let fr = clean_pos(intent.freq_right_hz);
        let mut fw = 0.0_f64;
        let mut wt = 0.0_f64;
        if fl > 0.0 && al > 0.0 {
            fw += f64::from(fl) * f64::from(al);
            wt += f64::from(al);
        }
        if fr > 0.0 && ar > 0.0 {
            fw += f64::from(fr) * f64::from(ar);
            wt += f64::from(ar);
        }
        let dom_hz = if wt > 0.0 {
            let ratio = (fw / wt) as f32;
            if ratio.is_finite() { ratio } else { fl.max(fr) }
        } else {
            fl.max(fr)
        };

        // Perceptual frequency equalization (clamped so noise never blows up).
        let sens = vibrotactile_sensitivity(dom_hz);
        let eq_gain = (1.0 / sens).clamp(0.78, 1.55);

        // Sub-25 Hz gentle roll-off for ERM motors so DC-like drift doesn't stall the rotor.
        let erm_sub_rolloff = if dom_hz > 0.0 && dom_hz < 25.0 {
            let r = dom_hz / 25.0;
            r * r
        } else {
            1.0
        };

        // Constant-power 110 Hz crossover into low heavy / high light bands.
        let (g_low, g_high) = log_frequency_crossover(dom_hz);

        // Soft-clipped perceptual continuous energy.
        let eq_amp = soft_clip(mono_amp * eq_gain, 0.72);
        let has_triggers = matches!(profile, TactileProfile::QuadTriggerGamepad);

        // Fold texture/stiffness into body motors when trigger motors are absent.
        let tex_fold = if has_triggers { 0.12 } else { 0.35 };
        let stiff_fold = if has_triggers { 0.08 } else { 0.25 };

        let base_low = soft_clip(
            eq_amp * g_low * erm_sub_rolloff + mono_stiff * stiff_fold + mono_trans * 0.30,
            0.72,
        );
        let base_high = soft_clip(
            eq_amp * g_high * erm_sub_rolloff + mono_tex * tex_fold + mono_trans * 0.75,
            0.72,
        );

        // Cold-motor ERM spin-up kick with strict decay and guaranteed exact-zero on silence.
        if base_low <= 0.001 && base_high <= 0.001 && mono_trans <= 0.001 {
            self.kick_low = 0.0;
            self.kick_high = 0.0;
        } else {
            let decay = if dt > 0.0 { (-dt / 0.045).exp() } else { 1.0 };
            self.kick_low *= decay;
            self.kick_high *= decay;
            if mono_trans > 0.02 {
                let cold_low = (1.0 - self.est_vel_low).clamp(0.0, 1.0);
                let cold_high = (1.0 - self.est_vel_high).clamp(0.0, 1.0);
                self.kick_low = self.kick_low.max(mono_trans * cold_low * 0.55);
                self.kick_high = self.kick_high.max(mono_trans * cold_high * 0.65);
            }
            if self.kick_low < 0.005 {
                self.kick_low = 0.0;
            }
            if self.kick_high < 0.005 {
                self.kick_high = 0.0;
            }
        }

        let target_low = soft_clip(base_low + self.kick_low, 0.75);
        let target_high = soft_clip(base_high + self.kick_high, 0.75);

        // Update estimated rotor velocity (first-order mechanical inertia lag). On the very first
        // active tick (`dt == 0.0`), step by one nominal 30 Hz frame so a second hit 33 ms later
        // sees a warming rotor instead of another full cold-motor boost.
        let dt_vel = if dt > 0.0 {
            dt
        } else if first_call && (target_low > 0.005 || target_high > 0.005) {
            1.0 / 30.0
        } else {
            0.0
        };
        if dt_vel > 0.0 {
            let tau_l = if target_low >= self.est_vel_low { 0.065 } else { 0.090 };
            let tau_h = if target_high >= self.est_vel_high { 0.035 } else { 0.050 };
            let alpha_l = 1.0 - (-dt_vel / tau_l).exp();
            let alpha_h = 1.0 - (-dt_vel / tau_h).exp();
            self.est_vel_low = (self.est_vel_low + alpha_l * (target_low - self.est_vel_low)).clamp(0.0, 1.0);
            self.est_vel_high = (self.est_vel_high + alpha_h * (target_high - self.est_vel_high)).clamp(0.0, 1.0);
        }

        // Apply Stevens' loudness curve + ERM static-friction deadzone lift.
        let rumble = match profile {
            TactileProfile::DualErmGamepad => Rumble {
                low: perceptual_loudness(target_low, 0.12),
                high: perceptual_loudness(target_high, 0.08),
                left_trigger: 0.0,
                right_trigger: 0.0,
            },
            TactileProfile::QuadTriggerGamepad => Rumble {
                low: perceptual_loudness(target_low, 0.12),
                high: perceptual_loudness(target_high, 0.08),
                left_trigger: perceptual_loudness(soft_clip(stl.max(txl * 0.35), 0.75), 0.06),
                right_trigger: perceptual_loudness(soft_clip(str_.max(txr * 0.35), 0.75), 0.06),
            },
            TactileProfile::SingleMotor => {
                let combined = (target_low.hypot(target_high) * std::f32::consts::FRAC_1_SQRT_2).clamp(0.0, 1.0);
                let out = perceptual_loudness(combined, 0.10);
                Rumble { low: out, high: out, left_trigger: 0.0, right_trigger: 0.0 }
            }
            TactileProfile::WidebandLra { .. } => Rumble {
                low: perceptual_loudness(target_low, 0.0),
                high: perceptual_loudness(target_high, 0.0),
                left_trigger: perceptual_loudness(soft_clip(stl.max(txl * 0.35), 0.75), 0.0),
                right_trigger: perceptual_loudness(soft_clip(str_.max(txr * 0.35), 0.75), 0.0),
            },
        };

        // Wideband actuator output (frequency clamped to actuator band, perceptual loudness).
        let (min_hz, max_hz, res_hz) = match profile {
            TactileProfile::WidebandLra { min_hz, max_hz, resonant_hz } => {
                (f32::from(min_hz), f32::from(max_hz.max(min_hz)), f32::from(resonant_hz))
            }
            _ => (40.0, 250.0, 120.0),
        };
        let wb_amp = perceptual_loudness(soft_clip(mono_amp * eq_gain + mono_tex * 0.25 + mono_stiff * 0.20, 0.72), 0.0);
        let wb_trans = soft_clip(mono_trans, 0.75);
        let wb_hz = if wb_amp <= 0.005 && wb_trans <= 0.005 {
            0.0
        } else if dom_hz > 0.0 {
            dom_hz.clamp(min_hz, max_hz)
        } else if wb_trans > 0.1 {
            (res_hz * 1.3).clamp(min_hz, max_hz)
        } else {
            res_hz.clamp(min_hz, max_hz)
        };

        MappedTactile {
            rumble,
            wideband: WidebandHaptic {
                amplitude: wb_amp,
                frequency_hz: wb_hz,
                transient: wb_trans,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Recorder(Arc<Mutex<Vec<(String, Rumble)>>>);
    impl Sink for Recorder {
        fn owns(&self, device: &str) -> bool {
            device.starts_with("haptics-test#")
        }
        fn set(&self, device: &str, rumble: Rumble) -> bool {
            if device.starts_with("haptics-test#") {
                self.0.lock().unwrap().push((device.to_string(), rumble));
                return true;
            }
            false
        }
    }

    struct WidebandRecorder(Arc<Mutex<Vec<(String, WidebandHaptic)>>>);
    impl WidebandSink for WidebandRecorder {
        fn owns_wideband(&self, device: &str) -> bool {
            device == "wideband-test#kraken"
        }
        fn set_wideband(&self, device: &str, sample: WidebandHaptic) -> bool {
            if device == "wideband-test#kraken" {
                self.0.lock().unwrap().push((device.to_string(), sample));
                return true;
            }
            false
        }
        fn wideband_devices(&self) -> Vec<String> {
            vec!["wideband-test#kraken".to_string()]
        }
    }

    const TICK: Rumble = Rumble { low: 0.0, high: 0.35, left_trigger: 0.0, right_trigger: 0.0 };

    #[test]
    fn a_pulse_reaches_the_owning_sink_and_stops() {
        let log = Arc::new(Mutex::new(Vec::new()));
        register(Box::new(Recorder(log.clone())));
        assert!(!set("nobody#owns-this", TICK), "unowned devices report false");
        assert!(pulse("haptics-test#pad", TICK, 10));
        std::thread::sleep(Duration::from_millis(200));
        let got = log.lock().unwrap().clone();
        assert_eq!(got.first().map(|g| g.1), Some(TICK));
        assert_eq!(got.last().map(|g| g.1), Some(Rumble::OFF));
    }

    #[test]
    fn stop_all_zeroes_wideband_sinks_too() {
        let log = Arc::new(Mutex::new(Vec::new()));
        register_wideband(Box::new(WidebandRecorder(log.clone())));
        assert!(set_wideband(
            "wideband-test#kraken",
            WidebandHaptic { amplitude: 0.8, frequency_hz: 150.0, transient: 0.4 }
        ));
        stop_all();
        let got = log.lock().unwrap().clone();
        assert_eq!(got.last().map(|g| g.1), Some(WidebandHaptic::OFF));
    }

    #[test]
    fn gamut_nan_inf_inputs_always_produce_finite_zero_safe_outputs() {
        let mut st = HapticGamutState::default();
        let bad = TactileIntent {
            amp_left: f32::NAN,
            amp_right: f32::INFINITY,
            freq_left_hz: f32::NEG_INFINITY,
            freq_right_hz: f32::NAN,
            transient_l: f32::NAN,
            transient_r: -5.0,
            texture_l: f32::INFINITY,
            texture_r: f32::NAN,
            stiffness_l: f32::NAN,
            stiffness_r: f32::NEG_INFINITY,
        };
        for prof in [
            TactileProfile::KRAKEN_V4_PRO,
            TactileProfile::DualErmGamepad,
            TactileProfile::QuadTriggerGamepad,
            TactileProfile::SingleMotor,
        ] {
            let out = st.map(bad, prof, f64::NAN);
            assert!(out.rumble.low.is_finite() && out.rumble.low >= 0.0 && out.rumble.low <= 1.0);
            assert!(out.rumble.high.is_finite() && out.rumble.high >= 0.0 && out.rumble.high <= 1.0);
            assert!(out.rumble.left_trigger.is_finite());
            assert!(out.rumble.right_trigger.is_finite());
            assert!(out.wideband.amplitude.is_finite());
            assert!(out.wideband.frequency_hz.is_finite());
            assert!(out.wideband.transient.is_finite());
        }
    }

    #[test]
    fn constant_power_crossover_preserves_energy() {
        for hz in [20.0, 40.0, 80.0, 110.0, 160.0, 220.0, 400.0] {
            let (l, h) = log_frequency_crossover(hz);
            let power = l * l + h * h;
            assert!((power - 1.0).abs() < 1e-4, "hz={hz} power={power}");
        }
        let (l_low, h_low) = log_frequency_crossover(40.0);
        let (l_high, h_high) = log_frequency_crossover(220.0);
        assert!(l_low > h_low, "40 Hz should favor heavy low motor");
        assert!(h_high > l_high, "220 Hz should favor light high motor");
    }

    #[test]
    fn rms_stereo_downmix_beats_arithmetic_mean_for_hard_pan() {
        let rms = stereo_rms(1.0, 0.0);
        assert!(rms >= 0.85, "hard-panned 1.0/0.0 should preserve energy, got {rms}");
    }

    #[test]
    fn cold_erm_kick_boosts_first_transient_then_decays_to_exact_zero() {
        let mut st = HapticGamutState::default();
        let hit = TactileIntent { transient_l: 0.8, transient_r: 0.8, ..Default::default() };
        let first = st.map(hit, TactileProfile::DualErmGamepad, 1.0);
        assert!(first.rumble.high > 0.7, "cold ERM transient should receive spin-up kick");
        assert!(st.kick_high > 0.0);

        let silent = st.map(TactileIntent::default(), TactileProfile::DualErmGamepad, 1.033);
        assert_eq!(silent.rumble, Rumble::OFF, "silence must immediately zero rumble");
        assert_eq!(st.kick_low, 0.0);
        assert_eq!(st.kick_high, 0.0);
    }

    #[test]
    fn soft_clip_is_strictly_monotonic_and_preserves_transient_contrast() {
        let base = soft_clip(0.8, 0.7);
        let peak = soft_clip(1.2, 0.7);
        let huge = soft_clip(2.0, 0.7);
        assert!(base < peak && peak < huge && huge < 1.0);
    }

    #[test]
    fn dual_erm_folds_texture_and_stiffness_instead_of_dropping() {
        let mut st = HapticGamutState::default();
        let tex_only = TactileIntent { texture_l: 0.7, texture_r: 0.7, ..Default::default() };
        let out_tex = st.map(tex_only, TactileProfile::DualErmGamepad, 0.1);
        assert!(out_tex.rumble.high > 0.1, "texture must fold into high motor on DualErm");

        st.reset();
        let stiff_only = TactileIntent { stiffness_l: 0.7, stiffness_r: 0.7, ..Default::default() };
        let out_stiff = st.map(stiff_only, TactileProfile::DualErmGamepad, 0.1);
        assert!(out_stiff.rumble.low > 0.1, "stiffness must fold into low motor on DualErm");
    }

    #[test]
    fn duplicate_and_backwards_timestamps_do_not_spuriously_warm_rotor() {
        let mut st = HapticGamutState::default();
        let hit = TactileIntent { amp_left: 0.6, amp_right: 0.6, freq_left_hz: 80.0, freq_right_hz: 80.0, ..Default::default() };
        let _ = st.map(hit, TactileProfile::DualErmGamepad, 2.0);
        let vel_after_first = st.est_vel_low;
        // Duplicate timestamp (dt == 0) must not advance rotor inertia further.
        let _ = st.map(hit, TactileProfile::DualErmGamepad, 2.0);
        assert_eq!(st.est_vel_low, vel_after_first);
        // Backwards timestamp must not advance rotor or rewind last_secs.
        let _ = st.map(hit, TactileProfile::DualErmGamepad, 1.0);
        assert_eq!(st.est_vel_low, vel_after_first);
        assert_eq!(st.last_secs, Some(2.0));
    }

    #[test]
    fn soft_clip_and_stereo_rms_handle_huge_finite_inputs() {
        let sc = soft_clip(1.0e38, 0.72);
        assert!(sc.is_finite() && (sc - 1.0).abs() < 1e-6, "got {sc}");
        let rms = stereo_rms(1.0e20, 1.0e20);
        assert!(rms.is_finite() && rms > 0.0, "got {rms}");

        let mut g = HapticGamutState::default();
        let m = g.map(
            TactileIntent {
                amp_left: 1.0e30,
                amp_right: 1.0e30,
                freq_left_hz: 1.0e20,
                freq_right_hz: 120.0,
                ..Default::default()
            },
            TactileProfile::KRAKEN_V4_PRO,
            0.1,
        );
        assert!(m.wideband.amplitude.is_finite() && m.wideband.amplitude <= 1.0);
        assert!(m.rumble.low.is_finite() && m.rumble.high.is_finite());
    }

    #[test]
    fn empty_play_does_not_clobber_active_generation() {
        let g0 = bump("test-empty-play-dev");
        assert!(!play("test-empty-play-dev", Vec::new()));
        assert!(current("test-empty-play-dev", g0), "empty play() must not bump generation");
    }
}
