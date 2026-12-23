// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Protocol-agnostic hardware capability spine.
//!
//! Hardware is self-describing information on a wire. This module defines the typed capability
//! facets (`BatteryInfo`, `DpiInfo`, `PollingInfo`, `SwitchTuning`, `ZoneGeometry`,
//! `HardwareDescriptor`) and the [`CapabilityBackend`] trait so every dialect — Razer, Logitech
//! HID++ 2.0, QMK/VIA/Vial, HID LampArray, or raw USB HID descriptors — speaks the exact same
//! semantic vocabulary with zero Razer 80-byte frame reshaping and built-in read-back verification.

use anyhow::{bail, Result};

/// Typed battery telemetry reported by any wireless peripheral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryInfo {
    pub percent: u8,
    pub charging: bool,
    pub voltage_mv: Option<u16>,
    pub source: &'static str,
}

/// Typed optical/laser sensor DPI state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpiInfo {
    pub x: u16,
    pub y: u16,
    pub default_x: Option<u16>,
    pub default_y: Option<u16>,
    pub stages: Vec<(u16, u16)>,
}

/// Typed USB / wireless polling rate state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollingInfo {
    pub hz: u16,
    pub supported_hz: Vec<u16>,
}

/// Typed analog / Hall-effect switch tuning (Razer Analog, Logitech Superstrike `0x1B0C`, Wooting/QMK HE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchTuning {
    /// Actuation point in micrometers (e.g. `1200` = 1.2 mm).
    pub actuation_um: Option<u16>,
    /// Rapid Trigger press sensitivity in micrometers.
    pub rapid_trigger_press_um: Option<u16>,
    /// Rapid Trigger release sensitivity in micrometers.
    pub rapid_trigger_release_um: Option<u16>,
    /// Simultaneous Opposing Cardinal Directions (Snap-Tap / SOCD) enable flag.
    pub socd: Option<bool>,
}

/// Typed lighting zone geometry (unifies Razer matrices, VialRGB, HID LampArray 3D, and linear strips).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZoneGeometry {
    Single,
    Linear { count: u16 },
    Matrix { rows: u16, cols: u16 },
    Spatial3D {
        positions_um: Vec<(i32, i32, i32)>,
        bounds_um: (i32, i32, i32),
    },
}

/// Self-discovered peripheral descriptor synthesized from live wire metadata (HID descriptors,
/// HID++ `IFeatureSet`, Vial LZMA layout, LampArray attributes, or Razer probes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareDescriptor {
    pub dialect: &'static str,
    pub name: Option<String>,
    pub capabilities: Vec<&'static str>,
    pub zones: Vec<ZoneGeometry>,
}

/// Protocol-agnostic capability backend implemented by each peripheral dialect.
///
/// Built-in `*_verified` methods enforce Neuron's read-back honesty contract automatically for
/// every dialect: a write is only accepted as confirmed when the hardware reads back the target state.
pub trait CapabilityBackend {
    fn describe(&self) -> HardwareDescriptor;

    /// Lightweight static dialect identifier (avoids allocating a full [`HardwareDescriptor`]).
    fn dialect(&self) -> &'static str {
        self.describe().dialect
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        None
    }

    fn read_dpi(&self) -> Option<DpiInfo> {
        None
    }

    fn write_dpi(&self, _x: u16, _y: u16) -> Result<DpiInfo> {
        bail!("DPI writes are not supported by this backend")
    }

    fn read_polling_hz(&self) -> Option<u16> {
        None
    }

    fn write_polling_hz(&self, _hz: u16) -> Result<u16> {
        bail!("polling rate writes are not supported by this backend")
    }

    /// Write DPI and verify that the device's read-back matches `(x, y)` (within optional tolerance
    /// for stepped sensors, defaulting to exact match).
    fn write_dpi_verified(&self, x: u16, y: u16) -> Result<DpiInfo> {
        if x == 0 || y == 0 {
            bail!("DPI must be non-zero");
        }
        let readback = self.write_dpi(x, y)?;
        if readback.x != x || readback.y != y {
            bail!(
                "DPI read-back mismatch: requested ({x}, {y}), hardware reported ({}, {})",
                readback.x,
                readback.y
            );
        }
        Ok(readback)
    }

    /// Write polling rate in Hz and verify that the device reads back the requested rate.
    fn write_polling_verified(&self, hz: u16) -> Result<u16> {
        if hz == 0 {
            bail!("polling rate must be non-zero");
        }
        let readback = self.write_polling_hz(hz)?;
        if readback != hz {
            bail!("polling rate read-back mismatch: requested {hz} Hz, hardware reported {readback} Hz");
        }
        Ok(readback)
    }

    fn read_brightness_percent(&self) -> Option<u8> {
        None
    }

    fn write_brightness_percent(&self, _percent: u8) -> Result<u8> {
        bail!("brightness writes are not supported by this backend")
    }

    fn read_idle_timeout_secs(&self) -> Option<u16> {
        None
    }

    fn read_game_mode(&self) -> Option<bool> {
        None
    }

    fn write_game_mode(&self, _on: bool) -> Result<bool> {
        bail!("game mode writes are not supported by this backend")
    }

    fn read_switch_tuning(&self) -> Option<SwitchTuning> {
        None
    }

    fn write_switch_tuning(&self, _tuning: SwitchTuning) -> Result<SwitchTuning> {
        bail!("switch tuning writes are not supported by this backend")
    }

    /// Write analog / Hall-effect switch tuning and verify that every requested field reads back.
    fn write_switch_tuning_verified(&self, tuning: SwitchTuning) -> Result<SwitchTuning> {
        let readback = self.write_switch_tuning(tuning)?;
        if tuning.actuation_um.is_some() && readback.actuation_um != tuning.actuation_um {
            bail!(
                "actuation read-back mismatch: requested {:?}, hardware reported {:?}",
                tuning.actuation_um,
                readback.actuation_um
            );
        }
        if tuning.rapid_trigger_press_um.is_some()
            && readback.rapid_trigger_press_um != tuning.rapid_trigger_press_um
        {
            bail!(
                "rapid-trigger press read-back mismatch: requested {:?}, hardware reported {:?}",
                tuning.rapid_trigger_press_um,
                readback.rapid_trigger_press_um
            );
        }
        if tuning.rapid_trigger_release_um.is_some()
            && readback.rapid_trigger_release_um != tuning.rapid_trigger_release_um
        {
            bail!(
                "rapid-trigger release read-back mismatch: requested {:?}, hardware reported {:?}",
                tuning.rapid_trigger_release_um,
                readback.rapid_trigger_release_um
            );
        }
        if tuning.socd.is_some() && readback.socd != tuning.socd {
            bail!(
                "SOCD read-back mismatch: requested {:?}, hardware reported {:?}",
                tuning.socd,
                readback.socd
            );
        }
        Ok(readback)
    }
}

/// Decorator wrapping any [`CapabilityBackend`] with an OS/BLE battery fallback (e.g. Linux
/// `/sys/class/power_supply` or BlueZ `org.bluez.Battery1`) when the protocol dialect cannot read
/// battery natively over Bluetooth.
pub struct FallbackBatteryBackend<B> {
    pub inner: B,
    pub fallback_battery: Option<BatteryInfo>,
}

impl<T: CapabilityBackend + ?Sized> CapabilityBackend for Box<T> {
    fn describe(&self) -> HardwareDescriptor {
        (**self).describe()
    }
    fn dialect(&self) -> &'static str {
        (**self).dialect()
    }
    fn read_battery(&self) -> Option<BatteryInfo> {
        (**self).read_battery()
    }
    fn read_dpi(&self) -> Option<DpiInfo> {
        (**self).read_dpi()
    }
    fn write_dpi(&self, x: u16, y: u16) -> Result<DpiInfo> {
        (**self).write_dpi(x, y)
    }
    fn read_polling_hz(&self) -> Option<u16> {
        (**self).read_polling_hz()
    }
    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        (**self).write_polling_hz(hz)
    }
    fn read_brightness_percent(&self) -> Option<u8> {
        (**self).read_brightness_percent()
    }
    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        (**self).write_brightness_percent(percent)
    }
    fn read_idle_timeout_secs(&self) -> Option<u16> {
        (**self).read_idle_timeout_secs()
    }
    fn read_game_mode(&self) -> Option<bool> {
        (**self).read_game_mode()
    }
    fn write_game_mode(&self, on: bool) -> Result<bool> {
        (**self).write_game_mode(on)
    }
    fn read_switch_tuning(&self) -> Option<SwitchTuning> {
        (**self).read_switch_tuning()
    }
    fn write_switch_tuning(&self, tuning: SwitchTuning) -> Result<SwitchTuning> {
        (**self).write_switch_tuning(tuning)
    }
}

impl<B: CapabilityBackend> CapabilityBackend for FallbackBatteryBackend<B> {
    fn dialect(&self) -> &'static str {
        self.inner.dialect()
    }
    fn describe(&self) -> HardwareDescriptor {
        let mut desc = self.inner.describe();
        if self.fallback_battery.is_some() && !desc.capabilities.contains(&"battery") {
            desc.capabilities.push("battery");
        }
        desc
    }
    fn read_battery(&self) -> Option<BatteryInfo> {
        self.inner.read_battery().or(self.fallback_battery)
    }
    fn read_dpi(&self) -> Option<DpiInfo> {
        self.inner.read_dpi()
    }
    fn write_dpi(&self, x: u16, y: u16) -> Result<DpiInfo> {
        self.inner.write_dpi(x, y)
    }
    fn read_polling_hz(&self) -> Option<u16> {
        self.inner.read_polling_hz()
    }
    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        self.inner.write_polling_hz(hz)
    }
    fn read_brightness_percent(&self) -> Option<u8> {
        self.inner.read_brightness_percent()
    }
    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        self.inner.write_brightness_percent(percent)
    }
    fn read_idle_timeout_secs(&self) -> Option<u16> {
        self.inner.read_idle_timeout_secs()
    }
    fn read_game_mode(&self) -> Option<bool> {
        self.inner.read_game_mode()
    }
    fn write_game_mode(&self, on: bool) -> Result<bool> {
        self.inner.write_game_mode(on)
    }
    fn read_switch_tuning(&self) -> Option<SwitchTuning> {
        self.inner.read_switch_tuning()
    }
    fn write_switch_tuning(&self, tuning: SwitchTuning) -> Result<SwitchTuning> {
        self.inner.write_switch_tuning(tuning)
    }
}
