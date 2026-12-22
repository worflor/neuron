// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal USB-IF UVC 1.5 Camera Control (`V4L2` on Linux, `KSPROPERTY_VIDEOPROCAMP` /
//! `KSPROPERTY_CAMERACONTROL` on Windows).
//!
//! Replaces Logitech G Hub / Logi Tune camera tabs, Elgato Camera Hub, and vendor webcam apps
//! with dependency-ordered, step-quantized exposure, white-balance, focus, zoom, pan/tilt,
//! gain, and backlight presets tied directly to Neuron's `Trigger -> Action` and lighting scenes.

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};

/// USB-IF UVC 1.5 terminal unit kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UvcUnitKind {
    /// Camera Terminal (`CT`, Input Terminal `ITT_CAMERA = 0x0201`).
    CameraTerminal,
    /// Processing Unit (`PU`, `VC_PROCESSING_UNIT = 0x05`).
    ProcessingUnit,
}

/// Cross-platform camera control identifier spanning UVC 1.5, Linux V4L2, and Windows KS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CameraControl {
    // --- Processing Unit (PU) ---
    Brightness,
    Contrast,
    Hue,
    Saturation,
    Sharpness,
    Gamma,
    WhiteBalanceAuto,
    WhiteBalanceTemperature,
    BacklightCompensation,
    Gain,
    PowerLineFrequency,
    // --- Camera Terminal (CT) ---
    ExposureAuto,
    ExposureAbsolute,
    FocusAuto,
    FocusAbsolute,
    ZoomAbsolute,
    PanAbsolute,
    TiltAbsolute,
    Privacy,
}

impl CameraControl {
    /// USB-IF UVC 1.5 `(UvcUnitKind, ControlSelector)` pair.
    #[must_use]
    pub const fn uvc_selector(self) -> (UvcUnitKind, u8) {
        match self {
            Self::BacklightCompensation => (UvcUnitKind::ProcessingUnit, 0x01),
            Self::Brightness => (UvcUnitKind::ProcessingUnit, 0x02),
            Self::Contrast => (UvcUnitKind::ProcessingUnit, 0x03),
            Self::Gain => (UvcUnitKind::ProcessingUnit, 0x04),
            Self::PowerLineFrequency => (UvcUnitKind::ProcessingUnit, 0x05),
            Self::Hue => (UvcUnitKind::ProcessingUnit, 0x06),
            Self::Saturation => (UvcUnitKind::ProcessingUnit, 0x07),
            Self::Sharpness => (UvcUnitKind::ProcessingUnit, 0x08),
            Self::Gamma => (UvcUnitKind::ProcessingUnit, 0x09),
            Self::WhiteBalanceTemperature => (UvcUnitKind::ProcessingUnit, 0x0A),
            Self::WhiteBalanceAuto => (UvcUnitKind::ProcessingUnit, 0x0B),
            Self::ExposureAuto => (UvcUnitKind::CameraTerminal, 0x02),
            Self::ExposureAbsolute => (UvcUnitKind::CameraTerminal, 0x04),
            Self::FocusAbsolute => (UvcUnitKind::CameraTerminal, 0x06),
            Self::FocusAuto => (UvcUnitKind::CameraTerminal, 0x08),
            Self::ZoomAbsolute => (UvcUnitKind::CameraTerminal, 0x0B),
            Self::PanAbsolute | Self::TiltAbsolute => (UvcUnitKind::CameraTerminal, 0x0D),
            Self::Privacy => (UvcUnitKind::CameraTerminal, 0x11),
        }
    }

    /// Standard Linux V4L2 control ID (`linux/v4l2-controls.h`).
    #[must_use]
    pub const fn v4l2_cid(self) -> u32 {
        match self {
            Self::Brightness => 0x0098_0900,
            Self::Contrast => 0x0098_0901,
            Self::Saturation => 0x0098_0902,
            Self::Hue => 0x0098_0903,
            Self::WhiteBalanceAuto => 0x0098_090C,
            Self::Gamma => 0x0098_0910,
            Self::Gain => 0x0098_0913,
            Self::PowerLineFrequency => 0x0098_0918,
            Self::WhiteBalanceTemperature => 0x0098_091A,
            Self::Sharpness => 0x0098_091B,
            Self::BacklightCompensation => 0x0098_091C,
            Self::ExposureAuto => 0x009A_0901,
            Self::ExposureAbsolute => 0x009A_0902,
            Self::PanAbsolute => 0x009A_0908,
            Self::TiltAbsolute => 0x009A_0909,
            Self::FocusAbsolute => 0x009A_090A,
            Self::FocusAuto => 0x009A_090C,
            Self::ZoomAbsolute => 0x009A_090D,
            Self::Privacy => 0x009A_0910,
        }
    }

    /// Windows `PROPSETID_VIDCAP_VIDEOPROCAMP` (false) or `PROPSETID_VIDCAP_CAMERACONTROL` (true)
    /// property ID. For auto-vs-manual flag distinction, see [`Self::windows_ks_property_flags`].
    #[must_use]
    pub const fn windows_ks_property(self) -> (bool, u32) {
        let (is_cam, prop, _) = self.windows_ks_property_flags();
        (is_cam, prop)
    }

    /// Windows KS property mapping returning `(is_camera_control, property_id, is_auto_flag)`.
    /// When `is_auto_flag` is `true`, the KS `Flags` field toggles `KSPROPERTY_*_FLAGS_AUTO` (`0x01`)
    /// vs `MANUAL` (`0x02`) rather than writing a scalar value directly.
    #[must_use]
    pub const fn windows_ks_property_flags(self) -> (bool, u32, bool) {
        match self {
            Self::Brightness => (false, 0, false),
            Self::Contrast => (false, 1, false),
            Self::Hue => (false, 2, false),
            Self::Saturation => (false, 3, false),
            Self::Sharpness => (false, 4, false),
            Self::Gamma => (false, 5, false),
            Self::WhiteBalanceTemperature => (false, 7, false),
            Self::WhiteBalanceAuto => (false, 7, true),
            Self::BacklightCompensation => (false, 8, false),
            Self::Gain => (false, 9, false),
            Self::PowerLineFrequency => (false, 13, false),
            Self::PanAbsolute => (true, 0, false),
            Self::TiltAbsolute => (true, 1, false),
            Self::ZoomAbsolute => (true, 3, false),
            Self::ExposureAbsolute => (true, 4, false),
            Self::ExposureAuto => (true, 4, true),
            Self::FocusAbsolute => (true, 6, false),
            Self::FocusAuto => (true, 6, true),
            Self::Privacy => (true, 18, false),
        }
    }

    /// If setting this control manually requires disabling an auto-mode toggle first on UVC/V4L2
    /// firmware (e.g., Logitech C920/Brio, Elgato Facecam), returns `(auto_control, manual_mode_value)`.
    #[must_use]
    pub const fn manual_prerequisite(self) -> Option<(Self, i32)> {
        match self {
            // V4L2_EXPOSURE_MANUAL = 1 (Aperture Priority Auto = 3)
            Self::ExposureAbsolute => Some((Self::ExposureAuto, 1)),
            Self::WhiteBalanceTemperature => Some((Self::WhiteBalanceAuto, 0)),
            Self::FocusAbsolute => Some((Self::FocusAuto, 0)),
            _ => None,
        }
    }

    /// Sort key so auto-mode gates are always written before their dependent manual values.
    #[must_use]
    const fn apply_order(self) -> u8 {
        match self {
            Self::ExposureAuto | Self::WhiteBalanceAuto | Self::FocusAuto => 0,
            _ => 1,
        }
    }
}

/// Hardware-advertised range and step size for a single camera control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

impl ControlRange {
    /// Returns `true` when `min <= max` and `step >= 1`.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.min <= self.max && self.step >= 1
    }

    /// Clamp `value` to `[min, max]` and snap it to the nearest valid hardware step grid point.
    #[must_use]
    pub const fn clamp_and_quantize(self, value: i32) -> i32 {
        if self.min >= self.max {
            return self.min;
        }
        let clamped = if value < self.min {
            self.min
        } else if value > self.max {
            self.max
        } else {
            value
        };
        if self.step <= 1 {
            return clamped;
        }
        let offset = (clamped as i64) - (self.min as i64);
        let step = self.step as i64;
        let snapped = ((offset + step / 2) / step) * step;
        let res = (self.min as i64) + snapped;
        if res > self.max as i64 {
            self.max
        } else if res < self.min as i64 {
            self.min
        } else {
            res as i32
        }
    }

    /// Map a normalized `[0.0, 1.0]` knob/fader position onto the quantized hardware range.
    #[must_use]
    pub fn from_normalized(self, norm: f32) -> i32 {
        let t = if norm.is_finite() {
            norm.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let span = (self.max as f64) - (self.min as f64);
        let raw = (self.min as f64) + span * (t as f64);
        self.clamp_and_quantize(raw.round() as i32)
    }

    /// Map a hardware control value back to `[0.0, 1.0]`.
    #[must_use]
    pub fn to_normalized(self, value: i32) -> f32 {
        let span = (self.max as f64) - (self.min as f64);
        if span <= 0.0 {
            return 0.0;
        }
        (((value.clamp(self.min, self.max) as f64) - (self.min as f64)) / span) as f32
    }
}

/// Named UVC camera preset (e.g., `"studio-keylight"`, `"daylight"`, `"privacy"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraPreset {
    pub name: String,
    pub settings: Vec<(CameraControl, i32)>,
}

impl CameraPreset {
    #[must_use]
    pub fn new(name: impl Into<String>, settings: Vec<(CameraControl, i32)>) -> Self {
        Self {
            name: name.into(),
            settings,
        }
    }

    /// Validated write sequence that rejects presets pairing a manual-only control with an
    /// incompatible auto-mode value (which real V4L2/UVC firmware rejects with `EBUSY`).
    pub fn ordered_writes_checked(&self) -> anyhow::Result<Vec<(CameraControl, i32)>> {
        for &(ctrl, _) in &self.settings {
            if let Some((auto_ctrl, manual_val)) = ctrl.manual_prerequisite() {
                if let Some(&(_, auto_val)) = self.settings.iter().find(|&&(c, _)| c == auto_ctrl) {
                    anyhow::ensure!(
                        auto_val == manual_val,
                        "camera preset '{}' pairs {:?} with incompatible {:?}={auto_val} (requires {manual_val})",
                        self.name,
                        ctrl,
                        auto_ctrl
                    );
                }
            }
        }
        Ok(self.ordered_writes())
    }

    #[must_use]
    pub fn ordered_writes(&self) -> Vec<(CameraControl, i32)> {
        let mut out: Vec<(CameraControl, i32)> = Vec::with_capacity(self.settings.len() + 3);
        for &(ctrl, val) in &self.settings {
            if let Some((auto_ctrl, manual_val)) = ctrl.manual_prerequisite() {
                let already_present = self.settings.iter().any(|&(c, _)| c == auto_ctrl)
                    || out.iter().any(|&(c, _)| c == auto_ctrl);
                if !already_present {
                    out.push((auto_ctrl, manual_val));
                }
            }
            out.push((ctrl, val));
        }
        out.sort_by_key(|&(c, _)| c.apply_order());
        out
    }
}

/// OS-agnostic UVC control transport (implemented over V4L2 on Linux, KS/DirectShow on Windows,
/// or a mock in tests).
pub trait CameraTransport {
    fn query_range(&self, control: CameraControl) -> Result<ControlRange>;
    fn get_control(&self, control: CameraControl) -> Result<i32>;
    fn set_control(&mut self, control: CameraControl, value: i32) -> Result<()>;
}

/// Discovered local UVC camera endpoint metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvcCameraInfo {
    pub device_path: String,
    pub name: String,
}

/// Enumerate `/sys/class/video4linux/video*` capture nodes safely on Linux (read-only).
#[cfg(target_os = "linux")]
#[must_use]
pub fn enumerate_linux_uvc_cameras() -> Vec<UvcCameraInfo> {
    let mut cameras = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/video4linux") else {
        return cameras;
    };
    for entry in entries.flatten() {
        let node = entry.file_name().to_string_lossy().into_owned();
        if !node.starts_with("video") {
            continue;
        }
        let name_path = entry.path().join("name");
        let name = std::fs::read_to_string(name_path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| node.clone());
        cameras.push(UvcCameraInfo {
            device_path: format!("/dev/{node}"),
            name,
        });
    }
    cameras.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    cameras
}

/// Neuron [`CapabilityBackend`] wrapper for any UVC 1.5 camera.
pub struct UvcCameraBackend<T: CameraTransport> {
    pub name: String,
    transport: T,
}

impl<T: CameraTransport> UvcCameraBackend<T> {
    #[must_use]
    pub fn new(name: impl Into<String>, transport: T) -> Self {
        Self {
            name: name.into(),
            transport,
        }
    }

    /// Safely set a single control, clamping and quantizing to the camera's reported range.
    pub fn set_clamped(&mut self, control: CameraControl, value: i32) -> Result<i32> {
        let range = self.transport.query_range(control)?;
        let q = range.clamp_and_quantize(value);
        self.transport.set_control(control, q)?;
        Ok(q)
    }

    /// Set a control from a normalized `[0.0, 1.0]` fader/knob value.
    pub fn set_normalized(&mut self, control: CameraControl, norm: f32) -> Result<i32> {
        let range = self.transport.query_range(control)?;
        let q = range.from_normalized(norm);
        self.transport.set_control(control, q)?;
        Ok(q)
    }

    /// Apply a full [`CameraPreset`] in dependency order (auto-mode gates first, then manual values).
    pub fn apply_preset(&mut self, preset: &CameraPreset) -> Result<Vec<(CameraControl, i32)>> {
        if preset.settings.is_empty() {
            bail!("uvc preset '{}' has no settings", preset.name);
        }
        let ordered = preset.ordered_writes();
        let mut applied = Vec::with_capacity(ordered.len());
        for (ctrl, val) in ordered {
            let q = self.set_clamped(ctrl, val)?;
            applied.push((ctrl, q));
        }
        Ok(applied)
    }

    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }
}

impl<T: CameraTransport> CapabilityBackend for UvcCameraBackend<T> {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "uvc-camera",
            name: Some(self.name.clone()),
            capabilities: vec!["camera-exposure", "camera-white-balance", "camera-ptz", "camera-presets"],
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct MockCamera {
        ranges: BTreeMap<CameraControl, ControlRange>,
        values: BTreeMap<CameraControl, i32>,
        write_log: Vec<(CameraControl, i32)>,
    }

    impl MockCamera {
        fn new() -> Self {
            let mut ranges = BTreeMap::new();
            ranges.insert(CameraControl::ExposureAuto, ControlRange { min: 1, max: 3, step: 1, default: 3 });
            ranges.insert(CameraControl::ExposureAbsolute, ControlRange { min: 3, max: 2047, step: 1, default: 250 });
            ranges.insert(CameraControl::WhiteBalanceAuto, ControlRange { min: 0, max: 1, step: 1, default: 1 });
            ranges.insert(CameraControl::WhiteBalanceTemperature, ControlRange { min: 2800, max: 6500, step: 100, default: 4500 });
            ranges.insert(CameraControl::ZoomAbsolute, ControlRange { min: 100, max: 500, step: 10, default: 100 });
            let mut values = BTreeMap::new();
            for (&k, &r) in &ranges {
                values.insert(k, r.default);
            }
            Self { ranges, values, write_log: Vec::new() }
        }
    }

    impl CameraTransport for MockCamera {
        fn query_range(&self, control: CameraControl) -> Result<ControlRange> {
            self.ranges.get(&control).copied().ok_or_else(|| anyhow::anyhow!("unsupported {control:?}"))
        }
        fn get_control(&self, control: CameraControl) -> Result<i32> {
            self.values.get(&control).copied().ok_or_else(|| anyhow::anyhow!("unsupported {control:?}"))
        }
        fn set_control(&mut self, control: CameraControl, value: i32) -> Result<()> {
            // Enforce real-world UVC firmware rule: manual exposure rejected while auto is active.
            if control == CameraControl::ExposureAbsolute && self.values.get(&CameraControl::ExposureAuto) != Some(&1) {
                bail!("EBUSY: ExposureAuto must be set to manual (1) first");
            }
            if control == CameraControl::WhiteBalanceTemperature && self.values.get(&CameraControl::WhiteBalanceAuto) != Some(&0) {
                bail!("EBUSY: WhiteBalanceAuto must be disabled (0) first");
            }
            self.values.insert(control, value);
            self.write_log.push((control, value));
            Ok(())
        }
    }

    #[test]
    fn uvc_preset_enforces_auto_prerequisite_order_and_step_quantization() {
        let mut cam = UvcCameraBackend::new("Studio Webcam", MockCamera::new());
        let preset = CameraPreset::new(
            "keylight-5600k",
            vec![
                (CameraControl::ExposureAbsolute, 166),
                (CameraControl::WhiteBalanceTemperature, 5560), // snaps to 5600 (step=100)
                (CameraControl::ZoomAbsolute, 999),             // clamps to 500
            ],
        );

        let applied = cam.apply_preset(&preset).unwrap();
        assert_eq!(applied[0], (CameraControl::ExposureAuto, 1));
        assert_eq!(applied[1], (CameraControl::WhiteBalanceAuto, 0));
        assert_eq!(applied[2], (CameraControl::ExposureAbsolute, 166));
        assert_eq!(applied[3], (CameraControl::WhiteBalanceTemperature, 5600));
        assert_eq!(applied[4], (CameraControl::ZoomAbsolute, 500));

        // Normalized knob control -> exact 10-step zoom grid
        let z = cam.set_normalized(CameraControl::ZoomAbsolute, 0.5).unwrap();
        assert_eq!(z, 300);
        assert_eq!(cam.describe().dialect, "uvc-camera");
    }
}
