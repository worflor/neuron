// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Elgato Stream Deck family (`VID 0x0FD9`) thin vendor HID dialect.
//!
//! Covers Original (V1/V2), Mini (V1/MK.2), MK.2, XL (V1/V2), Plus (`+` 4 dials / `+ XL` 6 dials),
//! Neo, and Pedal. Handles V1-shell-with-V2-internals detection via `resolve_generation`,
//! horizontal column mirroring on Original V1, 32-byte Feature Reports on Mini, strict `report[0] == 0x01`
//! input validation, and overflow-checked image packetization.

use anyhow::{bail, ensure, Result};

use crate::facet::{CapabilityBackend, HardwareDescriptor, ZoneGeometry};
use crate::transport::Transport;

pub const VID_ELGATO: u16 = 0x0FD9;

pub const GEN1_ORIG_IMAGE_PACKET_LEN: usize = 8191;
pub const GEN2_IMAGE_PACKET_LEN: usize = 1024;
const GEN1_IMAGE_HEADER_LEN: usize = 16;
const GEN2_IMAGE_HEADER_LEN: usize = 8;
const PLUS_TOUCH_IMAGE_HEADER_LEN: usize = 16;

/// Protocol generation for Elgato Stream Deck wire framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDeckGen {
    /// Original V1 (17B feature reports, 8,191B BMP image chunks, 1-indexed pages, X-flipped keys).
    Gen1Original,
    /// Mini V1/MK.2 (32B feature reports per Elgato Mini spec, 1,024B BMP image chunks, 0-indexed pages).
    Gen1Mini,
    /// Gen2 (32B feature reports, 1,024B JPEG image chunks with 8B header `[0x02, 0x07, ...]`).
    Gen2,
    /// Pedal (no LCD; Gen2 4-byte-header key input reports).
    Pedal,
}

/// Known Elgato Stream Deck hardware models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDeckModel {
    Original,
    OriginalV2,
    Mini,
    MiniMk2,
    Mk2,
    Xl,
    XlV2,
    Plus,
    PlusXl,
    Neo,
    Pedal,
}

impl StreamDeckModel {
    /// Identify a Stream Deck model from `(vid, pid)`.
    #[must_use]
    pub const fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        if vid != VID_ELGATO {
            return None;
        }
        match pid {
            0x0060 => Some(Self::Original),
            0x006D => Some(Self::OriginalV2),
            0x0063 | 0x00B3 => Some(Self::Mini),
            0x0090 | 0x00B8 => Some(Self::MiniMk2),
            0x0080 | 0x00A5 | 0x00B9 => Some(Self::Mk2),
            0x006C => Some(Self::Xl),
            0x008F | 0x00BA => Some(Self::XlV2),
            0x0084 => Some(Self::Plus),
            0x00C6 => Some(Self::PlusXl),
            0x009A => Some(Self::Neo),
            0x0086 => Some(Self::Pedal),
            _ => None,
        }
    }

    /// Default protocol generation for this model.
    #[must_use]
    pub const fn default_generation(self) -> StreamDeckGen {
        match self {
            Self::Original => StreamDeckGen::Gen1Original,
            Self::Mini | Self::MiniMk2 => StreamDeckGen::Gen1Mini,
            Self::OriginalV2
            | Self::Mk2
            | Self::Xl
            | Self::XlV2
            | Self::Plus
            | Self::PlusXl
            | Self::Neo => StreamDeckGen::Gen2,
            Self::Pedal => StreamDeckGen::Pedal,
        }
    }

    /// Resolve effective generation using the live HID max output transfer size when available.
    /// Catches V1-shell units shipped with V2 (`1024`-byte) internals without misframing.
    #[must_use]
    pub const fn resolve_generation(self, max_output_len: Option<usize>) -> StreamDeckGen {
        match (self, max_output_len) {
            (Self::Original, Some(len)) if len == GEN2_IMAGE_PACKET_LEN => StreamDeckGen::Gen2,
            _ => self.default_generation(),
        }
    }

    /// Physical `(rows, cols)` key matrix dimensions.
    #[must_use]
    pub const fn key_grid(self) -> (u16, u16) {
        match self {
            Self::Original | Self::OriginalV2 | Self::Mk2 => (3, 5),
            Self::Mini | Self::MiniMk2 => (2, 3),
            Self::Xl | Self::XlV2 => (4, 8),
            Self::Plus => (2, 4),
            Self::PlusXl => (4, 9),
            Self::Neo => (2, 4),
            Self::Pedal => (1, 3),
        }
    }

    #[must_use]
    pub const fn key_count(self) -> usize {
        let (r, c) = self.key_grid();
        (r as usize) * (c as usize)
    }

    /// Number of rotary encoders (`4` on Plus, `6` on Plus XL, `0` otherwise).
    #[must_use]
    pub const fn dial_count(self) -> usize {
        match self {
            Self::Plus => 4,
            Self::PlusXl => 6,
            _ => 0,
        }
    }

    #[must_use]
    pub const fn has_dials(self) -> bool {
        self.dial_count() > 0
    }

    #[must_use]
    pub const fn has_touch_strip(self) -> bool {
        matches!(self, Self::Plus | Self::PlusXl)
    }
}

/// Build the `reset` Feature Report for a given Stream Deck generation.
#[must_use]
pub fn build_reset_feature(gen: StreamDeckGen) -> Option<Vec<u8>> {
    match gen {
        StreamDeckGen::Gen1Original => {
            let mut buf = vec![0u8; 17];
            buf[0] = 0x0B;
            buf[1] = 0x63;
            Some(buf)
        }
        StreamDeckGen::Gen1Mini => {
            // Elgato Stream Deck Mini HID spec fixes Feature Reports to 32 bytes.
            let mut buf = vec![0u8; 32];
            buf[0] = 0x0B;
            buf[1] = 0x63;
            Some(buf)
        }
        StreamDeckGen::Gen2 => {
            let mut buf = vec![0u8; 32];
            buf[0] = 0x03;
            buf[1] = 0x02;
            Some(buf)
        }
        StreamDeckGen::Pedal => None,
    }
}

/// Build the `set_brightness` Feature Report (`percent` clamped to `0..=100`).
#[must_use]
pub fn build_brightness_feature(gen: StreamDeckGen, percent: u8) -> Option<Vec<u8>> {
    let pct = percent.min(100);
    match gen {
        StreamDeckGen::Gen1Original => {
            let mut buf = vec![0u8; 17];
            buf[0] = 0x05;
            buf[1] = 0x55;
            buf[2] = 0xAA;
            buf[3] = 0xD1;
            buf[4] = 0x01;
            buf[5] = pct;
            Some(buf)
        }
        StreamDeckGen::Gen1Mini => {
            let mut buf = vec![0u8; 32];
            buf[0] = 0x05;
            buf[1] = 0x55;
            buf[2] = 0xAA;
            buf[3] = 0xD1;
            buf[4] = 0x01;
            buf[5] = pct;
            Some(buf)
        }
        StreamDeckGen::Gen2 => {
            let mut buf = vec![0u8; 32];
            buf[0] = 0x03;
            buf[1] = 0x08;
            buf[2] = pct;
            Some(buf)
        }
        StreamDeckGen::Pedal => None,
    }
}

/// Build the Stream Deck Neo touch-key RGB color Feature Report (`32` bytes).
#[must_use]
pub fn build_neo_touch_key_color(key: u8, r: u8, g: u8, b: u8) -> [u8; 32] {
    let mut buf = [0u8; 32];
    buf[0] = 0x03;
    buf[1] = 0x06;
    buf[2] = key;
    buf[3] = r;
    buf[4] = g;
    buf[5] = b;
    buf
}

/// Mirror a key index horizontally within a row (required for Original V1's right-to-left wire order).
#[inline]
#[must_use]
pub const fn flip_key_column(key: usize, cols: usize) -> usize {
    if cols == 0 {
        return key;
    }
    let row = key / cols;
    let col = key % cols;
    row * cols + (cols - 1 - col)
}

/// Packetize an encoded key image (BMP for Gen1, JPEG for Gen2) into exact-size HID Output Reports.
/// Returns `Err` if `image_bytes` exceeds the protocol's maximum page count (`255` Gen1 / `65535` Gen2).
pub fn build_key_image_packets(
    gen: StreamDeckGen,
    key_index: u8,
    image_bytes: &[u8],
) -> Result<Vec<Vec<u8>>> {
    if image_bytes.is_empty() || matches!(gen, StreamDeckGen::Pedal) {
        return Ok(Vec::new());
    }
    match gen {
        StreamDeckGen::Gen1Original => {
            ensure!(usize::from(key_index) < 15, "Gen1Original key_index out of bounds: {key_index}");
            let wire_key = u8::try_from(flip_key_column(usize::from(key_index), 5))
                .map_err(|_| anyhow::anyhow!("flipped key_index overflow: {key_index}"))?;
            let max_payload = GEN1_ORIG_IMAGE_PACKET_LEN - GEN1_IMAGE_HEADER_LEN;
            let total = image_bytes.len().div_ceil(max_payload);
            ensure!(total <= 255, "Gen1Original image exceeds 255 chunks ({total})");
            Ok(image_bytes
                .chunks(max_payload)
                .enumerate()
                .map(|(page, chunk)| {
                    let mut pkt = vec![0u8; GEN1_ORIG_IMAGE_PACKET_LEN];
                    pkt[0] = 0x02;
                    pkt[1] = 0x01;
                    pkt[2] = (page + 1) as u8; // 1-indexed on Original V1
                    pkt[4] = u8::from(page + 1 == total);
                    pkt[5] = wire_key.saturating_add(1);
                    pkt[GEN1_IMAGE_HEADER_LEN..GEN1_IMAGE_HEADER_LEN + chunk.len()]
                        .copy_from_slice(chunk);
                    pkt
                })
                .collect())
        }
        StreamDeckGen::Gen1Mini => {
            ensure!(usize::from(key_index) < 6, "Gen1Mini key_index out of bounds: {key_index}");
            let max_payload = GEN2_IMAGE_PACKET_LEN - GEN1_IMAGE_HEADER_LEN;
            let total = image_bytes.len().div_ceil(max_payload);
            ensure!(total <= 255, "Gen1Mini image exceeds 255 chunks ({total})");
            Ok(image_bytes
                .chunks(max_payload)
                .enumerate()
                .map(|(page, chunk)| {
                    let mut pkt = vec![0u8; GEN2_IMAGE_PACKET_LEN];
                    pkt[0] = 0x02;
                    pkt[1] = 0x01;
                    pkt[2] = page as u8; // 0-indexed on Mini
                    pkt[4] = u8::from(page + 1 == total);
                    pkt[5] = key_index.saturating_add(1);
                    pkt[GEN1_IMAGE_HEADER_LEN..GEN1_IMAGE_HEADER_LEN + chunk.len()]
                        .copy_from_slice(chunk);
                    pkt
                })
                .collect())
        }
        StreamDeckGen::Gen2 => {
            let max_payload = GEN2_IMAGE_PACKET_LEN - GEN2_IMAGE_HEADER_LEN;
            let total = image_bytes.len().div_ceil(max_payload);
            ensure!(total <= usize::from(u16::MAX), "Gen2 image exceeds 65535 chunks ({total})");
            Ok(image_bytes
                .chunks(max_payload)
                .enumerate()
                .map(|(page, chunk)| {
                    let mut pkt = vec![0u8; GEN2_IMAGE_PACKET_LEN];
                    let len_bytes = (chunk.len() as u16).to_le_bytes();
                    let page_bytes = (page as u16).to_le_bytes();
                    pkt[0] = 0x02;
                    pkt[1] = 0x07;
                    pkt[2] = key_index;
                    pkt[3] = u8::from(page + 1 == total);
                    pkt[4] = len_bytes[0];
                    pkt[5] = len_bytes[1];
                    pkt[6] = page_bytes[0];
                    pkt[7] = page_bytes[1];
                    pkt[GEN2_IMAGE_HEADER_LEN..GEN2_IMAGE_HEADER_LEN + chunk.len()]
                        .copy_from_slice(chunk);
                    pkt
                })
                .collect())
        }
        StreamDeckGen::Pedal => Ok(Vec::new()),
    }
}

/// Packetize a Stream Deck Plus touchscreen strip JPEG image (`1024`B packets, 16B header `[0x02, 0x0C, ...]`).
pub fn build_plus_touchscreen_packets(
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    jpeg_bytes: &[u8],
) -> Result<Vec<Vec<u8>>> {
    ensure!(width > 0 && height > 0, "Plus touchscreen dimensions must be non-zero");
    if jpeg_bytes.is_empty() {
        return Ok(Vec::new());
    }
    let max_payload = GEN2_IMAGE_PACKET_LEN - PLUS_TOUCH_IMAGE_HEADER_LEN;
    let total = jpeg_bytes.len().div_ceil(max_payload);
    ensure!(
        total <= usize::from(u16::MAX),
        "Plus touchscreen image exceeds 65535 chunks ({total})"
    );
    Ok(jpeg_bytes
        .chunks(max_payload)
        .enumerate()
        .map(|(page, chunk)| {
            let mut pkt = vec![0u8; GEN2_IMAGE_PACKET_LEN];
            pkt[0] = 0x02;
            pkt[1] = 0x0C;
            pkt[2..4].copy_from_slice(&x.to_le_bytes());
            pkt[4..6].copy_from_slice(&y.to_le_bytes());
            pkt[6..8].copy_from_slice(&width.to_le_bytes());
            pkt[8..10].copy_from_slice(&height.to_le_bytes());
            pkt[10] = u8::from(page + 1 == total);
            pkt[11..13].copy_from_slice(&(page as u16).to_le_bytes());
            pkt[13..15].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
            pkt[PLUS_TOUCH_IMAGE_HEADER_LEN..PLUS_TOUCH_IMAGE_HEADER_LEN + chunk.len()]
                .copy_from_slice(chunk);
            pkt
        })
        .collect())
}

/// Decoded Stream Deck Plus touchscreen gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchEvent {
    ShortPress { x: u16, y: u16 },
    LongPress { x: u16, y: u16 },
    Drag { x: u16, y: u16, x_out: u16, y_out: u16 },
}

/// Decoded Stream Deck Input Report event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDeckInput {
    /// Pressed state of each physical key (plus Neo's 2 touch keys at the tail).
    Keys(Vec<bool>),
    /// Rotary encoder push states (`4` dials on Plus, `6` dials on Plus XL).
    DialPush(Vec<bool>),
    /// Rotary encoder signed turn deltas (positive = clockwise; `4` on Plus, `6` on Plus XL).
    DialTurn(Vec<i8>),
    /// Touchscreen tap / long-press / drag.
    Touch(TouchEvent),
}

/// Decode a raw Stream Deck HID Input Report (strictly requires Report ID `0x01` at `report[0]`).
#[must_use]
pub fn decode_input_report(
    model: StreamDeckModel,
    gen: StreamDeckGen,
    report: &[u8],
) -> Option<StreamDeckInput> {
    if report.len() < 2 || report[0] != 0x01 {
        return None;
    }

    if model.has_dials() {
        let ev_type = *report.get(1)?;
        return match ev_type {
            0x00 => {
                let count = model.key_count();
                if report.len() < 4 + count {
                    return None;
                }
                Some(StreamDeckInput::Keys(
                    report[4..4 + count].iter().map(|&b| b != 0).collect(),
                ))
            }
            0x02 => {
                if report.len() < 10 {
                    return None;
                }
                let kind = report[4];
                let x = u16::from_le_bytes([report[6], report[7]]);
                let y = u16::from_le_bytes([report[8], report[9]]);
                match kind {
                    1 => Some(StreamDeckInput::Touch(TouchEvent::ShortPress { x, y })),
                    2 => Some(StreamDeckInput::Touch(TouchEvent::LongPress { x, y })),
                    3 if report.len() >= 14 => {
                        let x_out = u16::from_le_bytes([report[10], report[11]]);
                        let y_out = u16::from_le_bytes([report[12], report[13]]);
                        Some(StreamDeckInput::Touch(TouchEvent::Drag {
                            x,
                            y,
                            x_out,
                            y_out,
                        }))
                    }
                    _ => None,
                }
            }
            0x03 => {
                let dials = model.dial_count();
                if report.len() < 5 + dials {
                    return None;
                }
                match report[4] {
                    0x00 => Some(StreamDeckInput::DialPush(
                        report[5..5 + dials].iter().map(|&b| b != 0).collect(),
                    )),
                    0x01 => Some(StreamDeckInput::DialTurn(
                        report[5..5 + dials].iter().map(|&b| b as i8).collect(),
                    )),
                    _ => None,
                }
            }
            _ => None,
        };
    }

    match gen {
        StreamDeckGen::Gen1Original => {
            let count = model.key_count();
            if report.len() < 1 + count {
                return None;
            }
            let mut keys = vec![false; count];
            for (wire_idx, &b) in report[1..1 + count].iter().enumerate() {
                let logical = flip_key_column(wire_idx, 5);
                if logical < count {
                    keys[logical] = b != 0;
                }
            }
            Some(StreamDeckInput::Keys(keys))
        }
        StreamDeckGen::Gen1Mini => {
            let count = model.key_count();
            if report.len() < 1 + count {
                return None;
            }
            Some(StreamDeckInput::Keys(
                report[1..1 + count].iter().map(|&b| b != 0).collect(),
            ))
        }
        StreamDeckGen::Gen2 | StreamDeckGen::Pedal => {
            let extra = if matches!(model, StreamDeckModel::Neo) {
                2
            } else {
                0
            };
            let total = model.key_count() + extra;
            if report.len() < 4 + total {
                return None;
            }
            Some(StreamDeckInput::Keys(
                report[4..4 + total].iter().map(|&b| b != 0).collect(),
            ))
        }
    }
}

/// Owned Elgato Stream Deck backend implementing Neuron's [`CapabilityBackend`] spine.
pub struct StreamDeckBackend {
    pub model: StreamDeckModel,
    pub gen: StreamDeckGen,
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl StreamDeckBackend {
    #[must_use]
    pub fn new(
        model: StreamDeckModel,
        max_output_len: Option<usize>,
        name: Option<String>,
        transport: Box<dyn Transport>,
    ) -> Self {
        let gen = model.resolve_generation(max_output_len);
        Self {
            model,
            gen,
            name,
            transport,
        }
    }

    pub fn set_brightness(&self, percent: u8) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_ELGATO))?;
        if let Some(pkt) = build_brightness_feature(self.gen, percent) {
            self.transport.set_feature(&pkt)?;
        }
        Ok(())
    }

    pub fn reset(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_ELGATO))?;
        if let Some(pkt) = build_reset_feature(self.gen) {
            self.transport.set_feature(&pkt)?;
        }
        Ok(())
    }

    pub fn write_key_image(&self, key_index: u8, image_bytes: &[u8]) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_ELGATO))?;
        if usize::from(key_index) >= self.model.key_count() {
            bail!(
                "Stream Deck key_index {key_index} out of bounds for {:?} ({} keys)",
                self.model,
                self.model.key_count()
            );
        }
        let packets = build_key_image_packets(self.gen, key_index, image_bytes)?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        for pkt in packets {
            self.transport.write_output(&pkt)?;
        }
        Ok(())
    }
}

impl CapabilityBackend for StreamDeckBackend {
    fn describe(&self) -> HardwareDescriptor {
        let (rows, cols) = self.model.key_grid();
        let mut capabilities = vec!["hid-input", "streamdeck-keys"];
        if !matches!(self.gen, StreamDeckGen::Pedal) {
            capabilities.push("lcd-keys");
        }
        if self.model.has_dials() {
            capabilities.push("rotary-dials");
        }
        if self.model.has_touch_strip() {
            capabilities.push("touch-strip");
        }
        HardwareDescriptor {
            dialect: "streamdeck",
            name: self.name.clone(),
            capabilities,
            zones: vec![ZoneGeometry::Matrix { rows, cols }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_shell_with_v2_internals_and_mini_32b_feature_reports() {
        assert_eq!(
            StreamDeckModel::Original.resolve_generation(Some(8191)),
            StreamDeckGen::Gen1Original
        );
        assert_eq!(
            StreamDeckModel::Original.resolve_generation(Some(1024)),
            StreamDeckGen::Gen2
        );
        assert_eq!(build_reset_feature(StreamDeckGen::Gen1Original).map(|v| v.len()), Some(17));
        assert_eq!(build_reset_feature(StreamDeckGen::Gen1Mini).map(|v| v.len()), Some(32));
        assert_eq!(build_brightness_feature(StreamDeckGen::Gen1Mini, 80).map(|v| v.len()), Some(32));
    }

    #[test]
    fn gen2_key_image_packetizer_chunks_with_exact_8b_header() -> Result<()> {
        let img = vec![0xABu8; 1500];
        let pkts = build_key_image_packets(StreamDeckGen::Gen2, 3, &img)?;
        assert_eq!(pkts.len(), 2);
        assert_eq!(pkts[0].len(), 1024);
        assert_eq!(&pkts[0][0..8], &[0x02, 0x07, 3, 0, 0xF8, 0x03, 0, 0]);
        assert_eq!(&pkts[1][0..8], &[0x02, 0x07, 3, 1, 0xE4, 0x01, 1, 0]);
        Ok(())
    }

    #[test]
    fn plus_and_plus_xl_dials_and_report_id_validation() {
        // Non-0x01 report ID must be rejected
        let bad = [0x02, 0x03, 0x05, 0x00, 0x01, 1, 0, 0, 0];
        assert_eq!(decode_input_report(StreamDeckModel::Plus, StreamDeckGen::Gen2, &bad), None);

        // Plus (4 dials)
        let dial_turn = [0x01, 0x03, 0x05, 0x00, 0x01, 2, 0xFE, 0, 1];
        assert_eq!(
            decode_input_report(StreamDeckModel::Plus, StreamDeckGen::Gen2, &dial_turn),
            Some(StreamDeckInput::DialTurn(vec![2, -2, 0, 1]))
        );

        // Plus XL (6 dials)
        let xl_turn = [0x01, 0x03, 0x07, 0x00, 0x01, 1, -1i8 as u8, 2, -2i8 as u8, 3, -3i8 as u8];
        assert_eq!(
            decode_input_report(StreamDeckModel::PlusXl, StreamDeckGen::Gen2, &xl_turn),
            Some(StreamDeckInput::DialTurn(vec![1, -1, 2, -2, 3, -3]))
        );
    }

    #[test]
    fn original_v1_mirrors_key_columns_on_input() {
        let mut rep = [0u8; 16];
        rep[0] = 0x01;
        rep[1] = 1;
        let decoded = decode_input_report(
            StreamDeckModel::Original,
            StreamDeckGen::Gen1Original,
            &rep,
        );
        let Some(StreamDeckInput::Keys(keys)) = decoded else {
            assert_eq!(true, false, "expected Keys");
            return;
        };
        assert!(keys[4]);
        assert!(!keys[0]);
    }
}
