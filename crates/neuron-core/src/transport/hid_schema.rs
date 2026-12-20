// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Self-describing USB HID Report Descriptor compiler & bit-level report decoder.
//!
//! Every USB and Bluetooth HID peripheral already broadcasts its exact bit-level wire schema in
//! its HID Report Descriptor (USB HID 1.11 §6.2.2). Compiling that descriptor into a
//! [`CompiledReportMap`] lets Neuron decode arbitrary mice, keyboards, gamepads, dials, pedals,
//! macro pads, and analog controllers directly from raw report bytes — with **zero** hardcoded
//! PID tables or per-device layout files — while also fingerprinting vendor-defined (`>= 0xFF00`)
//! bidirectional command pipes automatically.

use std::collections::BTreeMap;

/// Hard bounds against crafted/hostile descriptors.
const MAX_GLOBAL_STACK: usize = 64;
const MAX_FIELDS_PER_REPORT: usize = 512;
const MAX_USAGES_PER_ITEM: usize = 512;

/// Report direction / kind in USB HID 1.11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportKind {
    Input,
    Output,
    Feature,
}

/// One compiled bit-level field inside a HID report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitField {
    pub report_id: u8,
    pub kind: ReportKind,
    pub usage_page: u16,
    pub usage: u16,
    /// Bit offset from the start of the report payload (after the Report ID byte when `report_id != 0`).
    pub bit_offset: u32,
    /// Field width in bits (`1..=32`).
    pub bit_size: u8,
    pub logical_min: i32,
    pub logical_max: i32,
    /// `true` if the HID item flag bit 2 (`Relative`) is set (e.g., mouse X/Y/wheel deltas).
    pub relative: bool,
    /// `true` if `logical_min < 0` (two's-complement sign extension required on decode).
    pub signed: bool,
    /// `true` if the HID item flag bit 1 (`Variable`) is set (`false` = `Array`, e.g. boot keycodes).
    pub variable: bool,
}

impl BitField {
    /// Extract the raw signed or unsigned value for this field from `report` bytes.
    ///
    /// When `self.report_id != 0`, `report[0]` must equal `self.report_id` and payload bits start
    /// at byte 1; when `self.report_id == 0`, payload bits start at byte 0.
    #[must_use]
    pub fn extract(&self, report: &[u8]) -> Option<i32> {
        let payload = if self.report_id != 0 {
            if *report.first()? != self.report_id {
                return None;
            }
            &report[1..]
        } else {
            report
        };
        let raw = extract_bits_le(payload, self.bit_offset as usize, self.bit_size)?;
        if self.signed && self.bit_size > 0 && self.bit_size < 32 {
            let sign_bit = 1u32 << (self.bit_size - 1);
            if raw & sign_bit != 0 {
                let mask = !((1u32 << self.bit_size) - 1);
                return Some((raw | mask) as i32);
            }
        }
        Some(raw as i32)
    }

    /// Extract and normalize a value into `[-1.0, 1.0]` (for signed/bipolar axes) or `[0.0, 1.0]`
    /// (for unsigned/button fields).
    #[must_use]
    pub fn normalize(&self, value: i32) -> f32 {
        if self.relative {
            return value as f32;
        }
        if self.bit_size == 1 {
            return if value != 0 { 1.0 } else { 0.0 };
        }
        if self.logical_max <= self.logical_min {
            return 0.0;
        }
        let clamped = value.clamp(self.logical_min, self.logical_max);
        let span = f64::from(self.logical_max) - f64::from(self.logical_min);
        let frac = (f64::from(clamped) - f64::from(self.logical_min)) / span;
        if self.logical_min < 0 {
            // Signed range (e.g. -127..=127) → [-1.0, 1.0]
            (frac * 2.0 - 1.0) as f32
        } else {
            // Unsigned range (e.g. 0..=4095) → [0.0, 1.0]
            frac as f32
        }
    }
}

/// Decoded live field emitted by [`CompiledReportMap::decode_input`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodedField {
    pub usage_page: u16,
    pub usage: u16,
    pub value: i32,
    pub normalized: f32,
    pub relative: bool,
}

/// Fingerprint of a vendor-defined (`usage_page >= 0xFF00`) command pipe discovered in the descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPipeFingerprint {
    pub usage_page: u16,
    pub report_id: u8,
    pub input_bytes: u16,
    pub output_bytes: u16,
    pub feature_bytes: u16,
}

impl VendorPipeFingerprint {
    /// True if this pipe supports bidirectional command/reply traffic (either Input+Output or Feature).
    #[must_use]
    pub fn is_bidirectional(&self) -> bool {
        (self.input_bytes > 0 && self.output_bytes > 0) || self.feature_bytes > 0
    }
}

/// Compiled bit-exact schema for every report in a USB/BT HID Report Descriptor.
#[derive(Debug, Clone, Default)]
pub struct CompiledReportMap {
    /// Input variable/array fields indexed by `report_id` (`0` = unnumbered report).
    pub input_fields: BTreeMap<u8, Vec<BitField>>,
    /// Byte lengths (payload bytes excluding Report ID) per `(ReportKind, report_id)`.
    pub report_bytes: BTreeMap<(ReportKind, u8), u16>,
    /// Discovered vendor-defined (`>= 0xFF00`) pipes for automatic protocol fingerprinting.
    pub vendor_pipes: Vec<VendorPipeFingerprint>,
    /// True if the descriptor uses numbered reports (`Report ID != 0`).
    pub uses_report_ids: bool,
}

impl CompiledReportMap {
    /// Compile any raw USB HID Report Descriptor byte slice into a bit-exact report map.
    /// Malformed or truncated descriptors degrade cleanly and never panic.
    #[must_use]
    pub fn from_descriptor(desc: &[u8]) -> Self {
        #[derive(Clone, Copy, Default)]
        struct Globals {
            usage_page: u16,
            logical_min: i32,
            logical_max: i32,
            report_size: u32,
            report_id: u8,
            report_count: u32,
        }

        let mut map = Self::default();
        let mut g = Globals::default();
        let mut stack: Vec<Globals> = Vec::new();
        let mut usages: Vec<(u16, u16)> = Vec::new();
        let mut usage_min: Option<(u16, u16)> = None;
        let mut bit_cursors: BTreeMap<(ReportKind, u8), u32> = BTreeMap::new();
        let mut vendor_sizes: BTreeMap<(u16, u8), (u16, u16, u16)> = BTreeMap::new();

        let mut i = 0usize;
        while i < desc.len() {
            let prefix = desc[i];
            if prefix == 0xFE {
                // Long item (USB HID 1.11 §6.2.2.3): [0xFE, bDataSize, bLongItemTag, data...]
                if i + 2 >= desc.len() {
                    break;
                }
                let data_len = usize::from(desc[i + 1]);
                let Some(next) = i.checked_add(3).and_then(|v| v.checked_add(data_len)) else {
                    break;
                };
                if next > desc.len() {
                    break;
                }
                i = next;
                continue;
            }

            let size_code = prefix & 0x03;
            let data_len: usize = match size_code {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => 4,
            };
            let b_type = (prefix >> 2) & 0x03;
            let b_tag = (prefix >> 4) & 0x0F;
            let Some(data_end) = i.checked_add(1).and_then(|v| v.checked_add(data_len)) else {
                break;
            };
            if data_end > desc.len() {
                break;
            }
            let data = &desc[i + 1..data_end];
            let uval = decode_le_u32(data);
            let sval = decode_le_i32(data);

            match b_type {
                // Global items
                1 => match b_tag {
                    0x0 => g.usage_page = uval as u16,
                    0x1 => g.logical_min = sval,
                    0x2 => g.logical_max = sval,
                    0x7 => g.report_size = uval,
                    0x8 => {
                        if data_len <= 1 && uval != 0 {
                            g.report_id = uval as u8;
                            map.uses_report_ids = true;
                        }
                    }
                    0x9 => g.report_count = uval,
                    0xA => {
                        if stack.len() < MAX_GLOBAL_STACK {
                            stack.push(g);
                        }
                    }
                    0xB => {
                        if let Some(prev) = stack.pop() {
                            g = prev;
                        }
                    }
                    _ => {}
                },
                // Local items
                2 => match b_tag {
                    0x0 => {
                        if usages.len() < MAX_USAGES_PER_ITEM {
                            usages.push(resolve_usage(g.usage_page, data_len, uval));
                        }
                    }
                    0x1 => usage_min = Some(resolve_usage(g.usage_page, data_len, uval)),
                    0x2 => {
                        if let Some((page, lo)) = usage_min.take() {
                            let (hi_page, hi) = resolve_usage(g.usage_page, data_len, uval);
                            if hi_page == page && hi >= lo {
                                let room = MAX_USAGES_PER_ITEM.saturating_sub(usages.len());
                                usages.extend((lo..=hi).take(room).map(|u| (page, u)));
                            }
                        }
                    }
                    _ => {}
                },
                // Main items
                0 => {
                    let kind = match b_tag {
                        0x8 => Some(ReportKind::Input),
                        0x9 => Some(ReportKind::Output),
                        0xB => Some(ReportKind::Feature),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        let flags = uval;
                        let constant = (flags & 0x01) != 0;
                        let variable = (flags & 0x02) != 0;
                        let relative = (flags & 0x04) != 0;
                        let cursor = bit_cursors.entry((kind, g.report_id)).or_insert(0);
                        let total_bits = g.report_size.saturating_mul(g.report_count);

                        if kind == ReportKind::Input
                            && !constant
                            && g.report_size >= 1
                            && g.report_size <= 32
                        {
                            let list = map.input_fields.entry(g.report_id).or_default();
                            let count = g.report_count.min(MAX_FIELDS_PER_REPORT as u32);
                            for slot in 0..count {
                                if list.len() >= MAX_FIELDS_PER_REPORT {
                                    break;
                                }
                                let (page, usage) = usages
                                    .get(slot as usize)
                                    .or_else(|| usages.last())
                                    .copied()
                                    .unwrap_or((g.usage_page, 0));
                                let bit_offset = cursor.saturating_add(slot.saturating_mul(g.report_size));
                                list.push(BitField {
                                    report_id: g.report_id,
                                    kind,
                                    usage_page: page,
                                    usage,
                                    bit_offset,
                                    bit_size: g.report_size as u8,
                                    logical_min: g.logical_min,
                                    logical_max: g.logical_max,
                                    relative,
                                    signed: g.logical_min < 0,
                                    variable,
                                });
                            }
                        }

                        *cursor = cursor.saturating_add(total_bits);
                        let bytes = (*cursor).div_ceil(8).min(u32::from(u16::MAX)) as u16;
                        map.report_bytes.insert((kind, g.report_id), bytes);

                        if g.usage_page >= 0xFF00 {
                            let entry = vendor_sizes.entry((g.usage_page, g.report_id)).or_insert((0, 0, 0));
                            match kind {
                                ReportKind::Input => entry.0 = entry.0.max(bytes),
                                ReportKind::Output => entry.1 = entry.1.max(bytes),
                                ReportKind::Feature => entry.2 = entry.2.max(bytes),
                            }
                        }
                    }
                    usages.clear();
                    usage_min = None;
                }
                _ => {}
            }

            i = data_end;
        }

        map.vendor_pipes = vendor_sizes
            .into_iter()
            .map(|((usage_page, report_id), (input_bytes, output_bytes, feature_bytes))| {
                VendorPipeFingerprint {
                    usage_page,
                    report_id,
                    input_bytes,
                    output_bytes,
                    feature_bytes,
                }
            })
            .collect();

        map
    }

    /// Decode one raw HID input report directly into typed [`DecodedField`]s using the compiled
    /// bit-level schema.
    #[must_use]
    pub fn decode_input(&self, report: &[u8]) -> Vec<DecodedField> {
        let report_id = if self.uses_report_ids {
            match report.first() {
                Some(&id) => id,
                None => return Vec::new(),
            }
        } else {
            0
        };
        let Some(fields) = self.input_fields.get(&report_id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(fields.len());
        for f in fields {
            if let Some(value) = f.extract(report) {
                out.push(DecodedField {
                    usage_page: f.usage_page,
                    usage: f.usage,
                    value,
                    normalized: f.normalize(value),
                    relative: f.relative,
                });
            }
        }
        out
    }
}

fn resolve_usage(current_page: u16, data_len: usize, value: u32) -> (u16, u16) {
    if data_len == 4 {
        ((value >> 16) as u16, (value & 0xFFFF) as u16)
    } else {
        (current_page, value as u16)
    }
}

fn decode_le_u32(data: &[u8]) -> u32 {
    data.iter()
        .enumerate()
        .fold(0u32, |acc, (idx, &b)| acc | (u32::from(b) << (idx * 8)))
}

fn decode_le_i32(data: &[u8]) -> i32 {
    match data.len() {
        0 => 0,
        1 => i32::from(data[0] as i8),
        2 => i32::from(i16::from_le_bytes([data[0], data[1]])),
        4 => i32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        _ => decode_le_u32(data) as i32,
    }
}

/// Extract `len` (`1..=32`) little-endian bits starting at `bit_offset` from `bytes`.
fn extract_bits_le(bytes: &[u8], bit_offset: usize, len: u8) -> Option<u32> {
    if len == 0 || len > 32 {
        return None;
    }
    let end_bit = bit_offset.checked_add(usize::from(len))?;
    if end_bit.div_ceil(8) > bytes.len() {
        return None;
    }
    let mut out = 0u32;
    for i in 0..usize::from(len) {
        let b = bit_offset + i;
        let bit = (bytes[b / 8] >> (b % 8)) & 1;
        out |= u32::from(bit) << i;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_and_decodes_standard_hid_mouse_with_signed_relative_deltas() {
        // Standard 3-button + X/Y/Wheel mouse HID Report Descriptor (unnumbered)
        const MOUSE_DESC: &[u8] = &[
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x02, // Usage (Mouse)
            0xA1, 0x01, // Collection (Application)
            0x09, 0x01, //   Usage (Pointer)
            0xA1, 0x00, //   Collection (Physical)
            0x05, 0x09, //     Usage Page (Button)
            0x19, 0x01, //     Usage Minimum (1)
            0x29, 0x03, //     Usage Maximum (3)
            0x15, 0x00, //     Logical Minimum (0)
            0x25, 0x01, //     Logical Maximum (1)
            0x95, 0x03, //     Report Count (3)
            0x75, 0x01, //     Report Size (1)
            0x81, 0x02, //     Input (Data, Variable, Absolute)
            0x95, 0x01, //     Report Count (1)
            0x75, 0x05, //     Report Size (5)
            0x81, 0x03, //     Input (Constant) — 5-bit padding
            0x05, 0x01, //     Usage Page (Generic Desktop)
            0x09, 0x30, //     Usage (X)
            0x09, 0x31, //     Usage (Y)
            0x09, 0x38, //     Usage (Wheel)
            0x15, 0x81, //     Logical Minimum (-127)
            0x25, 0x7F, //     Logical Maximum (127)
            0x75, 0x08, //     Report Size (8)
            0x95, 0x03, //     Report Count (3)
            0x81, 0x06, //     Input (Data, Variable, Relative)
            0xC0, 0xC0, // End Collections
        ];

        let map = CompiledReportMap::from_descriptor(MOUSE_DESC);
        assert!(!map.uses_report_ids);
        assert_eq!(map.report_bytes.get(&(ReportKind::Input, 0)), Some(&4));

        // Button 1 + Button 3 pressed (0b101 = 5), dx = -5 (0xFB), dy = +12, wheel = -1 (0xFF)
        let decoded = map.decode_input(&[0b0000_0101, 0xFB, 0x0C, 0xFF]);
        assert_eq!(decoded.len(), 6);
        // Buttons
        assert_eq!((decoded[0].usage_page, decoded[0].usage, decoded[0].value), (0x09, 1, 1));
        assert_eq!((decoded[1].usage_page, decoded[1].usage, decoded[1].value), (0x09, 2, 0));
        assert_eq!((decoded[2].usage_page, decoded[2].usage, decoded[2].value), (0x09, 3, 1));
        // Signed relative axes
        assert_eq!((decoded[3].usage, decoded[3].value, decoded[3].relative), (0x30, -5, true));
        assert_eq!((decoded[4].usage, decoded[4].value, decoded[4].relative), (0x31, 12, true));
        assert_eq!((decoded[5].usage, decoded[5].value, decoded[5].relative), (0x38, -1, true));
    }

    #[test]
    fn compiles_numbered_gamepad_with_12bit_sticks_and_fingerprints_vendor_pipe() {
        // Numbered report ID 0x01 (8 buttons + two 12-bit sticks) + vendor pipe 0xFF60 ID 0x02 (32B I/O)
        const DESC: &[u8] = &[
            0x05, 0x01, // Generic Desktop
            0x09, 0x05, // Game Pad
            0xA1, 0x01,
            0x85, 0x01, // Report ID 1
            0x05, 0x09, // Buttons
            0x19, 0x01, 0x29, 0x08,
            0x15, 0x00, 0x25, 0x01,
            0x75, 0x01, 0x95, 0x08,
            0x81, 0x02,
            0x05, 0x01, // Generic Desktop
            0x09, 0x30, 0x09, 0x31, // X, Y
            0x15, 0x00, 0x26, 0xFF, 0x0F, // 0..=4095
            0x75, 0x0C, 0x95, 0x02, // 2 x 12-bit = 24 bits (3 bytes)
            0x81, 0x02,
            // Vendor bidirectional pipe (like VIA/QMK 0xFF60)
            0x06, 0x60, 0xFF, // Usage Page 0xFF60
            0x85, 0x02, // Report ID 2
            0x09, 0x61, 0x75, 0x08, 0x95, 0x20, 0x81, 0x02, // 32B Input
            0x09, 0x62, 0x75, 0x08, 0x95, 0x20, 0x91, 0x02, // 32B Output
            0xC0,
        ];

        let map = CompiledReportMap::from_descriptor(DESC);
        assert!(map.uses_report_ids);
        assert_eq!(map.vendor_pipes.len(), 1);
        assert_eq!(map.vendor_pipes[0].usage_page, 0xFF60);
        assert!(map.vendor_pipes[0].is_bidirectional());
        assert_eq!((map.vendor_pipes[0].input_bytes, map.vendor_pipes[0].output_bytes), (32, 32));

        // Report ID 1, buttons = 0x01, X = 4095 (0xFFF), Y = 0 (0x000) → bytes [0xFF, 0x0F, 0x00]
        let decoded = map.decode_input(&[0x01, 0x01, 0xFF, 0x0F, 0x00]);
        let x = decoded.iter().find(|f| f.usage_page == 0x01 && f.usage == 0x30).unwrap();
        let y = decoded.iter().find(|f| f.usage_page == 0x01 && f.usage == 0x31).unwrap();
        assert_eq!(x.value, 4095);
        assert!((x.normalized - 1.0).abs() < 1e-5);
        assert_eq!(y.value, 0);
        assert!((y.normalized - 0.0).abs() < 1e-5);
    }

    #[test]
    fn adversarial_descriptors_never_panic() {
        // PUSH bomb, truncated long item, huge report_count, 0-bit and 64-bit fields
        let cases: &[&[u8]] = &[
            &[0xA4; 256],
            &[0xFE, 0xFF, 0x01, 0x02],
            &[0x75, 0x40, 0x96, 0xFF, 0xFF, 0x81, 0x02],
            &[0x75, 0x00, 0x95, 0x08, 0x81, 0x02],
            &[0x05],
        ];
        for desc in cases {
            let map = CompiledReportMap::from_descriptor(desc);
            let _ = map.decode_input(&[0u8; 64]);
        }
    }
}
