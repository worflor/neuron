// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal USB-IF HID Telephony (`Usage Page 0x0B`) & LED (`Usage Page 0x08`) headset /
//! conference speakerphone controller.
//!
//! Replaces Jabra Direct, Poly Lens, Yealink USB Connect, and EPOS Connect for physical call-hook,
//! mute-button, and headset LED synchronization using zero VID/PID tables over Neuron's
//! [`CompiledReportMap`].

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::hid_schema::{BitField, CompiledReportMap, ReportKind};
use crate::transport::Transport;

pub const PAGE_LED: u16 = 0x0008;
pub const PAGE_TELEPHONY: u16 = 0x000B;

pub const USAGE_TEL_PHONE: u16 = 0x0001;
pub const USAGE_TEL_HEADSET: u16 = 0x0005;
pub const USAGE_TEL_HOOK_SWITCH: u16 = 0x0020;
pub const USAGE_TEL_FLASH: u16 = 0x0021;
pub const USAGE_TEL_REDIAL: u16 = 0x0024;
pub const USAGE_TEL_PHONE_MUTE: u16 = 0x002F;

pub const USAGE_LED_MUTE: u16 = 0x0009;
pub const USAGE_LED_OFF_HOOK: u16 = 0x0017;
pub const USAGE_LED_RING: u16 = 0x0018;
pub const USAGE_LED_HOLD: u16 = 0x0020;
pub const USAGE_LED_MICROPHONE: u16 = 0x0021;

/// Physical headset/speakerphone button state decoded from an Input report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelephonyInputState {
    pub hook_switch: Option<bool>,
    pub phone_mute: Option<bool>,
    pub flash: Option<bool>,
    pub redial: Option<bool>,
}

/// Desired headset/speakerphone LED indicator state for Output reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelephonyLedState {
    pub mute: bool,
    pub off_hook: bool,
    pub ring: bool,
    pub hold: bool,
}

/// One Output report carrying one or more USB-IF LED (`0x08`) telephony indicators.
#[derive(Debug, Clone)]
struct TelephonyLedReport {
    report_id: u8,
    wire_len: usize,
    led_mute: Option<BitField>,
    led_mic: Option<BitField>,
    led_off_hook: Option<BitField>,
    led_ring: Option<BitField>,
    led_hold: Option<BitField>,
}

impl TelephonyLedReport {
    fn encode(&self, state: TelephonyLedState) -> Vec<u8> {
        let mut buf = vec![0u8; self.wire_len];
        if self.report_id != 0 {
            buf[0] = self.report_id;
        }
        if let Some(f) = self.led_mute {
            let _ = f.write_u32(&mut buf, u32::from(state.mute));
        }
        if let Some(f) = self.led_mic {
            let _ = f.write_u32(&mut buf, u32::from(state.mute));
        }
        if let Some(f) = self.led_off_hook {
            let _ = f.write_u32(&mut buf, u32::from(state.off_hook));
        }
        if let Some(f) = self.led_ring {
            let _ = f.write_u32(&mut buf, u32::from(state.ring));
        }
        if let Some(f) = self.led_hold {
            let _ = f.write_u32(&mut buf, u32::from(state.hold));
        }
        buf
    }

    fn encode_hid(&self, state: TelephonyLedState) -> Vec<u8> {
        let raw = self.encode(state);
        if self.report_id == 0 {
            crate::transport::hid_schema::frame_hid_write(0, &raw, raw.len() + 1, true)
        } else {
            raw
        }
    }
}

/// Pre-resolved USB-IF Telephony (`0x0B`) + LED (`0x08`) controller (zero allocations on decode).
#[derive(Debug, Clone)]
pub struct HidTelephonyController {
    hook_switch: Option<BitField>,
    phone_mute: Option<BitField>,
    flash: Option<BitField>,
    redial: Option<BitField>,
    led_reports: Vec<TelephonyLedReport>,
}

impl HidTelephonyController {
    /// Discover a USB HID Telephony headset/speakerphone from any [`CompiledReportMap`].
    #[must_use]
    pub fn discover(map: &CompiledReportMap) -> Option<Self> {
        let find_in = |usage: u16| -> Option<BitField> {
            for (&(kind, _), fields) in &map.fields {
                if kind != ReportKind::Input {
                    continue;
                }
                if let Some(&f) = fields
                    .iter()
                    .find(|f| !f.constant && f.usage_page == PAGE_TELEPHONY && f.usage == usage)
                {
                    return Some(f);
                }
            }
            None
        };

        let hook_switch = find_in(USAGE_TEL_HOOK_SWITCH);
        let phone_mute = find_in(USAGE_TEL_PHONE_MUTE);
        let flash = find_in(USAGE_TEL_FLASH);
        let redial = find_in(USAGE_TEL_REDIAL);

        let mut led_reports = Vec::new();
        for (&(kind, rid), fields) in &map.fields {
            if kind != ReportKind::Output {
                continue;
            }
            let Some(wlen) = map.wire_report_len(ReportKind::Output, rid) else {
                continue;
            };
            if wlen == 0 {
                continue;
            }
            let mut led_mute = None;
            let mut led_mic = None;
            let mut led_off_hook = None;
            let mut led_ring = None;
            let mut led_hold = None;
            for &f in fields {
                if f.constant || f.usage_page != PAGE_LED {
                    continue;
                }
                match f.usage {
                    USAGE_LED_MUTE => led_mute = Some(f),
                    USAGE_LED_MICROPHONE => led_mic = Some(f),
                    USAGE_LED_OFF_HOOK => led_off_hook = Some(f),
                    USAGE_LED_RING => led_ring = Some(f),
                    USAGE_LED_HOLD => led_hold = Some(f),
                    _ => {}
                }
            }
            if led_mute.is_some()
                || led_mic.is_some()
                || led_off_hook.is_some()
                || led_ring.is_some()
                || led_hold.is_some()
            {
                led_reports.push(TelephonyLedReport {
                    report_id: rid,
                    wire_len: wlen,
                    led_mute,
                    led_mic,
                    led_off_hook,
                    led_ring,
                    led_hold,
                });
            }
        }

        if hook_switch.is_none()
            && phone_mute.is_none()
            && flash.is_none()
            && redial.is_none()
            && led_reports.is_empty()
        {
            return None;
        }

        Some(Self {
            hook_switch,
            phone_mute,
            flash,
            redial,
            led_reports,
        })
    }

    /// Decode an Input report into [`TelephonyInputState`] (zero heap allocations).
    #[must_use]
    pub fn decode_input(&self, report: &[u8]) -> TelephonyInputState {
        let bit = |opt: Option<BitField>| {
            let f = opt?;
            if f.report_id != 0 && report.first().copied() != Some(f.report_id) {
                return None;
            }
            Some(f.extract_u32(report)? != 0)
        };
        TelephonyInputState {
            hook_switch: bit(self.hook_switch),
            phone_mute: bit(self.phone_mute),
            flash: bit(self.flash),
            redial: bit(self.redial),
        }
    }

    /// Encode the first matching [`TelephonyLedState`] Output report (driving both `0x08/0x09`
    /// Mute and `0x08/0x21` Microphone LEDs when present, covering both HUT 1.6 and
    /// Teams-certified headsets). For headsets that split LEDs across multiple report IDs, prefer
    /// [`Self::encode_led_reports`].
    #[must_use]
    pub fn encode_leds(&self, state: TelephonyLedState) -> Option<Vec<u8>> {
        self.led_reports.first().map(|r| r.encode(state))
    }

    /// Encode the first matching [`TelephonyLedState`] Output report framed for Windows/Linux HID
    /// writes (prepending `0x00` for unnumbered `rid == 0` reports).
    #[must_use]
    pub fn encode_leds_hid(&self, state: TelephonyLedState) -> Option<Vec<u8>> {
        self.led_reports.first().map(|r| r.encode_hid(state))
    }

    /// Encode one Output report per distinct LED Report ID (covers both single-report headsets and
    /// devices such as `0x1532:0x0529` that split Mute/Off-Hook/Ring/Mic across separate IDs).
    #[must_use]
    pub fn encode_led_reports(&self, state: TelephonyLedState) -> Vec<Vec<u8>> {
        self.led_reports.iter().map(|r| r.encode(state)).collect()
    }

    /// Encode one Output report per distinct LED Report ID framed for Windows/Linux HID writes.
    #[must_use]
    pub fn encode_led_reports_hid(&self, state: TelephonyLedState) -> Vec<Vec<u8>> {
        self.led_reports.iter().map(|r| r.encode_hid(state)).collect()
    }

    /// True if at least one telephony input control was discovered.
    #[must_use]
    pub fn has_input(&self) -> bool {
        self.hook_switch.is_some()
            || self.phone_mute.is_some()
            || self.flash.is_some()
            || self.redial.is_some()
    }

    /// True if at least one telephony LED output report was discovered.
    #[must_use]
    pub fn has_leds(&self) -> bool {
        !self.led_reports.is_empty()
    }
}


/// Live [`CapabilityBackend`] wrapping a USB-IF HID Telephony headset/speakerphone transport.
pub struct HidTelephonyBackend {
    pub name: Option<String>,
    pub vid: Option<u16>,
    pub controller: HidTelephonyController,
    transport: Box<dyn Transport>,
}

impl HidTelephonyBackend {
    #[must_use]
    pub fn new(
        name: Option<String>,
        controller: HidTelephonyController,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self { name, vid: None, controller, transport }
    }

    #[must_use]
    pub fn with_vid(mut self, vid: u16) -> Self {
        self.vid = Some(vid);
        self
    }

    pub fn write_leds(&self, state: TelephonyLedState) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, self.vid)?;
        let pkts = if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            self.controller.encode_led_reports_hid(state)
        } else {
            self.controller.encode_led_reports(state)
        };
        for pkt in pkts {
            self.transport.write_output(&pkt)?;
        }
        Ok(())
    }

    /// Read and decode one live HID Telephony input report (hook-switch, mute, flash, redial).
    pub fn read_input(&self, timeout_ms: u32) -> anyhow::Result<Option<TelephonyInputState>> {
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(self.controller.decode_input(&buf[..n])))
    }
}

impl CapabilityBackend for HidTelephonyBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = Vec::new();
        if self.controller.has_input() {
            capabilities.push("telephony-input");
        }
        if self.controller.has_leds() {
            capabilities.push("telephony-leds");
        }
        HardwareDescriptor {
            dialect: "hid-telephony",
            name: self.name.clone(),
            capabilities,
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_telephony_discovers_decodes_buttons_and_encodes_leds() {
        let desc: &[u8] = &[
            0x05, 0x0B, // Usage Page (Telephony)
            0x09, 0x05, // Usage (Headset)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x02, // Report ID 2
            0x09, 0x20, // Hook Switch
            0x09, 0x2F, // Phone Mute
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02,
            0x75, 0x06, 0x95, 0x01, 0x81, 0x03, // padding
            0x05, 0x08, // Usage Page (LED)
            0x09, 0x17, // Off-Hook LED
            0x09, 0x09, // Mute LED
            0x09, 0x18, // Ring LED
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x91, 0x02,
            0x75, 0x05, 0x95, 0x01, 0x91, 0x03, // padding
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(desc);
        let ctl = HidTelephonyController::discover(&map).expect("telephony");
        let st = ctl.decode_input(&[0x02, 0b0000_0011]);
        assert_eq!(st.hook_switch, Some(true));
        assert_eq!(st.phone_mute, Some(true));

        let leds = ctl
            .encode_leds(TelephonyLedState {
                mute: true,
                off_hook: true,
                ring: false,
                hold: false,
            })
            .expect("leds");
        assert_eq!(leds, vec![0x02, 0b0000_0011]);
        assert_eq!(ctl.encode_led_reports(TelephonyLedState { mute: true, off_hook: true, ring: false, hold: false }), vec![vec![0x02, 0b0000_0011]]);
    }

    #[test]
    fn hid_telephony_encodes_split_led_report_ids_like_0529() {
        use crate::transport::hid_schema::{PreparsedField, PreparsedLinkNode};
        let links = [PreparsedLinkNode {
            usage_page: PAGE_TELEPHONY,
            usage: USAGE_TEL_HEADSET,
            parent: 0,
            collection_type: 0x01,
            is_alias: false,
        }];
        let field = |kind, report_id, usage_page, usage, bit_offset| PreparsedField {
            kind,
            report_id,
            usage_page,
            usage,
            bit_offset,
            bit_size: 1,
            logical_min: 0,
            logical_max: 1,
            physical_min: 0,
            physical_max: 0,
            unit_exponent: 0,
            unit: 0,
            bit_field: 0x22,
            link_collection: 0,
        };
        let map = CompiledReportMap::from_preparsed_records(
            &links,
            &[
                field(ReportKind::Input, 10, PAGE_TELEPHONY, USAGE_TEL_PHONE_MUTE, 0),
                field(ReportKind::Input, 10, PAGE_TELEPHONY, USAGE_TEL_HOOK_SWITCH, 1),
                field(ReportKind::Input, 10, PAGE_TELEPHONY, USAGE_TEL_FLASH, 2),
                field(ReportKind::Output, 9, PAGE_LED, USAGE_LED_MUTE, 0),
                field(ReportKind::Output, 23, PAGE_LED, USAGE_LED_OFF_HOOK, 0),
                field(ReportKind::Output, 26, PAGE_LED, USAGE_LED_RING, 0),
                field(ReportKind::Output, 33, PAGE_LED, USAGE_LED_MICROPHONE, 0),
            ],
        );
        let ctl = HidTelephonyController::discover(&map).expect("split telephony");
        assert!(ctl.has_input() && ctl.has_leds());
        let reports = ctl.encode_led_reports(TelephonyLedState {
            mute: true,
            off_hook: false,
            ring: true,
            hold: false,
        });
        assert_eq!(reports, vec![vec![9, 1], vec![23, 0], vec![26, 1], vec![33, 1]]);
        let st = ctl.decode_input(&[10, 0b0000_0101]);
        assert_eq!(st.phone_mute, Some(true));
        assert_eq!(st.hook_switch, Some(false));
        assert_eq!(st.flash, Some(true));
    }
}
