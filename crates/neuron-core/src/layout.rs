// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Report layouts as DATA, for devices whose HID descriptor doesn't describe what they send.
//!
//! A layout is the same thing a descriptor is — which bits of which report are which control — so
//! one generic bit-field decoder serves every layout file, and no device gets code of its own. A
//! layout decodes into a [`StandardPad`], so a device described this way binds exactly like any
//! other pad. Layouts ship embedded (`layouts/*.toml`) and can be added in the run root's
//! `layouts/` directory.

use crate::pad::{button, StandardPad};
use serde::Deserialize;

/// One device family's report layout.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub name: String,
    pub vendor_id: u16,
    pub product_ids: Vec<u16>,
    /// The input report this layout describes (byte 0 of the report). Other reports are ignored.
    pub report_id: u8,
    /// When true, this layout only decodes a device path after explicit runtime verification via
    /// [`activate`] (used for shared PIDs such as `057E:0330`, Wii U Pro vs Wii Remote Plus).
    #[serde(default)]
    pub requires_activation: bool,
    #[serde(default)]
    pub buttons: Vec<ButtonBit>,
    #[serde(default)]
    pub axes: Vec<AxisBits>,
    /// Optional battery level / charging bitfield embedded in the same input report.
    #[serde(default)]
    pub battery: Option<BatteryBits>,
    /// Optional 6-axis IMU payload (`[ax, ay, az, gx, gy, gz]` signed 16-bit LE) in the report.
    #[serde(default)]
    pub motion: Option<MotionSpec>,
    /// Output reports that start the device streaming this layout, for a device that is silent
    /// until told (a Switch Pro over USB with no other app driving it). Each is zero-padded to the
    /// device's output report length.
    #[serde(default)]
    pub init: Vec<InitStep>,
}

/// One start-up output report, and the input report that must answer it (by prefix), if any.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitStep {
    pub out: Vec<u8>,
    #[serde(default)]
    pub reply: Option<Vec<u8>>,
    /// Settle time after a step that expects no reply, in ms (default 30).
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// A button: `report[byte] & mask`, and the standard-pad control it is.
/// Set `active_low = true` for controllers whose pressed state clears the bit (e.g. Wii U Pro).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ButtonBit {
    pub byte: usize,
    pub mask: u8,
    pub pad: String,
    #[serde(default)]
    pub active_low: bool,
}

/// Battery charge and optional charging indicator inside a layout input report.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatteryBits {
    pub byte: usize,
    #[serde(default)]
    pub shift: u8,
    pub mask: u8,
    pub max: u8,
    #[serde(default)]
    pub charging_byte: Option<usize>,
    #[serde(default)]
    pub charging_mask: u8,
    #[serde(default)]
    pub charging_active_low: bool,
}

fn default_motion_samples() -> usize { 1 }
fn default_motion_stride() -> usize { 12 }

/// Packed 6-axis IMU samples (`[ax, ay, az, gx, gy, gz]` little-endian `i16`) inside a layout report.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MotionSpec {
    pub offset: usize,
    #[serde(default = "default_motion_samples")]
    pub sample_count: usize,
    #[serde(default = "default_motion_stride")]
    pub sample_stride: usize,
    /// Default acceleration scale in `g` per LSB (overridden when per-unit calibration is present).
    pub accel_scale: f32,
    /// Default angular velocity scale in `rad/s` per LSB (overridden by per-unit calibration).
    pub gyro_scale: f32,
}

/// Per-unit asymmetric analog axis calibration (center + below/above throw spans).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisCalibration {
    pub center: f32,
    pub min_below: f32,
    pub max_above: f32,
}

impl AxisCalibration {
    /// Normalize a raw reading to `[-1.0, 1.0]` around `center` using asymmetric throws.
    #[must_use]
    pub fn normalize(self, raw: f32) -> f32 {
        let d = raw - self.center;
        if d >= 0.0 {
            (d / self.max_above.max(1.0)).clamp(0.0, 1.0)
        } else {
            (d / self.min_below.max(1.0)).clamp(-1.0, 0.0)
        }
    }
}

/// Per-unit 6-axis IMU calibration (origins and physical scales in `g/LSB` and `rad/s/LSB`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImuCalibration {
    pub accel_origin: [f32; 3],
    pub accel_scale: [f32; 3],
    pub gyro_origin: [f32; 3],
    pub gyro_scale: [f32; 3],
}

/// Generic per-device runtime calibration attached to any layout-described pad.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PadCalibration {
    pub axes: std::collections::HashMap<String, AxisCalibration>,
    pub imu: Option<ImuCalibration>,
}

type CalibrationCache = std::collections::HashMap<String, PadCalibration>;
static CALIBRATIONS: std::sync::Mutex<Option<CalibrationCache>> = std::sync::Mutex::new(None);

/// Attach per-unit calibration (`axes` and/or `imu`) for a live layout device path or unit key.
pub fn register_calibration(device: &str, cal: PadCalibration) {
    let key = device.to_ascii_lowercase();
    let mut g = CALIBRATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get_or_insert_with(std::collections::HashMap::new).insert(key, cal);
}

/// Look up registered per-unit calibration for `device`, if any.
#[must_use]
pub fn calibration_for(device: &str) -> Option<PadCalibration> {
    let key = device.to_ascii_lowercase();
    CALIBRATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|m| m.get(&key).cloned())
}

/// Remove cached per-unit calibration when `device` disconnects.
pub fn forget_calibration(device: &str) {
    let key = device.to_ascii_lowercase();
    if let Some(m) = CALIBRATIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
        m.remove(&key);
    }
}

static ACTIVE_PATHS: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

/// Mark `device` as verified for layouts declaring `requires_activation = true`.
pub fn activate(device: &str) {
    let key = device.to_ascii_lowercase();
    let mut g = ACTIVE_PATHS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get_or_insert_with(std::collections::HashSet::new).insert(key);
}

/// Clear runtime activation for `device` (on removal or when probing reveals another device).
pub fn deactivate(device: &str) {
    let key = device.to_ascii_lowercase();
    if let Some(s) = ACTIVE_PATHS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
        s.remove(&key);
    }
}

/// True when `device` is currently activated for `requires_activation` layouts.
#[must_use]
pub fn is_active(device: &str) -> bool {
    let key = device.to_ascii_lowercase();
    ACTIVE_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|s| s.contains(&key))
}

/// An axis: an unsigned little-endian bit field of the report, its raw range, and which
/// standard-pad axis it is. `invert` flips it (a raw axis that grows upward, say).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxisBits {
    pub pad: String,
    pub bit: usize,
    pub bits: u8,
    #[serde(default)]
    pub min: u32,
    pub max: u32,
    #[serde(default)]
    pub invert: bool,
}

/// Every `layouts/*.toml` in the crate, embedded by the build script.
const EMBEDDED: &[&str] = include!(concat!(env!("OUT_DIR"), "/layouts.rs"));

/// Read an unsigned little-endian bit field.
#[must_use]
pub fn bits(report: &[u8], bit: usize, len: u8) -> Option<u32> {
    let mut v = 0u32;
    for i in 0..usize::from(len) {
        let b = bit.checked_add(i)?;
        let byte = *report.get(b / 8)?;
        v |= u32::from((byte >> (b % 8)) & 1) << i;
    }
    Some(v)
}

impl Layout {
    /// Does this layout claim device `vid:pid`?
    #[must_use]
    pub fn claims(&self, vid: u16, pid: u16) -> bool {
        self.vendor_id == vid && self.product_ids.contains(&pid)
    }

    /// Decode one report using uncalibrated linear axis bounds. `None` for a report this layout doesn't describe.
    #[must_use]
    pub fn decode(&self, report: &[u8]) -> Option<StandardPad> {
        self.decode_calibrated(report, None)
    }

    /// Decode one report using any per-unit calibration registered for `device`.
    #[must_use]
    pub fn decode_for(&self, device: &str, report: &[u8]) -> Option<StandardPad> {
        let cal = calibration_for(device);
        self.decode_calibrated(report, cal.as_ref())
    }

    /// Decode one report, applying optional per-unit asymmetric axis calibration when present.
    #[must_use]
    pub fn decode_calibrated(&self, report: &[u8], cal: Option<&PadCalibration>) -> Option<StandardPad> {
        if report.first() != Some(&self.report_id) {
            return None;
        }
        let mut pad = StandardPad::default();
        for b in &self.buttons {
            let bit_set = (report.get(b.byte)? & b.mask) != 0;
            let pressed = if b.active_low { !bit_set } else { bit_set };
            if !pressed {
                continue;
            }
            match b.pad.as_str() {
                "left_trigger" => pad.left_trigger = 1.0,
                "right_trigger" => pad.right_trigger = 1.0,
                name => pad.buttons |= 1 << button_index(name)?,
            }
        }
        for a in &self.axes {
            let raw = bits(report, a.bit, a.bits)?.clamp(a.min, a.max);
            let mut v = if let Some(axis_cal) = cal.and_then(|c| c.axes.get(&a.pad)) {
                axis_cal.normalize(raw as f32)
            } else {
                let span = (a.max - a.min) as f32;
                ((raw - a.min) as f32 / span) * 2.0 - 1.0
            };
            if a.invert {
                v = -v;
            }
            match a.pad.as_str() {
                "left_x" => pad.left_x = v,
                "left_y" => pad.left_y = v,
                "right_x" => pad.right_x = v,
                "right_y" => pad.right_y = v,
                "left_trigger" => pad.left_trigger = (v + 1.0) / 2.0,
                "right_trigger" => pad.right_trigger = (v + 1.0) / 2.0,
                _ => return None,
            }
        }
        Some(pad)
    }

    /// Decode battery charge / charging state when this layout declares `[battery]`.
    #[must_use]
    pub fn decode_battery(&self, report: &[u8]) -> Option<crate::sensors::Reading> {
        if report.first() != Some(&self.report_id) {
            return None;
        }
        let b = self.battery.as_ref()?;
        let raw = ((*report.get(b.byte)?) >> b.shift) & b.mask;
        let level = (f32::from(raw) / f32::from(b.max.max(1))).clamp(0.0, 1.0);
        let charging = b.charging_byte.and_then(|idx| {
            let bit = (*report.get(idx)? & b.charging_mask) != 0;
            Some(if b.charging_active_low { !bit } else { bit })
        });
        Some(crate::sensors::Reading::Battery { level, charging })
    }

    /// Decode averaged 6-axis motion (`accel` in `g`, `gyro` in `rad/s`) when `[motion]` is declared.
    #[must_use]
    pub fn decode_motion(&self, report: &[u8], cal: Option<&PadCalibration>) -> Option<crate::sensors::Reading> {
        if report.first() != Some(&self.report_id) {
            return None;
        }
        let m = self.motion.as_ref()?;
        let end = m.offset.checked_add(m.sample_count.checked_mul(m.sample_stride)?)?;
        if report.len() < end {
            return None;
        }
        // When a controller's IMU is powered off (e.g. Switch Pro 0x30 without 0x40 0x01),
        // the IMU slice is all zero; skip instead of emitting a bogus -gyro_origin ghost reading.
        let mut all_zero = true;
        for s in 0..m.sample_count {
            let base = m.offset + s * m.sample_stride;
            if report[base..base + 12].iter().any(|&b| b != 0) {
                all_zero = false;
                break;
            }
        }
        if all_zero {
            return None;
        }
        let imu_cal = cal.and_then(|c| c.imu);
        let mut accel = [0.0f32; 3];
        let mut gyro = [0.0f32; 3];
        for s in 0..m.sample_count {
            let base = m.offset + s * m.sample_stride;
            let raw_a = [
                f32::from(i16::from_le_bytes([report[base], report[base + 1]])),
                f32::from(i16::from_le_bytes([report[base + 2], report[base + 3]])),
                f32::from(i16::from_le_bytes([report[base + 4], report[base + 5]])),
            ];
            let raw_g = [
                f32::from(i16::from_le_bytes([report[base + 6], report[base + 7]])),
                f32::from(i16::from_le_bytes([report[base + 8], report[base + 9]])),
                f32::from(i16::from_le_bytes([report[base + 10], report[base + 11]])),
            ];
            for i in 0..3 {
                if let Some(c) = imu_cal {
                    accel[i] += raw_a[i] * c.accel_scale[i];
                    gyro[i] += (raw_g[i] - c.gyro_origin[i]) * c.gyro_scale[i];
                } else {
                    accel[i] += raw_a[i] * m.accel_scale;
                    gyro[i] += raw_g[i] * m.gyro_scale;
                }
            }
        }
        let n = m.sample_count as f32;
        for i in 0..3 {
            accel[i] /= n;
            gyro[i] /= n;
        }
        Some(crate::sensors::Reading::Motion { accel, gyro })
    }

    /// Decode 6-axis motion using any per-unit IMU calibration registered for `device`.
    #[must_use]
    pub fn decode_motion_for(&self, device: &str, report: &[u8]) -> Option<crate::sensors::Reading> {
        let cal = calibration_for(device);
        self.decode_motion(report, cal.as_ref())
    }

    /// Every name this layout uses must mean something; a typo refuses the layout at load.
    fn validate(&self) -> Result<(), String> {
        for b in &self.buttons {
            if !matches!(b.pad.as_str(), "left_trigger" | "right_trigger") && button_index(&b.pad).is_none() {
                return Err(format!("{}: unknown pad button '{}'", self.name, b.pad));
            }
        }
        for a in &self.axes {
            if !matches!(a.pad.as_str(), "left_x" | "left_y" | "right_x" | "right_y" | "left_trigger" | "right_trigger") {
                return Err(format!("{}: unknown pad axis '{}'", self.name, a.pad));
            }
            if a.bits == 0 || a.bits > 32 || a.max <= a.min {
                return Err(format!("{}: axis '{}' has an empty range", self.name, a.pad));
            }
        }
        if let Some(bat) = &self.battery {
            if bat.mask == 0 || bat.max == 0 {
                return Err(format!("{}: battery spec must have non-zero mask and max", self.name));
            }
        }
        if let Some(m) = &self.motion {
            if m.sample_count == 0
                || m.sample_stride < 12
                || !m.accel_scale.is_finite()
                || m.accel_scale <= 0.0
                || !m.gyro_scale.is_finite()
                || m.gyro_scale <= 0.0
            {
                return Err(format!("{}: invalid motion spec", self.name));
            }
        }
        Ok(())
    }
}

fn button_index(name: &str) -> Option<u16> {
    use button::*;
    Some(match name {
        "south" => SOUTH,
        "east" => EAST,
        "west" => WEST,
        "north" => NORTH,
        "left_shoulder" => LEFT_SHOULDER,
        "right_shoulder" => RIGHT_SHOULDER,
        "back" => BACK,
        "start" => START,
        "left_stick" => LEFT_STICK,
        "right_stick" => RIGHT_STICK,
        "dpad_up" => DPAD_UP,
        "dpad_down" => DPAD_DOWN,
        "dpad_left" => DPAD_LEFT,
        "dpad_right" => DPAD_RIGHT,
        "home" => HOME,
        "capture" => CAPTURE,
        _ => return None,
    })
}

/// Every known layout: embedded ones, then the run root's `layouts/*.toml`. A file that doesn't
/// parse or validate is skipped with a log line, never half-used.
#[must_use]
pub fn all() -> &'static [Layout] {
    static ALL: std::sync::OnceLock<Vec<Layout>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut out = Vec::new();
        let mut take = |src: &str, from: &str| match toml::from_str::<Layout>(src) {
            Ok(l) => match l.validate() {
                Ok(()) => out.push(l),
                Err(e) => eprintln!("[layout] {from}: {e}"),
            },
            Err(e) => eprintln!("[layout] {from}: {e}"),
        };
        for src in EMBEDDED {
            take(src, "embedded");
        }
        if let Ok(dir) = std::fs::read_dir(crate::runroot::run_root().join("layouts")) {
            for e in dir.flatten() {
                if e.path().extension().is_some_and(|x| x == "toml") {
                    if let Ok(src) = std::fs::read_to_string(e.path()) {
                        take(&src, &e.path().display().to_string());
                    }
                }
            }
        }
        out
    })
}

static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Send a layout's start-up sequence. Each step is written as an output report padded to
/// `report_len`. A step with a `reply` is re-sent up to five times, each waiting 100 ms for an input
/// report starting with the reply, and fails the sequence if none ever comes (the retry rule SDL's
/// Switch driver uses: a pad switching baud or waking needs a moment). A step without one gets a
/// short settle before the next.
pub fn run_init(t: &dyn crate::transport::Transport, layout: &Layout, report_len: usize) -> anyhow::Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(layout.vendor_id))?;
    let _init_guard = INIT_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    run_init_locked(t, layout, report_len)
}

fn run_init_locked(t: &dyn crate::transport::Transport, layout: &Layout, report_len: usize) -> anyhow::Result<()> {
    for (i, step) in layout.init.iter().enumerate() {
        let mut buf = step.out.clone();
        if buf.len() < report_len {
            buf.resize(report_len, 0);
        }
        let Some(want) = &step.reply else {
            t.write_output(&buf)?;
            std::thread::sleep(std::time::Duration::from_millis(step.wait_ms.unwrap_or(30)));
            continue;
        };
        let mut got = false;
        for _ in 0..5 {
            t.write_output(&buf)?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
            while std::time::Instant::now() < deadline {
                let mut rep = vec![0u8; report_len.max(64)];
                if let Ok(n) = t.read_input(&mut rep, 20) {
                    if rep[..n.min(rep.len())].starts_with(want) {
                        got = true;
                        break;
                    }
                }
            }
            if got {
                break;
            }
        }
        anyhow::ensure!(got, "{}: start-up step {i} got no {want:02x?} reply after 5 tries", layout.name);
    }
    Ok(())
}

/// Whether automatic layout start-up sequences are enabled (on by default; cold USB Switch Pro
/// wake verified live on 2026-12-30; still subject to [`crate::safety::gate_write`]).
#[must_use]
pub fn pad_init_enabled() -> bool {
    true
}

/// When each layout-described device last sent a report it describes, by `(vid, pid)`.
static LAST_REPORT: std::sync::Mutex<Option<std::collections::HashMap<(u16, u16), std::time::Instant>>> =
    std::sync::Mutex::new(None);

/// The input path saw a described report from `vid:pid`.
pub fn note_report(vid: u16, pid: u16) {
    let mut g = LAST_REPORT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.get_or_insert_with(Default::default).insert((vid, pid), std::time::Instant::now());
}

/// Start every connected USB layout device that has a start-up sequence and isn't already
/// streaming. Bluetooth paths, `requires_activation` shared-PID layouts, and devices another app
/// keeps streaming are left alone; writes remain enforced by [`crate::safety::gate_write`].
pub fn wake_silent_pads() {
    let Ok(infos) = crate::transport::enumerate() else { return };
    for i in infos {
        // The layout init sequences (e.g. Switch Pro 0x80 0x02) are USB-only; never spam BT pads.
        if crate::transport::is_bluetooth_path(&i.path) {
            continue;
        }
        let Some(layout) = find(i.vid, i.pid) else { continue };
        if layout.requires_activation
            || layout.init.is_empty()
            || i.output_len == 0
            || !(i.usage_page == 0x01 && matches!(i.usage, 0x04 | 0x05))
        {
            continue;
        }
        let silent = LAST_REPORT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|m| m.get(&(i.vid, i.pid)).map(|t| t.elapsed()))
            .is_none_or(|e| e > std::time::Duration::from_secs(2));
        if !silent {
            continue;
        }
        if crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(layout.vendor_id)).is_err() {
            continue;
        }
        let _init_guard = INIT_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(t) = crate::transport::open_path(&i.path) else {
            continue;
        };
        // Re-check directly on the handle so a pad woken by another thread or app is left alone.
        let mut buf = vec![0u8; 64.max(usize::from(i.input_len))];
        if t.read_input(&mut buf, 120).is_ok_and(|n| n > 0 && buf[0] == layout.report_id) {
            continue;
        }
        match run_init_locked(t.as_ref(), layout, usize::from(i.output_len)) {
            Ok(()) => eprintln!("[layout] started {} ({:04x}:{:04x})", layout.name, i.vid, i.pid),
            Err(e) => eprintln!("[layout] could not start {}: {e}", layout.name),
        }
    }
}

/// The layout for device `vid:pid`, if one is known (ignoring `requires_activation`).
#[must_use]
pub fn find(vid: u16, pid: u16) -> Option<&'static Layout> {
    all().iter().find(|l| l.claims(vid, pid))
}

/// The layout active for a specific `device` path and `vid:pid`. Layouts with
/// `requires_activation = true` only match after [`activate`] has verified that unit.
#[must_use]
pub fn for_device(device: &str, vid: u16, pid: u16) -> Option<&'static Layout> {
    all().iter().find(|l| l.claims(vid, pid) && (!l.requires_activation || is_active(device)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch_pro() -> Layout {
        EMBEDDED.iter().map(|src| toml::from_str::<Layout>(src).unwrap()).find(|l| l.claims(0x057E, 0x2009)).unwrap()
    }

    #[test]
    fn every_shipped_layout_parses_and_validates() {
        assert!(!EMBEDDED.is_empty());
        for src in EMBEDDED {
            let l: Layout = toml::from_str(src).unwrap();
            l.validate().unwrap();
        }
    }

    #[test]
    fn wake_silent_pads_recognizes_bluetooth_paths_on_windows_and_linux() {
        use crate::transport::{is_bluetooth_path, DevicePath};
        assert!(is_bluetooth_path(&DevicePath::from_str_for_tests(
            r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002057e_pid&2009#8&abc&0&0000#{g}"
        )));
        assert!(is_bluetooth_path(&DevicePath::from_str_for_tests(
            r"\\?\hid#bthledevice#8&abc&0&0000#{g}"
        )));
        assert!(is_bluetooth_path(&DevicePath::from_str_for_tests(
            r"\\?\hid#bthenum#8&abc&0&0000#{g}"
        )));
        assert!(is_bluetooth_path(&DevicePath::from_str_for_tests(
            "/sys/devices/pci0000:00/0000:00:14.0/usb1/1-10/1-10:1.0/bluetooth/hci0/hci0:1/0005:057E:2009.0001/hidraw/hidraw3"
        )));
        assert!(!is_bluetooth_path(&DevicePath::from_str_for_tests(
            r"\\?\hid#vid_057e&pid_2009#7&1234&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        )));
        assert!(!is_bluetooth_path(&DevicePath::from_str_for_tests(
            "/sys/devices/pci0000:00/usb1/1-2/1-2:1.0/0003:057E:2009.0001/hidraw/hidraw2"
        )));
    }

    /// A live report from a resting Switch Pro (2026-09-30), first 16 bytes, zero-padded.
    fn resting() -> Vec<u8> {
        let mut r = vec![0x30, 0xA8, 0x91, 0x00, 0x80, 0x00, 0x2E, 0x78, 0x7F, 0xB9, 0xF7, 0x7B, 0x09, 0x10, 0xFD, 0x64];
        r.resize(49, 0);
        r
    }

    #[test]
    fn embedded_layouts_parse_and_validate() {
        let l = switch_pro();
        l.validate().unwrap();
        assert!(l.claims(0x057E, 0x2009));
    }

    #[test]
    fn the_bit_reader_matches_the_packed_stick_formula() {
        let r = resting();
        // SDL's formula for the left stick: x = b6 | (b7 & 0xF) << 8, y = (b7 >> 4) | b8 << 4.
        assert_eq!(bits(&r, 48, 12), Some(0x2E | ((0x78 & 0xF) << 8)));
        assert_eq!(bits(&r, 60, 12), Some((0x78 >> 4) | (0x7F << 4)));
        assert_eq!(bits(&r, 72, 12), Some(0xB9 | ((0xF7 & 0xF) << 8)));
        assert_eq!(bits(&r, 84, 12), Some((0xF7 >> 4) | (0x7B << 4)));
    }

    #[test]
    fn a_resting_switch_pro_decodes_to_a_centred_pad() {
        let pad = switch_pro().decode(&resting()).unwrap();
        // byte 4 bit 0x80 is the charging-grip flag, not a button: nothing is held.
        assert_eq!(pad.buttons, 0);
        for v in [pad.left_x, pad.left_y, pad.right_x, pad.right_y] {
            assert!(v.abs() < 0.05, "resting stick off centre: {v}");
        }
    }

    #[test]
    fn buttons_map_by_position() {
        let mut r = resting();
        r[3] = 0x08 | 0x80; // A + ZR
        r[5] = 0x02; // d-pad up
        let pad = switch_pro().decode(&r).unwrap();
        assert_eq!(pad.buttons, (1 << button::EAST) | (1 << button::DPAD_UP));
        assert_eq!(pad.right_trigger, 1.0);
    }

    #[test]
    fn other_reports_are_not_decoded() {
        let mut r = resting();
        r[0] = 0x21;
        assert!(switch_pro().decode(&r).is_none());
    }

    #[test]
    fn the_switch_pro_start_up_is_the_sdl_sequence() {
        let l = switch_pro();
        let outs: Vec<Vec<u8>> = l.init.iter().map(|s| s.out.clone()).collect();
        assert_eq!(outs[0], vec![0x80, 0x02], "handshake first");
        assert_eq!(l.init[0].reply.as_deref(), Some(&[0x81u8, 0x02][..]));
        assert_eq!(l.init[1].reply.as_deref(), Some(&[0x81u8, 0x03][..]));
        assert_eq!(l.init[2].reply.as_deref(), Some(&[0x81u8, 0x02][..]));
        assert_eq!(outs[outs.len() - 2][10..12], [0x03, 0x30], "selects full report mode");
        assert_eq!(l.init[l.init.len() - 2].reply.as_deref(), Some(&[0x21u8][..]));
        assert_eq!(outs.last().unwrap(), &vec![0x80, 0x04], "and force-USB starts the stream");
    }

    #[test]
    fn shared_pid_layout_requires_per_device_activation() {
        let path = "test-shared-pid-057e-0330";
        deactivate(path);
        assert!(for_device(path, 0x057E, 0x0330).is_none());
        assert!(for_device(path, 0x057E, 0x2009).is_some(), "Switch Pro needs no activation");
        activate(path);
        assert!(for_device(&path.to_ascii_uppercase(), 0x057E, 0x0330).is_some());
        deactivate(path);
        assert!(for_device(path, 0x057E, 0x0330).is_none());
    }

    #[test]
    fn a_layout_with_an_unknown_name_is_refused() {
        let mut l = switch_pro();
        l.buttons[0].pad = "souht".into();
        assert!(l.validate().is_err());
    }

    #[test]
    fn calibration_battery_motion_and_active_low_work_generically() {
        let l = switch_pro();
        let mut r = resting();
        // Put resting right stick at (1952, 1987) — matches live 057E:2009 factory center.
        r[9] = (1952 & 0xFF) as u8;
        r[10] = ((1952 >> 8) & 0x0F) as u8 | (((1987 & 0x0F) as u8) << 4);
        r[11] = (1987 >> 4) as u8;
        // Put 1.0 G on accel_x and 1000 raw on gyro_z across all 3 samples.
        for s in 0..3 {
            let b = 13 + s * 12;
            r[b..b + 2].copy_from_slice(&4096i16.to_le_bytes());
            r[b + 10..b + 12].copy_from_slice(&1000i16.to_le_bytes());
        }

        let mut cal = PadCalibration::default();
        cal.axes.insert(
            "right_x".into(),
            AxisCalibration { center: 1952.0, min_below: 1563.0, max_above: 1592.0 },
        );
        cal.axes.insert(
            "right_y".into(),
            AxisCalibration { center: 1987.0, min_below: 1544.0, max_above: 1555.0 },
        );
        cal.imu = Some(ImuCalibration {
            accel_origin: [0.0; 3],
            accel_scale: [4.0 / 16384.0; 3],
            gyro_origin: [0.0, 0.0, 10.0],
            gyro_scale: [(936.0 / 15326.0f32).to_radians(); 3],
        });

        register_calibration("test-switch-pro-cal", cal.clone());
        let pad = l.decode_for("TEST-SWITCH-PRO-CAL", &r).unwrap();
        assert!(pad.right_x.abs() < 1e-6, "calibrated right_x must sit at 0.0, got {}", pad.right_x);
        assert!(pad.right_y.abs() < 1e-6, "calibrated right_y must sit at 0.0, got {}", pad.right_y);

        assert_eq!(
            l.decode_battery(&r),
            Some(crate::sensors::Reading::Battery { level: 1.0, charging: Some(true) })
        );
        let Some(crate::sensors::Reading::Motion { accel, gyro }) = l.decode_motion_for("test-switch-pro-cal", &r) else {
            panic!("expected calibrated motion reading");
        };
        assert!((accel[0] - 1.0).abs() < 0.01);
        let expected_gz = (990.0 * (936.0 / 15326.0f32)).to_radians();
        assert!((gyro[2] - expected_gz).abs() < 1e-4);
        // All-zero IMU payload (IMU disabled on controller) must not emit ghost -gyro_origin motion.
        let mut r_no_imu = r.clone();
        r_no_imu[13..49].fill(0);
        assert!(l.decode_motion_for("test-switch-pro-cal", &r_no_imu).is_none());
        forget_calibration("test-switch-pro-cal");
        assert!(calibration_for("test-switch-pro-cal").is_none());

        // Active-low button support (e.g. Wii U Pro / Classic Controller bitmasks).
        let active_low_toml = r#"
            name = "Active Low Test"
            vendor_id = 0x057E
            product_ids = [0x0330]
            report_id = 0x34
            [[buttons]]
            byte = 12
            mask = 0x10
            pad = "east"
            active_low = true
        "#;
        let al: Layout = toml::from_str(active_low_toml).unwrap();
        al.validate().unwrap();
        let mut rep_idle = vec![0xFFu8; 22];
        rep_idle[0] = 0x34;
        assert_eq!(al.decode(&rep_idle).unwrap().buttons, 0);
        let mut rep_pressed = rep_idle.clone();
        rep_pressed[12] &= !0x10;
        assert_eq!(al.decode(&rep_pressed).unwrap().buttons, 1 << button::EAST);

        // Live-captured 2026-12-30 Wii U Pro 0x34 resting report decoded via embedded TOML layout.
        let wiiu = EMBEDDED
            .iter()
            .map(|src| toml::from_str::<Layout>(src).unwrap())
            .find(|l| l.claims(0x057E, 0x0330))
            .expect("embedded nintendo-wiiu-pro.toml");
        wiiu.validate().unwrap();
        let mut live_wiiu = vec![0x34, 0x00, 0x00, 0xF9, 0x07, 0x04, 0x08, 0xBD, 0x07, 0x1D, 0x08, 0xFF, 0xFF, 0x4F];
        live_wiiu.resize(22, 0xFF);
        let pad_wiiu = wiiu.decode(&live_wiiu).unwrap();
        assert_eq!(pad_wiiu.buttons, 0);
        assert_eq!(pad_wiiu.left_trigger, 0.0);
        assert_eq!(pad_wiiu.right_trigger, 0.0);
        for v in [pad_wiiu.left_x, pad_wiiu.left_y, pad_wiiu.right_x, pad_wiiu.right_y] {
            assert!(v.abs() < 0.05, "live Wii U Pro resting stick off centre: {v}");
        }
        assert_eq!(
            wiiu.decode_battery(&live_wiiu),
            Some(crate::sensors::Reading::Battery { level: 1.0, charging: Some(false) })
        );
    }
}
