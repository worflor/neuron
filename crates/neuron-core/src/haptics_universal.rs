// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Cross-platform, descriptor-driven USB-IF HUTRR 63 (HID Haptics Page `0x0E`) controller.
//!
//! Discovers `ManualTrigger` (`0x21`), `Intensity` (`0x23`), and the paired repeat group
//! (`RepeatCount` `0x24`, `RetriggerPeriod` `0x25`, `WaveformCutoffTime` `0x28`) directly from
//! a [`CompiledReportMap`] with zero hardcoded VID/PID tables, and encodes Output reports via
//! [`CompiledReportMap::encode_report_clamped`].

use anyhow::{bail, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::hid_schema::{CompiledReportMap, ReportKind};
use crate::transport::Transport;

/// USB-IF HUTRR 63 Haptics Usage Page (`0x0E`).
pub const PAGE_HAPTICS: u16 = 0x0E;
/// Haptics Output usages verified from USB-IF HUTRR 63 / HUT 1.21.
pub const USAGE_MANUAL_TRIGGER: u16 = 0x21;
pub const USAGE_INTENSITY: u16 = 0x23;
pub const USAGE_REPEAT_COUNT: u16 = 0x24;
pub const USAGE_RETRIGGER_PERIOD: u16 = 0x25;
pub const USAGE_WAVEFORM_CUTOFF_TIME: u16 = 0x28;

/// Standard HUTRR 63 waveform usage IDs (`0x1001..=0x1007`).
pub const WAVEFORM_NONE: u16 = 0x1001;
pub const WAVEFORM_STOP: u16 = 0x1002;
pub const WAVEFORM_CLICK: u16 = 0x1003;
pub const WAVEFORM_BUZZ_CONTINUOUS: u16 = 0x1004;
pub const WAVEFORM_RUMBLE_CONTINUOUS: u16 = 0x1005;
pub const WAVEFORM_PRESS: u16 = 0x1006;
pub const WAVEFORM_RELEASE: u16 = 0x1007;

/// Implicit HUTRR 63 ordinals mandated by the specification (`1 = None`, `2 = Stop`).
pub const ORDINAL_NONE: u16 = 1;
pub const ORDINAL_STOP: u16 = 2;

/// One manual haptic feedback trigger command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HapticsCommand {
    /// 1-based Ordinal into the device's `WaveformList` (`1 = None`, `2 = Stop`, `>= 3` = device waveforms).
    pub waveform_ordinal: u16,
    /// Intensity percentage (`0..=100`; `0` disables transducer).
    pub intensity_pct: u8,
    /// Number of repeats after initial play (`0` = play once).
    pub repeat_count: u8,
    /// Delay in milliseconds between repeated triggers.
    pub retrigger_period_ms: u16,
    /// Maximum duration in milliseconds before automatic cutoff (`0` = device default).
    pub cutoff_ms: u16,
}

impl HapticsCommand {
    #[must_use]
    pub const fn one_shot(waveform_ordinal: u16, intensity_pct: u8) -> Self {
        Self {
            waveform_ordinal,
            intensity_pct,
            repeat_count: 0,
            retrigger_period_ms: 0,
            cutoff_ms: 0,
        }
    }

    #[must_use]
    pub const fn stop() -> Self {
        Self::one_shot(ORDINAL_STOP, 0)
    }
}

/// Discovered HUTRR 63 Manual Trigger Output report layout.
#[derive(Debug, Clone)]
pub struct SimpleHapticsController {
    pub name: Option<String>,
    pub report_id: u8,
    pub has_intensity: bool,
    pub has_repeat_group: bool,
    map: CompiledReportMap,
}

impl SimpleHapticsController {
    /// Discover a HUTRR 63 `ManualTrigger` (`0x0E/0x21`) Output report from any compiled HID
    /// descriptor. Returns `None` if no non-constant `ManualTrigger` Output field exists.
    #[must_use]
    pub fn discover(map: &CompiledReportMap, name: Option<String>) -> Option<Self> {
        for (&(kind, report_id), fields) in &map.fields {
            if kind != ReportKind::Output {
                continue;
            }
            let Some(manual) = fields.iter().find(|f| {
                !f.constant
                    && f.variable
                    && f.usage_page == PAGE_HAPTICS
                    && f.usage == USAGE_MANUAL_TRIGGER
            }) else {
                continue;
            };
            let parent = manual.parent_usage;
            let in_group = |usage: u16| {
                fields.iter().any(|f| {
                    !f.constant
                        && f.variable
                        && f.parent_usage == parent
                        && f.usage_page == PAGE_HAPTICS
                        && f.usage == usage
                })
            };
            let has_intensity = in_group(USAGE_INTENSITY);
            // HUTRR 63 paired rule: RepeatCount, RetriggerPeriod, and WaveformCutoffTime are
            // optional as a group — treat repeat support as present when all three exist.
            let has_repeat_group = in_group(USAGE_REPEAT_COUNT)
                && in_group(USAGE_RETRIGGER_PERIOD)
                && in_group(USAGE_WAVEFORM_CUTOFF_TIME);
            return Some(Self {
                name,
                report_id,
                has_intensity,
                has_repeat_group,
                map: map.clone(),
            });
        }
        None
    }

    /// Encode a [`HapticsCommand`] into its exact wire Output report bytes using the compiled
    /// descriptor's bit positions, validating `waveform_ordinal` against the descriptor's logical
    /// range and linearly scaling `intensity_pct` (`0..=100`) into `Intensity`'s logical range.
    #[must_use]
    pub fn encode_trigger(&self, cmd: HapticsCommand) -> Option<Vec<u8>> {
        let fields = self.map.output_fields_for(self.report_id);
        let manual = fields.iter().find(|f| {
            !f.constant
                && f.variable
                && f.usage_page == PAGE_HAPTICS
                && f.usage == USAGE_MANUAL_TRIGGER
        })?;
        let ord = i64::from(cmd.waveform_ordinal);
        if manual.logical_max >= manual.logical_min
            && (ord < manual.logical_min || ord > manual.logical_max)
        {
            return None;
        }
        let mut vals = Vec::with_capacity(5);
        vals.push(((PAGE_HAPTICS, USAGE_MANUAL_TRIGGER), ord));
        if self.has_intensity {
            let pct = i128::from(cmd.intensity_pct.min(100));
            let scaled = if let Some(int_f) = fields.iter().find(|f| {
                !f.constant
                    && f.variable
                    && f.parent_usage == manual.parent_usage
                    && f.usage_page == PAGE_HAPTICS
                    && f.usage == USAGE_INTENSITY
            }) {
                if int_f.logical_max > int_f.logical_min {
                    let lmin = i128::from(int_f.logical_min);
                    let span = i128::from(int_f.logical_max) - lmin;
                    (lmin + (span * pct + 50) / 100) as i64
                } else {
                    pct as i64
                }
            } else {
                pct as i64
            };
            vals.push(((PAGE_HAPTICS, USAGE_INTENSITY), scaled));
        }
        if self.has_repeat_group {
            vals.push(((PAGE_HAPTICS, USAGE_REPEAT_COUNT), i64::from(cmd.repeat_count)));
            vals.push((
                (PAGE_HAPTICS, USAGE_RETRIGGER_PERIOD),
                i64::from(cmd.retrigger_period_ms),
            ));
            vals.push((
                (PAGE_HAPTICS, USAGE_WAVEFORM_CUTOFF_TIME),
                i64::from(cmd.cutoff_ms),
            ));
        }
        self.map
            .encode_report_clamped(ReportKind::Output, self.report_id, &vals)
    }

    /// Send a manual haptic feedback trigger over `t`.
    pub fn send_trigger(&self, t: &dyn Transport, cmd: HapticsCommand) -> Result<()> {
        let Some(report) = self.encode_trigger(cmd) else {
            bail!("failed to encode HUTRR 63 ManualTrigger output report");
        };
        t.write_output(&report)
    }

    /// Stop any active continuous haptic waveform (`Ordinal 2 = WaveformStop`).
    pub fn stop(&self, t: &dyn Transport) -> Result<()> {
        self.send_trigger(t, HapticsCommand::stop())
    }
}

impl CapabilityBackend for SimpleHapticsController {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = vec!["hid-haptics", "haptics-manual-trigger"];
        if self.has_intensity {
            capabilities.push("haptics-intensity");
        }
        if self.has_repeat_group {
            capabilities.push("haptics-repeat");
        }
        HardwareDescriptor {
            dialect: "hid-haptics",
            name: self.name.clone(),
            capabilities,
            zones: Vec::new(),
        }
    }
}
