// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Complete USB HID 1.11 Report Descriptor compiler, bit-level field decoder, and stateful
//! universal input delta tracker (`HidStateTracker`).
//!
//! Every USB and Bluetooth HID peripheral broadcasts its exact bit-level wire schema in its HID
//! Report Descriptor (USB HID 1.11 §6.2.2). Compiling that descriptor into a [`CompiledReportMap`]
//! covers Input, Output, and Feature reports (including HUTRR 84 LampArray logical collections and
//! read-only `Constant` Feature attributes with explicit usages), Physical Min/Max, Unit/Unit
//! Exponent, `Null State`, and `Delimiter` alternate sets — with zero hardcoded PIDs.

use std::collections::BTreeMap;

const MAX_GLOBAL_STACK: usize = 64;
const MAX_COLLECTION_DEPTH: usize = 32;
const MAX_FIELDS_PER_REPORT: usize = 512;
const MAX_TOTAL_FIELDS: usize = 4096;
const MAX_USAGES_PER_ITEM: usize = 512;

/// Report direction / kind in USB HID 1.11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportKind {
    Input,
    Output,
    Feature,
}

/// One compiled bit-level field inside a HID Input, Output, or Feature report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitField {
    pub report_id: u8,
    pub kind: ReportKind,
    pub usage_page: u16,
    pub usage: u16,
    /// Bit offset from start of report payload (after Report ID byte when `report_id != 0`).
    pub bit_offset: u32,
    /// Field width in bits (`1..=32`).
    pub bit_size: u8,
    pub logical_min: i64,
    pub logical_max: i64,
    pub physical_min: i64,
    pub physical_max: i64,
    /// Signed 4-bit Unit Exponent (`-8..=+7`, USB HID 1.11 §6.2.2.7).
    pub unit_exponent: i8,
    /// Raw nibble-packed USB HID 1.11 Unit descriptor.
    pub unit: u32,
    /// Main item flag bit 0 (`Constant`, `0x01`).
    pub constant: bool,
    /// Main item flag bit 1 (`Variable`, `0x02`; `false` = `Array`).
    pub variable: bool,
    /// Main item flag bit 2 (`Relative`, `0x04`).
    pub relative: bool,
    /// Main item flag bit 6 (`Null State`, `0x40`).
    pub null_state: bool,
    /// `true` if `logical_min < 0` (two's-complement sign extension required on signed decode).
    pub signed: bool,
    /// Enclosing collection type byte (`0x00` Physical, `0x01` Application, `0x02` Logical, ...).
    pub collection_type: u8,
    /// `(usage_page, usage)` of enclosing top-level Application collection, or `(0, 0)`.
    pub top_usage: (u16, u16),
    /// `(usage_page, usage)` of innermost enclosing collection (matches HUTRR 84 logical report usages).
    pub parent_usage: (u16, u16),
}

impl BitField {
    #[inline]
    fn payload<'a>(&self, report: &'a [u8]) -> Option<&'a [u8]> {
        if self.report_id != 0 {
            if *report.first()? != self.report_id {
                return None;
            }
            Some(&report[1..])
        } else {
            Some(report)
        }
    }

    #[inline]
    fn payload_mut<'a>(&self, report: &'a mut [u8]) -> Option<&'a mut [u8]> {
        if self.report_id != 0 {
            if *report.first()? != self.report_id {
                return None;
            }
            Some(&mut report[1..])
        } else {
            Some(report)
        }
    }

    /// Pack an unsigned little-endian value (`1..=32` bits) into `report` at this field's bit offset.
    /// Returns `false` if the report buffer is too short, the Report ID does not match, or `bit_size` is invalid.
    #[must_use]
    pub fn write_u32(&self, report: &mut [u8], value: u32) -> bool {
        let Some(payload) = self.payload_mut(report) else {
            return false;
        };
        write_bits_le(payload, self.bit_offset as usize, self.bit_size, value)
    }

    /// Pack a signed or unsigned `i32` value into `report` using two's-complement bit representation.
    #[must_use]
    pub fn write_i32(&self, report: &mut [u8], value: i32) -> bool {
        self.write_u32(report, value as u32)
    }

    /// Clamp `value` to `[logical_min, logical_max]` (when valid) and pack into `report`.
    #[must_use]
    pub fn write_clamped(&self, report: &mut [u8], value: i64) -> bool {
        let v = if self.logical_max >= self.logical_min {
            value.clamp(self.logical_min, self.logical_max)
        } else {
            value
        };
        self.write_u32(report, v as u32)
    }

    /// Extract raw unsigned little-endian bits (`1..=32`) with no sign extension.
    /// Use this for unsigned 32-bit fields (e.g. vendor `LampArrayKind` / `LampPurposes`) that
    /// may exceed `i32::MAX`.
    #[must_use]
    pub fn extract_u32(&self, report: &[u8]) -> Option<u32> {
        let payload = self.payload(report)?;
        extract_bits_le(payload, self.bit_offset as usize, self.bit_size)
    }

    #[inline]
    fn sign_extend(&self, raw: u32) -> i32 {
        if self.signed && self.bit_size > 0 && self.bit_size <= 32 {
            let shift = 32 - u32::from(self.bit_size);
            ((raw << shift) as i32) >> shift
        } else {
            raw as i32
        }
    }

    #[inline]
    fn extract_from_payload(&self, payload: &[u8]) -> Option<i32> {
        let raw = extract_bits_le(payload, self.bit_offset as usize, self.bit_size)?;
        Some(self.sign_extend(raw))
    }

    /// Extract the signed or unsigned value for this field from `report` bytes.
    #[must_use]
    pub fn extract(&self, report: &[u8]) -> Option<i32> {
        let raw = self.extract_u32(report)?;
        Some(self.sign_extend(raw))
    }

    /// True if `self.null_state` is set and `value` falls outside `[logical_min, logical_max]`.
    #[must_use]
    pub fn is_null(&self, value: i32) -> bool {
        if !self.null_state || self.logical_max < self.logical_min {
            return false;
        }
        let v = if self.signed { i64::from(value) } else { i64::from(value as u32) };
        v < self.logical_min || v > self.logical_max
    }

    /// True if this field is a Generic Desktop Hat Switch (`page = 0x01, usage = 0x39`).
    #[must_use]
    pub fn is_hat_switch(&self) -> bool {
        self.usage_page == 0x01 && self.usage == 0x39
    }

    /// Normalize a value into `[-1.0, 1.0]` (signed bipolar) or `[0.0, 1.0]` (unsigned/button).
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
        let v = if self.signed { i64::from(value) } else { i64::from(value as u32) };
        let clamped = v.clamp(self.logical_min, self.logical_max);
        let span = (self.logical_max as f64) - (self.logical_min as f64);
        if !span.is_finite() || span <= 0.0 {
            return 0.0;
        }
        let frac = (((clamped as f64) - (self.logical_min as f64)) / span).clamp(0.0, 1.0);
        if self.logical_min < 0 {
            (frac * 2.0 - 1.0) as f32
        } else {
            frac as f32
        }
    }

    /// Convert a logical report value into physical units per USB HID 1.11 §6.2.2.7:
    /// `physical = (physical_min + (v - logical_min) * (physical_max - physical_min) / (logical_max - logical_min)) * 10^unit_exponent`.
    /// Returns `None` if `physical_min == physical_max` or `logical_max <= logical_min`.
    #[must_use]
    pub fn to_physical(&self, value: i32) -> Option<f64> {
        if self.physical_min == self.physical_max || self.logical_max <= self.logical_min {
            return None;
        }
        let v = if self.signed { i64::from(value) } else { i64::from(value as u32) };
        let l_span = (self.logical_max as f64) - (self.logical_min as f64);
        let p_span = (self.physical_max as f64) - (self.physical_min as f64);
        if !l_span.is_finite() || l_span <= 0.0 || !p_span.is_finite() {
            return None;
        }
        let delta = (v as f64) - (self.logical_min as f64);
        let base = (self.physical_min as f64) + delta * (p_span / l_span);
        let scaled = base * 10.0_f64.powi(i32::from(self.unit_exponent));
        scaled.is_finite().then_some(scaled)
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
    #[must_use]
    pub fn is_bidirectional(&self) -> bool {
        (self.input_bytes > 0 && self.output_bytes > 0) || self.feature_bytes > 0
    }
}

/// Provenance of a [`CompiledReportMap`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReportMapOrigin {
    /// Compiled from raw USB HID 1.11 report descriptor bytes.
    #[default]
    RawDescriptor,
    /// Synthesized from Windows userspace `HidP_*` preparsed caps/data.
    WindowsHidParser,
}

/// Compiled bit-exact schema for every Input, Output, and Feature report in a HID Report Descriptor.
#[derive(Debug, Clone, Default)]
pub struct CompiledReportMap {
    /// All compiled fields (Input, Output, Feature) keyed by `(ReportKind, report_id)`.
    pub fields: BTreeMap<(ReportKind, u8), Vec<BitField>>,
    /// Byte lengths (payload bytes excluding Report ID) per `(ReportKind, report_id)`.
    pub report_bytes: BTreeMap<(ReportKind, u8), u16>,
    /// Discovered vendor-defined (`>= 0xFF00`) pipes for automatic protocol fingerprinting.
    pub vendor_pipes: Vec<VendorPipeFingerprint>,
    /// True if the descriptor uses numbered reports (`Report ID != 0`).
    pub uses_report_ids: bool,
    /// Cached per-`ReportKind` flag (`[Input, Output, Feature]`) set when any report of that kind
    /// uses a non-zero Report ID.
    kind_uses_ids: [bool; 3],
    /// Whether this map came from raw descriptor bytes or Windows `HidP_*` synthesis.
    pub origin: ReportMapOrigin,
}

impl CompiledReportMap {
    /// Compile any raw USB HID 1.11 Report Descriptor byte slice into a bit-exact report map.
    /// Malformed or truncated descriptors degrade cleanly and never panic.
    #[must_use]
    pub fn from_descriptor(desc: &[u8]) -> Self {
        #[derive(Clone, Copy, Default)]
        struct Globals {
            usage_page: u16,
            logical_min: i64,
            logical_max_u: u32,
            logical_max_s: i32,
            physical_min: i64,
            physical_max_u: u32,
            physical_max_s: i32,
            unit_exponent: i8,
            unit: u32,
            report_size: u32,
            report_id: u8,
            report_count: u32,
        }

        #[derive(Clone, Copy)]
        struct CollectionFrame {
            collection_type: u8,
            usage: (u16, u16),
            top_usage: (u16, u16),
        }

        let mut map = Self {
            origin: ReportMapOrigin::RawDescriptor,
            ..Self::default()
        };
        let mut g = Globals::default();
        let mut stack: Vec<Globals> = Vec::new();
        let mut col_stack: Vec<CollectionFrame> = Vec::new();
        let mut overflow_col_depth: usize = 0;
        let mut usages: Vec<(u16, u16)> = Vec::new();
        let mut usage_min: Option<(u16, u16)> = None;
        let mut in_delimiter = false;
        let mut delimiter_consumed = false;
        let mut bit_cursors: BTreeMap<(ReportKind, u8), u32> = BTreeMap::new();
        let mut total_fields: usize = 0;
        let mut overflow_global_depth: usize = 0;
        let mut vendor_sizes: BTreeMap<(u16, u8), (u16, u16, u16)> = BTreeMap::new();

        let mut i = 0usize;
        while i < desc.len() {
            let prefix = desc[i];
            if prefix == 0xFE {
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

            let data_len: usize = match prefix & 0x03 {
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
                // Global items (Linux drivers/hid/hid-core.c rule: when min >= 0, max is unsigned)
                1 => match b_tag {
                    0x0 => g.usage_page = uval as u16,
                    0x1 => g.logical_min = i64::from(sval),
                    0x2 => {
                        g.logical_max_u = uval;
                        g.logical_max_s = sval;
                    }
                    0x3 => g.physical_min = i64::from(sval),
                    0x4 => {
                        g.physical_max_u = uval;
                        g.physical_max_s = sval;
                    }
                    0x5 => g.unit_exponent = decode_unit_exponent(uval),
                    0x6 => g.unit = uval,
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
                        } else {
                            overflow_global_depth += 1;
                        }
                    }
                    0xB => {
                        if overflow_global_depth > 0 {
                            overflow_global_depth -= 1;
                        } else if let Some(prev) = stack.pop() {
                            g = prev;
                        }
                    }
                    _ => {}
                },
                // Local items
                2 => match b_tag {
                    0xA => {
                        // Delimiter (USB HID 1.11 §6.2.2.8): 1 = open set, 0 = close set
                        if uval == 1 {
                            in_delimiter = true;
                            delimiter_consumed = false;
                        } else {
                            in_delimiter = false;
                            delimiter_consumed = false;
                        }
                    }
                    0x0 if !(in_delimiter && delimiter_consumed) => {
                        if usages.len() < MAX_USAGES_PER_ITEM {
                            usages.push(resolve_usage(g.usage_page, data_len, uval));
                        }
                        if in_delimiter {
                            delimiter_consumed = true;
                        }
                    }
                    0x1 if !(in_delimiter && delimiter_consumed) => {
                        usage_min = Some(resolve_usage(g.usage_page, data_len, uval));
                    }
                    0x2 if !(in_delimiter && delimiter_consumed) => {
                        if let Some((page, lo)) = usage_min.take() {
                            let (hi_page, hi) = resolve_usage(g.usage_page, data_len, uval);
                            if hi_page == page && hi >= lo {
                                let room = MAX_USAGES_PER_ITEM.saturating_sub(usages.len());
                                usages.extend((lo..=hi).take(room).map(|u| (page, u)));
                                if in_delimiter {
                                    delimiter_consumed = true;
                                }
                            }
                        }
                    }
                    _ => {}
                },
                // Main items
                0 => {
                    match b_tag {
                        0xA => {
                            // Collection
                            let collection_type = data.first().copied().unwrap_or(0);
                            let usage = usages.first().copied().unwrap_or((g.usage_page, 0));
                            let top_usage = match col_stack.last() {
                                Some(parent) if parent.top_usage != (0, 0) => parent.top_usage,
                                _ if collection_type == 0x01 => usage,
                                _ => (0, 0),
                            };
                            if col_stack.len() < MAX_COLLECTION_DEPTH {
                                col_stack.push(CollectionFrame {
                                    collection_type,
                                    usage,
                                    top_usage,
                                });
                            } else {
                                overflow_col_depth = overflow_col_depth.saturating_add(1);
                            }
                        }
                        0xC => {
                            // End Collection
                            if overflow_col_depth > 0 {
                                overflow_col_depth -= 1;
                            } else {
                                col_stack.pop();
                            }
                        }
                        0x8 | 0x9 | 0xB => {
                            let kind = match b_tag {
                                0x8 => ReportKind::Input,
                                0x9 => ReportKind::Output,
                                _ => ReportKind::Feature,
                            };
                            let constant = (uval & 0x01) != 0;
                            let variable = (uval & 0x02) != 0;
                            let relative = (uval & 0x04) != 0;
                            let null_state = (uval & 0x40) != 0;
                            let cursor = bit_cursors.entry((kind, g.report_id)).or_insert(0);
                            let total_bits = g.report_size.saturating_mul(g.report_count);

                            // Keep read-only Constant Feature fields that carry an explicit Usage
                            // (per HUTRR 84 §4 LampArrayAttributesReport `0xB1 0x03`).
                            let keep_const_feature =
                                kind == ReportKind::Feature && constant && !usages.is_empty();
                            if g.report_size >= 1
                                && g.report_size <= 32
                                && (!constant || keep_const_feature)
                            {
                                let (collection_type, parent_usage, top_usage) =
                                    match col_stack.last() {
                                        Some(f) => (f.collection_type, f.usage, f.top_usage),
                                        None => (0, (0, 0), (0, 0)),
                                    };
                                let list = map.fields.entry((kind, g.report_id)).or_default();
                                let count = g.report_count.min(MAX_FIELDS_PER_REPORT as u32);
                                for slot in 0..count {
                                    if list.len() >= MAX_FIELDS_PER_REPORT
                                        || total_fields >= MAX_TOTAL_FIELDS
                                    {
                                        break;
                                    }
                                    let Some(bit_offset) = slot
                                        .checked_mul(g.report_size)
                                        .and_then(|off| cursor.checked_add(off))
                                    else {
                                        break;
                                    };
                                    if bit_offset.checked_add(g.report_size).is_none() {
                                        break;
                                    }
                                    let (page, usage) = if (slot as usize) < usages.len() {
                                        usages[slot as usize]
                                    } else if usages.len() >= MAX_USAGES_PER_ITEM {
                                        break;
                                    } else {
                                        usages.last().copied().unwrap_or((g.usage_page, 0))
                                    };
                                    total_fields += 1;
                                    let logical_max = if g.logical_min < 0 {
                                        i64::from(g.logical_max_s)
                                    } else {
                                        i64::from(g.logical_max_u)
                                    };
                                    let physical_max = if g.physical_min < 0 {
                                        i64::from(g.physical_max_s)
                                    } else {
                                        i64::from(g.physical_max_u)
                                    };
                                    list.push(BitField {
                                        report_id: g.report_id,
                                        kind,
                                        usage_page: page,
                                        usage,
                                        bit_offset,
                                        bit_size: g.report_size as u8,
                                        logical_min: g.logical_min,
                                        logical_max,
                                        physical_min: g.physical_min,
                                        physical_max,
                                        unit_exponent: g.unit_exponent,
                                        unit: g.unit,
                                        constant,
                                        variable,
                                        relative,
                                        null_state,
                                        signed: g.logical_min < 0,
                                        collection_type,
                                        top_usage,
                                        parent_usage,
                                    });
                                }
                            }

                            *cursor = cursor.saturating_add(total_bits);
                            let bytes = (*cursor).div_ceil(8).min(u32::from(u16::MAX)) as u16;
                            map.report_bytes.insert((kind, g.report_id), bytes);
                            if g.report_id != 0 {
                                map.kind_uses_ids[kind as usize] = true;
                            }

                            if g.usage_page >= 0xFF00 {
                                let entry = vendor_sizes
                                    .entry((g.usage_page, g.report_id))
                                    .or_insert((0, 0, 0));
                                match kind {
                                    ReportKind::Input => entry.0 = entry.0.max(bytes),
                                    ReportKind::Output => entry.1 = entry.1.max(bytes),
                                    ReportKind::Feature => entry.2 = entry.2.max(bytes),
                                }
                            }
                        }
                        _ => {}
                    }
                    usages.clear();
                    usage_min = None;
                    in_delimiter = false;
                    delimiter_consumed = false;
                }
                _ => {}
            }

            i = data_end;
        }


        map.vendor_pipes = vendor_sizes
            .into_iter()
            .map(
                |((usage_page, report_id), (input_bytes, output_bytes, feature_bytes))| {
                    VendorPipeFingerprint {
                        usage_page,
                        report_id,
                        input_bytes,
                        output_bytes,
                        feature_bytes,
                    }
                },
            )
            .collect();

        map
    }

    #[must_use]
    pub fn fields_for(&self, kind: ReportKind, report_id: u8) -> &[BitField] {
        self.fields.get(&(kind, report_id)).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn input_fields_for(&self, report_id: u8) -> &[BitField] {
        self.fields_for(ReportKind::Input, report_id)
    }

    /// Iterate over every Input [`BitField`] across all report IDs with zero heap allocation.
    pub fn iter_input_fields(&self) -> impl Iterator<Item = &BitField> {
        self.fields
            .range((ReportKind::Input, 0)..=(ReportKind::Input, u8::MAX))
            .flat_map(|(_, v)| v.iter())
    }

    #[must_use]
    pub fn output_fields_for(&self, report_id: u8) -> &[BitField] {
        self.fields_for(ReportKind::Output, report_id)
    }

    #[must_use]
    pub fn feature_fields_for(&self, report_id: u8) -> &[BitField] {
        self.fields_for(ReportKind::Feature, report_id)
    }

    /// Iterate fields inside an enclosing collection (e.g. HUTRR 84 LampArray logical reports).
    pub fn fields_in_collection<'a>(
        &'a self,
        kind: ReportKind,
        report_id: u8,
        parent_usage: (u16, u16),
    ) -> impl Iterator<Item = &'a BitField> + 'a {
        self.fields_for(kind, report_id)
            .iter()
            .filter(move |f| f.parent_usage == parent_usage)
    }

    /// Exact wire length in bytes (including leading Report ID byte when numbered) for `(kind, report_id)`.
    #[must_use]
    pub fn wire_report_len(&self, kind: ReportKind, report_id: u8) -> Option<usize> {
        let payload = usize::from(*self.report_bytes.get(&(kind, report_id))?);
        Some(payload + usize::from(report_id != 0))
    }

    /// True if `kind` uses numbered reports (`report_id != 0`) rather than an unnumbered report `0`.
    #[must_use]
    pub fn kind_uses_report_ids(&self, kind: ReportKind) -> bool {
        self.kind_uses_ids[kind as usize]
    }

    /// Decode one raw HID report of any [`ReportKind`] into typed [`DecodedField`]s.
    #[must_use]
    pub fn decode_report(&self, kind: ReportKind, report: &[u8]) -> Vec<DecodedField> {
        let (report_id, payload) = if self.kind_uses_report_ids(kind) {
            let Some((&id, rest)) = report.split_first() else {
                return Vec::new();
            };
            (id, rest)
        } else {
            (0, report)
        };
        let fields = self.fields_for(kind, report_id);
        let mut out = Vec::with_capacity(fields.len());
        for f in fields {
            if let Some(value) = f.extract_from_payload(payload) {
                if f.null_state && f.is_null(value) {
                    continue;
                }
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

    /// Decode one raw HID input report directly into typed [`DecodedField`]s.
    #[must_use]
    pub fn decode_input(&self, report: &[u8]) -> Vec<DecodedField> {
        self.decode_report(ReportKind::Input, report)
    }

    /// Encode a zero-initialized Output or Feature report for `(kind, report_id)` by packing
    /// `(usage_page, usage) -> i32` values into their compiled bit positions.
    ///
    /// Constant padding fields are skipped. Returns `None` if `(kind, report_id)` is unknown.
    #[must_use]
    pub fn encode_report(
        &self,
        kind: ReportKind,
        report_id: u8,
        values: &[((u16, u16), i32)],
    ) -> Option<Vec<u8>> {
        let total_len = self.wire_report_len(kind, report_id)?;
        let mut buf = vec![0u8; total_len];
        if report_id != 0 {
            buf[0] = report_id;
        }
        let fields = self.fields_for(kind, report_id);
        for &((page, usage), val) in values {
            if let Some(f) = fields
                .iter()
                .find(|f| !f.constant && f.variable && f.usage_page == page && f.usage == usage)
            {
                let _ = f.write_i32(&mut buf, val);
            }
        }
        Some(buf)
    }

    /// Encode a report using unsigned 32-bit values (for unsigned 32-bit usages exceeding `i32::MAX`).
    #[must_use]
    pub fn encode_report_u32(
        &self,
        kind: ReportKind,
        report_id: u8,
        values: &[((u16, u16), u32)],
    ) -> Option<Vec<u8>> {
        let total_len = self.wire_report_len(kind, report_id)?;
        let mut buf = vec![0u8; total_len];
        if report_id != 0 {
            buf[0] = report_id;
        }
        let fields = self.fields_for(kind, report_id);
        for &((page, usage), val) in values {
            if let Some(f) = fields
                .iter()
                .find(|f| !f.constant && f.variable && f.usage_page == page && f.usage == usage)
            {
                let _ = f.write_u32(&mut buf, val);
            }
        }
        Some(buf)
    }

    /// Encode a report while clamping each `i64` value to its descriptor's `[logical_min, logical_max]`.
    #[must_use]
    pub fn encode_report_clamped(
        &self,
        kind: ReportKind,
        report_id: u8,
        values: &[((u16, u16), i64)],
    ) -> Option<Vec<u8>> {
        let total_len = self.wire_report_len(kind, report_id)?;
        let mut buf = vec![0u8; total_len];
        if report_id != 0 {
            buf[0] = report_id;
        }
        let fields = self.fields_for(kind, report_id);
        for &((page, usage), val) in values {
            if let Some(f) = fields
                .iter()
                .find(|f| !f.constant && f.variable && f.usage_page == page && f.usage == usage)
            {
                let _ = f.write_clamped(&mut buf, val);
            }
        }
        Some(buf)
    }

    /// Encode a report by exact `(bit_offset, value)` pairs — supports multi-slot / duplicate-usage
    /// reports (e.g. HUTRR 84 multi-lamp updates) where `(usage_page, usage)` is not unique.
    #[must_use]
    pub fn encode_report_by_offset(
        &self,
        kind: ReportKind,
        report_id: u8,
        values: &[(u32, i64)],
    ) -> Option<Vec<u8>> {
        let total_len = self.wire_report_len(kind, report_id)?;
        let mut buf = vec![0u8; total_len];
        if report_id != 0 {
            buf[0] = report_id;
        }
        let fields = self.fields_for(kind, report_id);
        for &(bit_offset, val) in values {
            if let Some(f) = fields.iter().find(|f| !f.constant && f.bit_offset == bit_offset) {
                let _ = f.write_clamped(&mut buf, val);
            }
        }
        Some(buf)
    }
}

// ── Stateful Universal Input Delta Tracker ───────────────────────────────────────────────────

/// Semantic input event emitted by [`HidStateTracker::process_report`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HidEvent {
    Button { page: u16, usage: u16, pressed: bool },
    Axis { page: u16, usage: u16, value: i32, normalized: f32 },
    Relative { page: u16, usage: u16, delta: i32 },
    Hat { value: i32, deg: Option<u16> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackerSlot {
    Empty,
    Button(bool),
    Axis(i32),
    Hat(Option<u16>),
}

#[derive(Debug, Clone, Default)]
struct ArrayPageState {
    page: u16,
    prev: Vec<u16>,
    seen: Vec<u16>,
    touched: bool,
    rollover: bool,
    truncated: bool,
}

#[derive(Debug, Clone, Default)]
struct ReportSlotState {
    slots: Vec<TrackerSlot>,
    arrays: Vec<ArrayPageState>,
}

/// Flat-indexed, zero-BTree stateful debounced delta tracker converting any raw HID input report
/// stream into clean semantic button edges, relative deltas, absolute axes, and hat-switch edges
/// with O(1) slot indexing and zero steady-state heap allocations.
#[derive(Debug, Clone)]
pub struct HidStateTracker {
    /// Direct lookup from `report_id` to index in `reports` (`u8::MAX` = unseen).
    /// A single HID Input report map has either unnumbered report `0` (1 ID) or numbered
    /// reports `1..=255` (at most 255 IDs), so `0..255` fits every valid slot index in 1 byte.
    report_lut: [u8; 256],
    reports: Vec<ReportSlotState>,
}

impl Default for HidStateTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HidStateTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            report_lut: [u8::MAX; 256],
            reports: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.report_lut.fill(u8::MAX);
        self.reports.clear();
    }

    /// Emit release events for all currently held variable buttons, array keys, and active hats
    /// (e.g., on device disconnect), then clear all tracked state.
    pub fn drain_releases(&mut self, map: &CompiledReportMap, events: &mut Vec<HidEvent>) {
        for (rid, &slot_idx) in self.report_lut.iter().enumerate() {
            if slot_idx == u8::MAX {
                continue;
            }
            let Some(r_state) = self.reports.get(usize::from(slot_idx)) else {
                continue;
            };
            let fields = map.fields_for(ReportKind::Input, rid as u8);
            for (field_idx, slot) in r_state.slots.iter().enumerate() {
                let Some(f) = fields.get(field_idx) else {
                    continue;
                };
                match *slot {
                    TrackerSlot::Button(true) => {
                        events.push(HidEvent::Button {
                            page: f.usage_page,
                            usage: f.usage,
                            pressed: false,
                        });
                    }
                    TrackerSlot::Hat(Some(_)) => {
                        events.push(HidEvent::Hat {
                            value: -1,
                            deg: None,
                        });
                    }
                    _ => {}
                }
            }
            for arr in &r_state.arrays {
                for &u in &arr.prev {
                    events.push(HidEvent::Button {
                        page: arr.page,
                        usage: u,
                        pressed: false,
                    });
                }
            }
        }
        self.reset();
    }

    #[must_use]
    pub fn process_report(&mut self, map: &CompiledReportMap, report: &[u8]) -> Vec<HidEvent> {
        let mut events = Vec::new();
        self.process_report_into(map, report, &mut events);
        events
    }

    /// Zero-allocation steady-state variant of [`Self::process_report`] appending into `events`.
    pub fn process_report_into(
        &mut self,
        map: &CompiledReportMap,
        report: &[u8],
        events: &mut Vec<HidEvent>,
    ) {
        let (report_id, payload) = if map.kind_uses_report_ids(ReportKind::Input) {
            let Some((&id, rest)) = report.split_first() else {
                return;
            };
            (id, rest)
        } else {
            (0, report)
        };
        let fields = map.input_fields_for(report_id);
        if fields.is_empty() {
            return;
        }
        let r_idx = {
            let entry = &mut self.report_lut[usize::from(report_id)];
            if *entry == u8::MAX {
                let Ok(idx) = u8::try_from(self.reports.len()) else {
                    return;
                };
                if idx == u8::MAX {
                    return;
                }
                self.reports.push(ReportSlotState::default());
                *entry = idx;
            }
            usize::from(*entry)
        };
        let r_state = &mut self.reports[r_idx];
        if r_state.slots.len() < fields.len() {
            r_state.slots.resize(fields.len(), TrackerSlot::Empty);
        }
        for arr in &mut r_state.arrays {
            arr.seen.clear();
            arr.touched = false;
            arr.rollover = false;
            arr.truncated = false;
        }

        let mut any_array_touched = false;
        for (field_idx, f) in fields.iter().enumerate() {
            if !f.variable {
                // Array field (e.g. USB boot keyboard 6-key rollover): non-zero values are active usages.
                // If any slot on this page is truncated, mark the whole page truncated so held keys
                // are never spuriously released on a short read.
                let arr_idx = match r_state.arrays.iter().position(|a| a.page == f.usage_page) {
                    Some(i) => i,
                    None => {
                        let i = r_state.arrays.len();
                        r_state.arrays.push(ArrayPageState {
                            page: f.usage_page,
                            prev: Vec::new(),
                            seen: Vec::new(),
                            touched: false,
                            rollover: false,
                            truncated: false,
                        });
                        i
                    }
                };
                let arr = &mut r_state.arrays[arr_idx];
                let Some(code) = extract_bits_le(payload, f.bit_offset as usize, f.bit_size) else {
                    arr.truncated = true;
                    continue;
                };
                any_array_touched = true;
                arr.touched = true;
                // USB HID Usage Tables §10: Keyboard page 0x07 codes 0x01..=0x03
                // (ErrorRollOver, POSTFail, ErrorUndefined) invalidate the entire frame.
                if f.usage_page == 0x07 && matches!(code, 1..=3) {
                    arr.rollover = true;
                    continue;
                }
                if code != 0 && code <= u32::from(u16::MAX) {
                    arr.seen.push(code as u16);
                }
                continue;
            }

            let Some(value) = f.extract_from_payload(payload) else {
                continue;
            };

            if f.is_hat_switch() {
                let v = if f.signed { i64::from(value) } else { i64::from(value as u32) };
                let in_range = f.logical_max >= f.logical_min
                    && v >= f.logical_min
                    && v <= f.logical_max;
                let deg = if in_range {
                    let span = (i128::from(f.logical_max) - i128::from(f.logical_min)) as u128;
                    let idx = (i128::from(v) - i128::from(f.logical_min)) as u128;
                    if span == 7 {
                        Some((idx * 45) as u16)
                    } else if span == 3 {
                        Some((idx * 90) as u16)
                    } else if span > 0 {
                        Some(((idx.saturating_mul(360)) / (span.saturating_add(1))) as u16)
                    } else {
                        None
                    }
                } else {
                    None
                };
                match r_state.slots[field_idx] {
                    TrackerSlot::Empty if deg.is_none() => {
                        r_state.slots[field_idx] = TrackerSlot::Hat(None);
                    }
                    TrackerSlot::Hat(prev) if prev == deg => {}
                    _ => {
                        r_state.slots[field_idx] = TrackerSlot::Hat(deg);
                        events.push(HidEvent::Hat { value, deg });
                    }
                }
                continue;
            }

            if f.null_state && f.is_null(value) {
                continue;
            }

            if f.relative {
                if value != 0 {
                    events.push(HidEvent::Relative {
                        page: f.usage_page,
                        usage: f.usage,
                        delta: value,
                    });
                }
                continue;
            }

            if f.usage_page == 0x09 || f.bit_size == 1 {
                let pressed = value != 0;
                match r_state.slots[field_idx] {
                    TrackerSlot::Empty if !pressed => {
                        r_state.slots[field_idx] = TrackerSlot::Button(false);
                    }
                    TrackerSlot::Button(prev) if prev == pressed => {}
                    _ => {
                        r_state.slots[field_idx] = TrackerSlot::Button(pressed);
                        events.push(HidEvent::Button {
                            page: f.usage_page,
                            usage: f.usage,
                            pressed,
                        });
                    }
                }
                continue;
            }

            if r_state.slots[field_idx] != TrackerSlot::Axis(value) {
                r_state.slots[field_idx] = TrackerSlot::Axis(value);
                events.push(HidEvent::Axis {
                    page: f.usage_page,
                    usage: f.usage,
                    value,
                    normalized: f.normalize(value),
                });
            }
        }

        // Diff Array usage sets in-place (retaining Vec capacities across frames).
        if any_array_touched {
            for arr in &mut r_state.arrays {
                if !arr.touched || arr.rollover || arr.truncated {
                    continue;
                }
                arr.seen.sort_unstable();
                arr.seen.dedup();
                let page = arr.page;
                let (mut i, mut j) = (0usize, 0usize);
                while i < arr.prev.len() && j < arr.seen.len() {
                    match arr.prev[i].cmp(&arr.seen[j]) {
                        core::cmp::Ordering::Less => {
                            events.push(HidEvent::Button {
                                page,
                                usage: arr.prev[i],
                                pressed: false,
                            });
                            i += 1;
                        }
                        core::cmp::Ordering::Greater => {
                            events.push(HidEvent::Button {
                                page,
                                usage: arr.seen[j],
                                pressed: true,
                            });
                            j += 1;
                        }
                        core::cmp::Ordering::Equal => {
                            i += 1;
                            j += 1;
                        }
                    }
                }
                while i < arr.prev.len() {
                    events.push(HidEvent::Button {
                        page,
                        usage: arr.prev[i],
                        pressed: false,
                    });
                    i += 1;
                }
                while j < arr.seen.len() {
                    events.push(HidEvent::Button {
                        page,
                        usage: arr.seen[j],
                        pressed: true,
                    });
                    j += 1;
                }
                arr.prev.clear();
                arr.prev.extend_from_slice(&arr.seen);
            }
        }
    }
}

/// Decode USB HID 1.11 §6.2.2.7 4-bit signed Unit Exponent (`0x0..=0x7` → `0..=+7`, `0x8..=0xF` → `-8..=-1`).
#[must_use]
pub const fn decode_unit_exponent(raw: u32) -> i8 {
    ((raw as i8) << 4) >> 4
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

/// O(1) word-level little-endian bitfield extraction (`1 <= len <= 32`, zero `unsafe`).
/// Since `bit_in_byte <= 7` and `len <= 32`, the field spans at most 5 bytes (`<= 39` bits) and
/// always fits inside a single `u64` word load.
#[inline]
pub(crate) fn extract_bits_le(bytes: &[u8], bit_offset: usize, len: u8) -> Option<u32> {
    if len == 0 || len > 32 {
        return None;
    }
    let end_bit = bit_offset.checked_add(usize::from(len))?;
    let end_byte = end_bit.div_ceil(8);
    if end_byte > bytes.len() {
        return None;
    }
    let byte_idx = bit_offset >> 3;
    let bit_in_byte = (bit_offset & 7) as u32;
    let word = if let Some(chunk) = bytes.get(byte_idx..byte_idx + 8) {
        if let Ok(arr) = <[u8; 8]>::try_from(chunk) {
            u64::from_le_bytes(arr)
        } else {
            return None;
        }
    } else {
        let mut tmp = [0u8; 8];
        let n = end_byte - byte_idx;
        tmp[..n].copy_from_slice(&bytes[byte_idx..end_byte]);
        u64::from_le_bytes(tmp)
    };
    let mask = u32::MAX >> (32 - u32::from(len));
    Some(((word >> bit_in_byte) as u32) & mask)
}

/// O(1) word-level little-endian bitfield insertion (`1 <= len <= 32`, zero `unsafe`).
#[inline]
pub(crate) fn write_bits_le(bytes: &mut [u8], bit_offset: usize, len: u8, value: u32) -> bool {
    if len == 0 || len > 32 {
        return false;
    }
    let Some(end_bit) = bit_offset.checked_add(usize::from(len)) else {
        return false;
    };
    let end_byte = end_bit.div_ceil(8);
    if end_byte > bytes.len() {
        return false;
    }
    let byte_idx = bit_offset >> 3;
    let bit_in_byte = (bit_offset & 7) as u32;
    let field_mask = u64::from(u32::MAX >> (32 - u32::from(len)));
    let shifted_mask = field_mask << bit_in_byte;
    let shifted_val = (u64::from(value) & field_mask) << bit_in_byte;

    if let Some(slot) = bytes.get_mut(byte_idx..byte_idx + 8) {
        if let Ok(arr) = <[u8; 8]>::try_from(&*slot) {
            let updated = (u64::from_le_bytes(arr) & !shifted_mask) | shifted_val;
            slot.copy_from_slice(&updated.to_le_bytes());
        } else {
            return false;
        }
    } else {
        let n = end_byte - byte_idx;
        let mut tmp = [0u8; 8];
        tmp[..n].copy_from_slice(&bytes[byte_idx..end_byte]);
        let updated = (u64::from_le_bytes(tmp) & !shifted_mask) | shifted_val;
        bytes[byte_idx..end_byte].copy_from_slice(&updated.to_le_bytes()[..n]);
    }
    true
}


/// Explicit HID transport operation distinguishing Input, Output, and Feature reports so
/// backends never silently send Feature payloads over Output pipes (e.g. Saitek Flight Panels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidReportOp {
    Input,
    Output,
    Feature,
}

/// Platform-neutral representation of a Windows `HIDP_LINK_COLLECTION_NODE` used to synthesize a
/// full [`CompiledReportMap`] when the OS exposes preparsed HID caps instead of raw descriptor bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparsedLinkNode {
    pub usage_page: u16,
    pub usage: u16,
    pub parent: u16,
    pub collection_type: u8,
    pub is_alias: bool,
}

/// Platform-neutral representation of one placed Windows `HIDP_VALUE_CAPS` / `HIDP_BUTTON_CAPS` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparsedField {
    pub kind: ReportKind,
    pub report_id: u8,
    pub usage_page: u16,
    pub usage: u16,
    pub bit_offset: u32,
    pub bit_size: u8,
    pub logical_min: i64,
    pub logical_max: i64,
    pub physical_min: i64,
    pub physical_max: i64,
    pub unit_exponent: i8,
    pub unit: u32,
    pub bit_field: u16,
    pub link_collection: u16,
}

impl CompiledReportMap {
    /// Synthesize a [`CompiledReportMap`] from Windows `HidP_*` link-collection nodes and placed
    /// value/button fields, producing the exact same schema representation as [`Self::from_descriptor`].
    #[must_use]
    pub fn from_preparsed_records(
        links: &[PreparsedLinkNode],
        fields: &[PreparsedField],
    ) -> Self {
        let mut map = Self {
            origin: ReportMapOrigin::WindowsHidParser,
            ..Self::default()
        };
        let mut max_bits: BTreeMap<(ReportKind, u8), u32> = BTreeMap::new();
        let mut vendor_pipes_map: BTreeMap<(u16, u8), (u16, u16, u16)> = BTreeMap::new();

        for f in fields {
            if f.bit_size == 0 || f.bit_size > 32 {
                continue;
            }
            let mut parent_usage = (0u16, 0u16);
            let mut top_usage = (0u16, 0u16);
            let mut collection_type = 0u8;
            if let Some(node) = links.get(usize::from(f.link_collection)) {
                parent_usage = (node.usage_page, node.usage);
                collection_type = node.collection_type;
                let mut cur_idx = usize::from(f.link_collection);
                for _ in 0..links.len().min(64) {
                    let Some(cur) = links.get(cur_idx) else { break };
                    if cur.collection_type == 0x01 {
                        top_usage = (cur.usage_page, cur.usage);
                    }
                    let next = usize::from(cur.parent);
                    if next == cur_idx || (cur_idx == 0 && next == 0) {
                        break;
                    }
                    cur_idx = next;
                }
                if top_usage == (0, 0) {
                    if let Some(root) = links.first() {
                        top_usage = (root.usage_page, root.usage);
                    }
                }
            }

            if f.report_id != 0 {
                map.uses_report_ids = true;
                map.kind_uses_ids[f.kind as usize] = true;
            }
            let end_bit = f.bit_offset.saturating_add(u32::from(f.bit_size));
            let entry = max_bits.entry((f.kind, f.report_id)).or_insert(0);
            if end_bit > *entry {
                *entry = end_bit;
            }

            let bf = BitField {
                kind: f.kind,
                report_id: f.report_id,
                bit_offset: f.bit_offset,
                bit_size: f.bit_size,
                usage_page: f.usage_page,
                usage: f.usage,
                top_usage,
                parent_usage,
                collection_type,
                logical_min: f.logical_min,
                logical_max: f.logical_max,
                physical_min: f.physical_min,
                physical_max: f.physical_max,
                unit_exponent: f.unit_exponent,
                unit: f.unit,
                signed: f.logical_min < 0,
                variable: (f.bit_field & 0x02) != 0,
                relative: (f.bit_field & 0x04) != 0,
                null_state: (f.bit_field & 0x40) != 0,
                constant: (f.bit_field & 0x01) != 0,
            };
            map.fields.entry((f.kind, f.report_id)).or_default().push(bf);
        }

        for ((kind, rid), bits) in max_bits {
            let bytes = bits.div_ceil(8).min(u32::from(u16::MAX)) as u16;
            map.report_bytes.insert((kind, rid), bytes);
        }

        for ((kind, rid), list) in &mut map.fields {
            list.sort_by_key(|f| (f.bit_offset, f.usage_page, f.usage));
            let bytes = map.report_bytes.get(&(*kind, *rid)).copied().unwrap_or(0);
            for f in list.iter() {
                let page = if f.usage_page >= 0xFF00 {
                    Some(f.usage_page)
                } else if f.top_usage.0 >= 0xFF00 {
                    Some(f.top_usage.0)
                } else {
                    None
                };
                if let Some(vp) = page {
                    let e = vendor_pipes_map.entry((vp, *rid)).or_insert((0, 0, 0));
                    match kind {
                        ReportKind::Input => e.0 = e.0.max(bytes),
                        ReportKind::Output => e.1 = e.1.max(bytes),
                        ReportKind::Feature => e.2 = e.2.max(bytes),
                    }
                }
            }
        }

        for ((usage_page, report_id), (input_bytes, output_bytes, feature_bytes)) in vendor_pipes_map
        {
            map.vendor_pipes.push(VendorPipeFingerprint {
                usage_page,
                report_id,
                input_bytes,
                output_bytes,
                feature_bytes,
            });
        }

        map
    }
}

/// Returns whether the current OS HID write layer expects a leading `0x00` Report ID byte
/// ahead of unnumbered (`report_id == 0`) reports:
/// - **Windows** (`WriteFile` / `HidD_SetFeature`): `true` (byte 0 must be `0x00`).
/// - **Linux** (`hidraw` `write(2)` / `HIDIOCSFEATURE` / `HIDIOCGFEATURE`): `true` (the kernel `hidraw` driver always consumes byte 0 as the report number, `0x00` for unnumbered reports).
/// - **macOS** (`IOHIDDeviceSetReport`): `false` (`reportID` is passed out-of-band as a separate parameter).
#[must_use]
pub const fn prefix_zero_for_unnumbered_platform() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))
}

/// Shared HID write framing contract across Linux `hidraw`, macOS IOKit, and Windows `hidapi`:
/// - When `report_id != 0`, byte 0 is `report_id` and `payload` starts at byte 1.
/// - When `report_id == 0` and `prefix_zero_for_unnumbered` is true (Windows / Linux / FreeBSD `hidraw`), byte 0 is `0x00` and `payload` starts at byte 1.
/// - When `report_id == 0` and `prefix_zero_for_unnumbered` is false (macOS IOKit), `payload` starts at byte 0 with no synthetic prefix.
/// - Pads with trailing zeros up to `expected_wire_len` (when non-zero).
///
/// Zero-allocation variant of [`frame_hid_write`] writing into caller-provided `out`.
/// Returns `Some(written_len)` or `None` if `out` is too small.
#[must_use]
pub fn frame_hid_write_into(
    report_id: u8,
    payload: &[u8],
    expected_wire_len: usize,
    prefix_zero_for_unnumbered: bool,
    out: &mut [u8],
) -> Option<usize> {
    let has_prefix = report_id != 0 || prefix_zero_for_unnumbered;
    let min_len = payload.len() + usize::from(has_prefix);
    let total = expected_wire_len.max(min_len);
    if out.len() < total {
        return None;
    }
    let body_end = if has_prefix {
        out[0] = report_id;
        out[1..1 + payload.len()].copy_from_slice(payload);
        1 + payload.len()
    } else {
        out[..payload.len()].copy_from_slice(payload);
        payload.len()
    };
    if body_end < total {
        out[body_end..total].fill(0);
    }
    Some(total)
}

/// Strip a synthetic leading `0x00` Report ID byte from an unnumbered HID input report
/// when the buffer length is at least `min_prefixed_len` and `buf[0] == 0x00`.
#[must_use]
pub fn strip_unnumbered_report_id(buf: &[u8], min_prefixed_len: usize) -> &[u8] {
    if buf.len() >= min_prefixed_len && buf.first() == Some(&0x00) {
        &buf[1..]
    } else {
        buf
    }
}

/// Platform-aware variant of [`strip_unnumbered_report_id`] that strips a leading `0x00`
/// only when [`prefix_zero_for_unnumbered_platform()`] is `true`.
#[must_use]
pub fn strip_unnumbered_report_id_platform(buf: &[u8], min_prefixed_len: usize) -> &[u8] {
    if prefix_zero_for_unnumbered_platform() {
        strip_unnumbered_report_id(buf, min_prefixed_len)
    } else {
        buf
    }
}

#[must_use]
pub fn frame_hid_write(
    report_id: u8,
    payload: &[u8],
    expected_wire_len: usize,
    prefix_zero_for_unnumbered: bool,
) -> Vec<u8> {
    let has_prefix = report_id != 0 || prefix_zero_for_unnumbered;
    let min_len = payload.len() + usize::from(has_prefix);
    let total = expected_wire_len.max(min_len);
    let mut out = vec![0u8; total];
    if has_prefix {
        out[0] = report_id;
        out[1..1 + payload.len()].copy_from_slice(payload);
    } else {
        out[..payload.len()].copy_from_slice(payload);
    }
    out
}

/// Strip a single leading `0x00` unnumbered Report ID byte when an OS HID layer (e.g. Windows
/// `hidapi` or padded transport) prepends one ahead of a known non-zero command byte.
#[must_use]
pub fn strip_leading_zero_report_id(raw: &[u8]) -> &[u8] {
    if raw.len() >= 2 && raw[0] == 0x00 {
        &raw[1..]
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_exponent_4bit_signed_nibble_table() {
        assert_eq!(decode_unit_exponent(0x0), 0);
        assert_eq!(decode_unit_exponent(0x7), 7);
        assert_eq!(decode_unit_exponent(0x8), -8);
        assert_eq!(decode_unit_exponent(0xE), -2);
        assert_eq!(decode_unit_exponent(0xF), -1);
    }

    #[test]
    fn delimiter_keeps_primary_usage_and_suppresses_alternates() {
        const DESC: &[u8] = &[
            0x05, 0x01, 0x09, 0x04, 0xA1, 0x01,
            0xA9, 0x01, // Delimiter Open
            0x09, 0x30, // Primary: X
            0x09, 0x31, // Alternate: Y (ignored)
            0xA9, 0x00, // Delimiter Close
            0x15, 0x00, 0x25, 0x7F,
            0x35, 0x00, 0x46, 0xE8, 0x03, // Physical 0..1000
            0x55, 0x0E, // Unit Exponent -2
            0x65, 0x11, // Unit SI Linear cm
            0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(DESC);
        let fields = map.input_fields_for(0);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].usage, 0x30);
        assert_eq!((fields[0].physical_min, fields[0].physical_max), (0, 1000));
        assert_eq!(fields[0].unit_exponent, -2);
        assert_eq!(fields[0].unit, 0x11);
    }

    #[test]
    fn compiles_feature_collections_and_extracts_unsigned_u32_above_i32_max() {
        // HUTRR 84-style Logical collection with Constant-with-Usage Feature field + 32-bit unsigned value
        const DESC: &[u8] = &[
            0x05, 0x59, 0x09, 0x01, 0xA1, 0x01, // LampArray Application
            0x85, 0x01, 0x09, 0x02, 0xA1, 0x02, // LampArrayAttributesReport Logical
            0x09, 0x07, // LampArrayKind
            0x75, 0x20, 0x95, 0x01, 0xB1, 0x03, // Constant Feature WITH Usage
            0x75, 0x08, 0x95, 0x01, 0xB1, 0x03, // Constant Feature padding (NO Usage -> skipped)
            0xC0, 0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(DESC);
        let feats: Vec<_> = map.fields_in_collection(ReportKind::Feature, 1, (0x59, 0x02)).collect();
        assert_eq!(feats.len(), 1);
        assert_eq!(feats[0].top_usage, (0x59, 0x01));
        assert_eq!(feats[0].collection_type, 0x02);
        assert!(feats[0].constant);
        let mut wire = vec![1u8];
        wire.extend_from_slice(&0x8000_0042u32.to_le_bytes());
        wire.push(0);
        assert_eq!(feats[0].extract_u32(&wire), Some(0x8000_0042));
    }

    #[test]
    fn state_tracker_handles_buttons_relative_null_axis_and_hat_switch() {
        const DESC: &[u8] = &[
            0x05, 0x01, 0x09, 0x05, 0xA1, 0x01,
            // 2 buttons + 6-bit pad
            0x05, 0x09, 0x19, 0x01, 0x29, 0x02, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02,
            0x75, 0x06, 0x95, 0x01, 0x81, 0x03,
            // Relative X (8-bit signed)
            0x05, 0x01, 0x09, 0x30, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
            // Absolute Axis Y (0..=100, Null State = 0x42)
            0x09, 0x31, 0x15, 0x00, 0x25, 0x64, 0x75, 0x08, 0x95, 0x01, 0x81, 0x42,
            // 8-way Hat Switch (0..=7, Null State = 0x42)
            0x09, 0x39, 0x15, 0x00, 0x25, 0x07, 0x75, 0x08, 0x95, 0x01, 0x81, 0x42,
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(DESC);
        let mut tracker = HidStateTracker::new();

        // Idle report: buttons=0, relX=0, axisY=50, hat=8(null) -> only Axis(50) fires!
        let ev0 = tracker.process_report(&map, &[0x00, 0x00, 50, 8]);
        assert_eq!(ev0.len(), 1);
        assert!(matches!(ev0[0], HidEvent::Axis { usage: 0x31, value: 50, .. }));

        // Press btn 1, relX=-3, axisY=127 (NULL -> ignored!), hat=2 (90 deg)
        let ev1 = tracker.process_report(&map, &[0x01, 0xFD, 127, 2]);
        assert_eq!(
            ev1,
            vec![
                HidEvent::Button { page: 0x09, usage: 1, pressed: true },
                HidEvent::Relative { page: 0x01, usage: 0x30, delta: -3 },
                HidEvent::Hat { value: 2, deg: Some(90) },
            ]
        );

        // Release btn 1, relX=0 (suppressed), axisY=50 (unchanged since null didn't clobber!), hat=8 (centered)
        let ev2 = tracker.process_report(&map, &[0x00, 0x00, 50, 8]);
        assert_eq!(
            ev2,
            vec![
                HidEvent::Button { page: 0x09, usage: 1, pressed: false },
                HidEvent::Hat { value: 8, deg: None },
            ]
        );
    }

    #[test]
    fn unsigned_32bit_logical_max_follows_linux_hid_core_rule() {
        // Logical Min = 0, Logical Max = 0xFFFF_FFFF (4B unsigned!) -> must NOT become -1
        const DESC: &[u8] = &[
            0x05, 0x01, 0x09, 0x00, 0xA1, 0x01,
            0x09, 0x30,
            0x15, 0x00,
            0x27, 0xFF, 0xFF, 0xFF, 0xFF,
            0x75, 0x20, 0x95, 0x01, 0x81, 0x02,
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(DESC);
        let f = &map.input_fields_for(0)[0];
        assert_eq!(f.logical_min, 0);
        assert_eq!(f.logical_max, i64::from(u32::MAX));
        let half = f.normalize((u32::MAX / 2) as i32);
        assert!((half - 0.5).abs() < 1e-4, "expected ~0.5, got {half}");
    }

    #[test]
    fn state_tracker_diffs_6kro_keyboard_array_reports() {
        const KBD_6KRO: &[u8] = &[
            0x05, 0x01, 0x09, 0x06, 0xA1, 0x01,
            0x05, 0x07, 0x19, 0x00, 0x29, 0x65,
            0x15, 0x00, 0x25, 0x65,
            0x75, 0x08, 0x95, 0x06,
            0x81, 0x00, // Input (Data, Array)
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(KBD_6KRO);
        let mut tracker = HidStateTracker::new();
        // Idle
        assert!(tracker.process_report(&map, &[0, 0, 0, 0, 0, 0]).is_empty());
        // Press 'a' (0x04) + 'b' (0x05)
        assert_eq!(
            tracker.process_report(&map, &[0x04, 0x05, 0, 0, 0, 0]),
            vec![
                HidEvent::Button { page: 0x07, usage: 0x04, pressed: true },
                HidEvent::Button { page: 0x07, usage: 0x05, pressed: true },
            ]
        );
        // Release 'a', hold 'b', press 'c' (0x06)
        assert_eq!(
            tracker.process_report(&map, &[0x05, 0x06, 0, 0, 0, 0]),
            vec![
                HidEvent::Button { page: 0x07, usage: 0x04, pressed: false },
                HidEvent::Button { page: 0x07, usage: 0x06, pressed: true },
            ]
        );
    }


    #[test]
    fn encode_and_decode_haptics_manual_trigger_round_trip() {
        // USB-IF HUTRR 63 (Page 0x0E) SimpleHapticController Manual Trigger Output report (ID 0x03)
        // ManualTrigger (0x21, 16-bit), Intensity (0x23, 8-bit 0..=100), RepeatCount (0x24, 8-bit),
        // RetriggerPeriod (0x25, 16-bit ms), WaveformCutoffTime (0x28, 16-bit ms).
        let desc: &[u8] = &[
            0x05, 0x0E, // Usage Page (Haptics)
            0x09, 0x01, // Usage (Simple Haptic Controller)
            0xA1, 0x01, // Collection (Application)
            0x85, 0x03, //   Report ID (3)
            0x15, 0x00, //   Logical Minimum (0)
            0x26, 0xFF, 0x7F, // Logical Maximum (32767)
            0x75, 0x10, //   Report Size (16)
            0x95, 0x01, //   Report Count (1)
            0x09, 0x21, //   Usage (Manual Trigger)
            0x91, 0x02, //   Output (Data, Var, Abs)
            0x25, 0x64, //   Logical Maximum (100)
            0x75, 0x08, //   Report Size (8)
            0x95, 0x02, //   Report Count (2)
            0x09, 0x23, //   Usage (Intensity)
            0x09, 0x24, //   Usage (Repeat Count)
            0x91, 0x02, //   Output (Data, Var, Abs)
            0x26, 0xFF, 0x7F, // Logical Maximum (32767)
            0x75, 0x10, //   Report Size (16)
            0x95, 0x02, //   Report Count (2)
            0x09, 0x25, //   Usage (Retrigger Period)
            0x09, 0x28, //   Usage (Waveform Cutoff Time)
            0x91, 0x02, //   Output (Data, Var, Abs)
            0xC0, // End Collection
        ];
        let map = CompiledReportMap::from_descriptor(desc);
        assert_eq!(map.wire_report_len(ReportKind::Output, 3), Some(9)); // 1B ID + 8B payload
        let encoded = map
            .encode_report_clamped(
                ReportKind::Output,
                3,
                &[
                    ((0x0E, 0x21), 3),    // Ordinal 3 (Click)
                    ((0x0E, 0x23), 150),  // Clamped to 100
                    ((0x0E, 0x24), 2),    // 2 repeats
                    ((0x0E, 0x25), 50),   // 50 ms
                    ((0x0E, 0x28), 1000), // 1000 ms cutoff
                ],
            )
            .expect("haptics report encoded");
        assert_eq!(encoded, vec![0x03, 0x03, 0x00, 100, 2, 50, 0, 0xE8, 0x03]);
        let decoded = map.decode_report(ReportKind::Output, &encoded);
        assert_eq!(decoded.len(), 5);
        assert_eq!(decoded[0].value, 3);
        assert_eq!(decoded[1].value, 100);
        assert_eq!(decoded[2].value, 2);
        assert_eq!(decoded[3].value, 50);
        assert_eq!(decoded[4].value, 1000);
    }

    #[test]
    fn write_bits_le_unaligned_signed_and_unsigned_round_trip() {
        // Non-byte-aligned 12-bit signed field at bit_offset 3 + 5-bit unsigned at bit_offset 15
        let f_signed = BitField {
            kind: ReportKind::Output,
            report_id: 0,
            bit_offset: 3,
            bit_size: 12,
            usage_page: 0x01,
            usage: 0x30,
            logical_min: -2048,
            logical_max: 2047,
            physical_min: 0,
            physical_max: 0,
            unit_exponent: 0,
            unit: 0,
            signed: true,
            relative: false,
            constant: false,
            variable: true,
            collection_type: 1,
            null_state: false,
            top_usage: (0x01, 0x05),
            parent_usage: (0x01, 0x05),
        };
        let f_unsigned = BitField {
            bit_offset: 15,
            bit_size: 5,
            usage: 0x31,
            logical_min: 0,
            logical_max: 31,
            signed: false,
            ..f_signed
        };
        let mut buf = [0u8; 3];
        assert!(f_signed.write_i32(&mut buf, -1337));
        assert!(f_unsigned.write_u32(&mut buf, 27));
        assert_eq!(f_signed.extract(&buf), Some(-1337));
        assert_eq!(f_unsigned.extract_u32(&buf), Some(27));
        // Overwriting f_unsigned must not clobber f_signed
        assert!(f_unsigned.write_u32(&mut buf, 0));
        assert_eq!(f_signed.extract(&buf), Some(-1337));
        assert_eq!(f_unsigned.extract_u32(&buf), Some(0));
        // Truncated buffer must fail closed
        let mut short = [0u8; 2];
        assert!(!f_unsigned.write_u32(&mut short, 1));
    }

    #[test]
    fn logical_max_before_logical_min_and_truncated_6kro_array_are_safe() {
        // Descriptor: prior negative Logical Minimum (-128), then Logical Maximum (0xFFFF_FFFF)
        // BEFORE Logical Minimum (0) for a 32-bit unsigned axis.
        let desc: &[u8] = &[
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x04, // Usage (Joystick)
            0xA1, 0x01, // Collection (Application)
            0x15, 0x80, // Logical Minimum (-128)
            0x27, 0xFF, 0xFF, 0xFF, 0xFF, // Logical Maximum (0xFFFF_FFFF)
            0x15, 0x00, // Logical Minimum (0) -- emitted AFTER Logical Maximum
            0x75, 0x20, // Report Size (32)
            0x95, 0x01, // Report Count (1)
            0x09, 0x30, // Usage (X)
            0x81, 0x02, // Input (Data, Var, Abs)
            0xC0,
        ];
        let map = CompiledReportMap::from_descriptor(desc);
        let x = &map.input_fields_for(0)[0];
        assert_eq!(x.logical_min, 0);
        assert_eq!(x.logical_max, i64::from(u32::MAX));

        // 6KRO keyboard array: holding key 0x04 ('A') must not spuriously release on a truncated report.
        let kbd_desc: &[u8] = &[
            0x05, 0x07, // Usage Page (Keyboard)
            0x19, 0x00, 0x29, 0x65,
            0x15, 0x00, 0x25, 0x65,
            0x75, 0x08, 0x95, 0x06,
            0x81, 0x00, // Input (Data, Array)
        ];
        let kbd_map = CompiledReportMap::from_descriptor(kbd_desc);
        let mut tracker = HidStateTracker::new();
        let ev1 = tracker.process_report(&kbd_map, &[0x04, 0, 0, 0, 0, 0]);
        assert_eq!(ev1, vec![HidEvent::Button { page: 0x07, usage: 0x04, pressed: true }]);
        // Truncated 0-byte report must emit zero events (no spurious release).
        let ev_trunc = tracker.process_report(&kbd_map, &[]);
        assert!(ev_trunc.is_empty());
    }

    #[test]
    fn word_level_bitfield_roundtrip_all_offsets_and_widths() {
        for bit_off in 0..16usize {
            for len in 1..=32u8 {
                let mut buf = [0u8; 8];
                let mask = u32::MAX >> (32 - u32::from(len));
                let val = 0xA5C3_5A3C & mask;
                assert!(write_bits_le(&mut buf, bit_off, len, val));
                assert_eq!(extract_bits_le(&buf, bit_off, len), Some(val));
            }
        }
        // Tail-boundary check: 32-bit field at bit offset 3 in a 5-byte buffer (35 bits <= 40 bits).
        let mut tail = [0u8; 5];
        assert!(write_bits_le(&mut tail, 3, 32, 0xDEAD_BEEF));
        assert_eq!(extract_bits_le(&tail, 3, 32), Some(0xDEAD_BEEF));
    }

    #[test]
    fn from_preparsed_records_synthesizes_telephony_ups_haptics_and_vendor_pipes() {
        let tel_links = [PreparsedLinkNode {
            usage_page: 0x0B,
            usage: 0x05,
            parent: 0,
            collection_type: 0x01,
            is_alias: false,
        }];
        let tel_fields = [
            PreparsedField {
                kind: ReportKind::Input,
                report_id: 0x01,
                usage_page: 0x0B,
                usage: 0x20,
                bit_offset: 0,
                bit_size: 1,
                logical_min: 0,
                logical_max: 1,
                physical_min: 0,
                physical_max: 0,
                unit_exponent: 0,
                unit: 0,
                bit_field: 0x02,
                link_collection: 0,
            },
            PreparsedField {
                kind: ReportKind::Input,
                report_id: 0x01,
                usage_page: 0x0B,
                usage: 0x2F,
                bit_offset: 1,
                bit_size: 1,
                logical_min: 0,
                logical_max: 1,
                physical_min: 0,
                physical_max: 0,
                unit_exponent: 0,
                unit: 0,
                bit_field: 0x02,
                link_collection: 0,
            },
            PreparsedField {
                kind: ReportKind::Output,
                report_id: 0x01,
                usage_page: 0x08,
                usage: 0x09,
                bit_offset: 0,
                bit_size: 1,
                logical_min: 0,
                logical_max: 1,
                physical_min: 0,
                physical_max: 0,
                unit_exponent: 0,
                unit: 0,
                bit_field: 0x02,
                link_collection: 0,
            },
        ];
        let tel_map = CompiledReportMap::from_preparsed_records(&tel_links, &tel_fields);
        assert_eq!(tel_map.origin, ReportMapOrigin::WindowsHidParser);
        assert!(tel_map.uses_report_ids);
        assert!(tel_map.kind_uses_report_ids(ReportKind::Input));
        assert!(tel_map.kind_uses_report_ids(ReportKind::Output));
        assert_eq!(tel_map.wire_report_len(ReportKind::Output, 0x01), Some(2));
        let ctrl = crate::hid_telephony::HidTelephonyController::discover(&tel_map)
            .expect("Windows HidP-synthesized Telephony map must parse cleanly");
        let in_state = ctrl.decode_input(&[0x01, 0b0000_0011]);
        assert_eq!(in_state.hook_switch, Some(true));
        assert_eq!(in_state.phone_mute, Some(true));
        let out_pkt = ctrl
            .encode_leds(crate::hid_telephony::TelephonyLedState {
                mute: true,
                ..Default::default()
            })
            .expect("encode mute LED");
        assert_eq!(out_pkt, vec![0x01, 0x01]);

        let via_links = [PreparsedLinkNode {
            usage_page: 0xFF60,
            usage: 0x61,
            parent: 0,
            collection_type: 0x01,
            is_alias: false,
        }];
        let via_fields = [
            PreparsedField {
                kind: ReportKind::Input,
                report_id: 0,
                usage_page: 0xFF60,
                usage: 0x62,
                bit_offset: 31 * 8,
                bit_size: 8,
                logical_min: 0,
                logical_max: 255,
                physical_min: 0,
                physical_max: 0,
                unit_exponent: 0,
                unit: 0,
                bit_field: 0x02,
                link_collection: 0,
            },
            PreparsedField {
                kind: ReportKind::Output,
                report_id: 0,
                usage_page: 0xFF60,
                usage: 0x63,
                bit_offset: 31 * 8,
                bit_size: 8,
                logical_min: 0,
                logical_max: 255,
                physical_min: 0,
                physical_max: 0,
                unit_exponent: 0,
                unit: 0,
                bit_field: 0x02,
                link_collection: 0,
            },
        ];
        let via_map = CompiledReportMap::from_preparsed_records(&via_links, &via_fields);
        assert!(!via_map.uses_report_ids);
        assert_eq!(via_map.vendor_pipes.len(), 1);
        assert_eq!(via_map.vendor_pipes[0].input_bytes, 32);
        assert_eq!(via_map.vendor_pipes[0].output_bytes, 32);
    }

    #[test]
    fn from_descriptor_marks_raw_descriptor_origin() {
        let desc = [
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x06, // Usage (Keyboard)
            0xA1, 0x01, // Collection (Application)
            0x05, 0x07, //   Usage Page (Keyboard)
            0x19, 0xE0, //   Usage Minimum (224)
            0x29, 0xE7, //   Usage Maximum (231)
            0x15, 0x00, //   Logical Minimum (0)
            0x25, 0x01, //   Logical Maximum (1)
            0x75, 0x01, //   Report Size (1)
            0x95, 0x08, //   Report Count (8)
            0x81, 0x02, //   Input (Data,Var,Abs)
            0xC0,       // End Collection
        ];
        let map = CompiledReportMap::from_descriptor(&desc);
        assert_eq!(map.origin, ReportMapOrigin::RawDescriptor);
    }
}
