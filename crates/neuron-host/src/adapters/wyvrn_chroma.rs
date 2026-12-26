// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Binary codec and frame player for Razer `.chroma` animation files.
//!
//! Format verified against `razerofficial/CChromaEditor` (`Animation1D.cpp`,
//! `Animation2D.cpp`, `ChromaSDKPlugin.cpp`) and `moeilijk/WyvrnChroma`:
//!
//! - 10-byte packed little-endian header:
//!   - `[0..4]`: `version: i32` (must equal `1`)
//!   - `[4]`: `device_type: u8` (`0` = 1D, `1` = 2D)
//!   - `[5]`: `device: u8` (scoped to `device_type`)
//!   - `[6..10]`: `frame_count: u32` (`> 0`)
//! - `frame_count` sequential frames, each `4 + 4 * led_count` bytes:
//!   - `[+0..+4]`: `duration: f32` LE in seconds (SDK clamps `< 0.033` to `0.033`)
//!   - `[+4..]`: `led_count` × `u32` LE `COLORREF` (`0x00BBGGRR`)

#![forbid(unsafe_code)]

use std::fmt;

use crate::api::SurfaceKind;
use crate::arbiter::Rgb;

/// Expected `.chroma` file format version (`ANIMATION_VERSION` in `CChromaEditor`).
pub const CHROMA_ANIMATION_VERSION: i32 = 1;

/// Header byte length (`i32` version + `u8` type + `u8` device + `u32` frame count).
pub const CHROMA_HEADER_LEN: usize = 10;

/// Minimum frame duration enforced by `ChromaSDKPlugin::OpenAnimationFromMemory` (~30 FPS).
pub const MIN_FRAME_DURATION_SECS: f32 = 0.033;

/// Defensive cap on frame count when decoding untrusted `.chroma` files (~5.5 min @ 30 FPS).
pub const MAX_CHROMA_FRAMES: usize = 10_000;

/// Defensive cap on `.chroma` file size (16 MiB).
pub const MAX_CHROMA_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Device layout encoded inside a `.chroma` animation header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromaDevice {
    /// 1D (`type=0, dev=0`): 1 × 5 LEDs.
    ChromaLink,
    /// 1D (`type=0, dev=1`): 1 × 5 LEDs.
    Headset,
    /// 1D (`type=0, dev=2`): 1 × 15 LEDs.
    Mousepad,
    /// 2D (`type=1, dev=0`): 6 × 22 LEDs (132).
    Keyboard,
    /// 2D (`type=1, dev=1`): 4 × 5 LEDs (20).
    Keypad,
    /// 2D (`type=1, dev=2`): 9 × 7 LEDs (63).
    Mouse,
    /// 2D (`type=1, dev=3`): 8 × 24 LEDs (192).
    KeyboardExtended,
}

impl ChromaDevice {
    /// Decode `(device_type, device)` header bytes into a [`ChromaDevice`].
    pub fn from_header_bytes(device_type: u8, device: u8) -> Option<Self> {
        match (device_type, device) {
            (0, 0) => Some(Self::ChromaLink),
            (0, 1) => Some(Self::Headset),
            (0, 2) => Some(Self::Mousepad),
            (1, 0) => Some(Self::Keyboard),
            (1, 1) => Some(Self::Keypad),
            (1, 2) => Some(Self::Mouse),
            (1, 3) => Some(Self::KeyboardExtended),
            _ => None,
        }
    }

    /// Encode this device back to `(device_type, device)` header bytes.
    pub fn to_header_bytes(self) -> (u8, u8) {
        match self {
            Self::ChromaLink => (0, 0),
            Self::Headset => (0, 1),
            Self::Mousepad => (0, 2),
            Self::Keyboard => (1, 0),
            Self::Keypad => (1, 1),
            Self::Mouse => (1, 2),
            Self::KeyboardExtended => (1, 3),
        }
    }

    /// Parse a device category name (case-insensitive) from `WYVRN.config` (`Stop_Category` or
    /// effect filename suffix after the last `_`).
    pub fn from_category_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "chromalink" => Some(Self::ChromaLink),
            "headset" => Some(Self::Headset),
            "mousepad" => Some(Self::Mousepad),
            "keyboard" => Some(Self::Keyboard),
            "keyboardextended" => Some(Self::KeyboardExtended),
            "keypad" => Some(Self::Keypad),
            "mouse" => Some(Self::Mouse),
            _ => None,
        }
    }

    /// Infer the WYVRN category key used for per-category idle/stop state (folds
    /// `KeyboardExtended` into `Keyboard`, matching `WYVRN.config`'s 6 categories).
    pub fn category(self) -> ChromaCategory {
        match self {
            Self::ChromaLink => ChromaCategory::ChromaLink,
            Self::Headset => ChromaCategory::Headset,
            Self::Mousepad => ChromaCategory::Mousepad,
            Self::Keyboard | Self::KeyboardExtended => ChromaCategory::Keyboard,
            Self::Keypad => ChromaCategory::Keypad,
            Self::Mouse => ChromaCategory::Mouse,
        }
    }

    /// Grid dimensions `(rows, cols)`. 1D devices report `(1, led_count)`.
    pub fn dimensions(self) -> (usize, usize) {
        match self {
            Self::ChromaLink | Self::Headset => (1, 5),
            Self::Mousepad => (1, 15),
            Self::Keyboard => (6, 22),
            Self::Keypad => (4, 5),
            Self::Mouse => (9, 7),
            Self::KeyboardExtended => (8, 24),
        }
    }

    /// Total LED count per frame (`rows * cols`).
    pub fn led_count(self) -> usize {
        let (r, c) = self.dimensions();
        r * c
    }

    /// True if this is a 2D matrix device.
    pub fn is_2d(self) -> bool {
        matches!(
            self,
            Self::Keyboard | Self::Keypad | Self::Mouse | Self::KeyboardExtended
        )
    }
}

/// The 6 device categories used by `WYVRN.config` (`Stop_Category`, per-category `Idle`, and
/// per-category priority/push stacks).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromaCategory {
    ChromaLink,
    Headset,
    Keyboard,
    Keypad,
    Mouse,
    Mousepad,
}

impl ChromaCategory {
    /// All 6 categories in canonical order.
    pub const ALL: [Self; 6] = [
        Self::ChromaLink,
        Self::Headset,
        Self::Keyboard,
        Self::Keypad,
        Self::Mouse,
        Self::Mousepad,
    ];

    /// Parse a category string case-insensitively.
    pub fn from_name(name: &str) -> Option<Self> {
        ChromaDevice::from_category_name(name).map(ChromaDevice::category)
    }

    /// Infer category from a `Chroma_Effect` stem suffix after the last `_`.
    pub fn from_effect_stem(stem: &str) -> Option<Self> {
        let (_, suffix) = stem.rsplit_once('_')?;
        Self::from_name(suffix)
    }

    /// Map to Neuron's [`SurfaceKind`].
    pub fn to_surface_kind(self) -> SurfaceKind {
        match self {
            Self::ChromaLink => SurfaceKind::Generic,
            Self::Headset => SurfaceKind::Headset,
            Self::Keyboard => SurfaceKind::Keyboard,
            Self::Keypad => SurfaceKind::Keypad,
            Self::Mouse => SurfaceKind::Mouse,
            Self::Mousepad => SurfaceKind::Mousepad,
        }
    }
}

/// Errors produced when decoding a `.chroma` binary stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChromaDecodeError {
    TooLarge(usize),
    TooShort { expected: usize, actual: usize },
    UnsupportedVersion(i32),
    UnknownDevice { device_type: u8, device: u8 },
    InvalidFrameCount(u32),
    TooManyFrames(usize),
    LengthOverflow,
}

impl fmt::Display for ChromaDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, ".chroma payload too large ({n} bytes)"),
            Self::TooShort { expected, actual } => {
                write!(f, ".chroma payload truncated: need {expected} bytes, got {actual}")
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported .chroma version {v} (expected 1)"),
            Self::UnknownDevice { device_type, device } => {
                write!(f, "unknown .chroma device ({device_type}, {device})")
            }
            Self::InvalidFrameCount(n) => write!(f, "invalid .chroma frame count ({n})"),
            Self::TooManyFrames(n) => write!(f, ".chroma frame count {n} exceeds limit {MAX_CHROMA_FRAMES}"),
            Self::LengthOverflow => write!(f, ".chroma frame byte length overflow"),
        }
    }
}

impl std::error::Error for ChromaDecodeError {}

/// One decoded animation frame.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromaFrame {
    /// Duration in seconds (clamped to `>= MIN_FRAME_DURATION_SECS`).
    pub duration_secs: f32,
    /// Row-major (2D) or linear (1D) RGB pixels decoded from `COLORREF` (`0x00BBGGRR`).
    pub colors: Vec<Rgb>,
}

/// A decoded `.chroma` animation.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromaAnimation {
    pub device: ChromaDevice,
    pub frames: Vec<ChromaFrame>,
    /// Cumulative end timestamps (seconds, f64 to avoid precision stall on long animations).
    frame_ends: Vec<f64>,
    total_duration_secs: f64,
}

impl ChromaAnimation {
    /// Decode a `.chroma` binary buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self, ChromaDecodeError> {
        if bytes.len() > MAX_CHROMA_FILE_BYTES {
            return Err(ChromaDecodeError::TooLarge(bytes.len()));
        }
        if bytes.len() < CHROMA_HEADER_LEN {
            return Err(ChromaDecodeError::TooShort {
                expected: CHROMA_HEADER_LEN,
                actual: bytes.len(),
            });
        }

        let version = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if version != CHROMA_ANIMATION_VERSION {
            return Err(ChromaDecodeError::UnsupportedVersion(version));
        }

        let device_type = bytes[4];
        let device_sub = bytes[5];
        let device = ChromaDevice::from_header_bytes(device_type, device_sub)
            .ok_or(ChromaDecodeError::UnknownDevice { device_type, device: device_sub })?;

        let raw_frames = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        if raw_frames == 0 {
            return Err(ChromaDecodeError::InvalidFrameCount(raw_frames));
        }
        let frame_count = raw_frames as usize;
        if frame_count > MAX_CHROMA_FRAMES {
            return Err(ChromaDecodeError::TooManyFrames(frame_count));
        }

        let led_count = device.led_count();
        let frame_bytes = led_count
            .checked_mul(4)
            .and_then(|n| n.checked_add(4))
            .ok_or(ChromaDecodeError::LengthOverflow)?;
        let expected = frame_count
            .checked_mul(frame_bytes)
            .and_then(|n| n.checked_add(CHROMA_HEADER_LEN))
            .ok_or(ChromaDecodeError::LengthOverflow)?;
        if bytes.len() < expected {
            return Err(ChromaDecodeError::TooShort { expected, actual: bytes.len() });
        }

        let mut frames = Vec::with_capacity(frame_count);
        let mut frame_ends = Vec::with_capacity(frame_count);
        let mut elapsed = 0.0_f64;
        let mut cursor = CHROMA_HEADER_LEN;

        for _ in 0..frame_count {
            let raw_dur = f32::from_le_bytes([
                bytes[cursor],
                bytes[cursor + 1],
                bytes[cursor + 2],
                bytes[cursor + 3],
            ]);
            cursor += 4;
            let duration_secs = if raw_dur.is_finite() && raw_dur >= MIN_FRAME_DURATION_SECS {
                raw_dur.min(3600.0)
            } else {
                MIN_FRAME_DURATION_SECS
            };
            let mut colors = Vec::with_capacity(led_count);
            for _ in 0..led_count {
                let word = u32::from_le_bytes([
                    bytes[cursor],
                    bytes[cursor + 1],
                    bytes[cursor + 2],
                    bytes[cursor + 3],
                ]);
                cursor += 4;
                colors.push(colorref_to_rgb(word));
            }
            elapsed += f64::from(duration_secs);
            frame_ends.push(elapsed);
            frames.push(ChromaFrame { duration_secs, colors });
        }

        Ok(Self {
            device,
            frames,
            frame_ends,
            total_duration_secs: elapsed,
        })
    }

    /// Construct an animation programmatically (useful for tests and synthetic fixtures).
    pub fn from_frames(device: ChromaDevice, mut frames: Vec<ChromaFrame>) -> Option<Self> {
        if frames.is_empty() || frames.len() > MAX_CHROMA_FRAMES {
            return None;
        }
        let led_count = device.led_count();
        let mut frame_ends = Vec::with_capacity(frames.len());
        let mut elapsed = 0.0_f64;
        for f in &mut frames {
            if f.colors.len() != led_count {
                return None;
            }
            let d = if f.duration_secs.is_finite() && f.duration_secs >= MIN_FRAME_DURATION_SECS {
                f.duration_secs.min(3600.0)
            } else {
                MIN_FRAME_DURATION_SECS
            };
            f.duration_secs = d;
            elapsed += f64::from(d);
            frame_ends.push(elapsed);
        }
        Some(Self {
            device,
            frames,
            frame_ends,
            total_duration_secs: elapsed,
        })
    }

    /// Encode back to the `.chroma` v1 binary format.
    pub fn encode(&self) -> Vec<u8> {
        let led_count = self.device.led_count();
        let cap = CHROMA_HEADER_LEN + self.frames.len() * (4 + led_count * 4);
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&CHROMA_ANIMATION_VERSION.to_le_bytes());
        let (dev_type, dev_sub) = self.device.to_header_bytes();
        out.push(dev_type);
        out.push(dev_sub);
        out.extend_from_slice(&(self.frames.len() as u32).to_le_bytes());
        for frame in &self.frames {
            out.extend_from_slice(&frame.duration_secs.to_le_bytes());
            for &c in &frame.colors {
                out.extend_from_slice(&rgb_to_colorref(c).to_le_bytes());
            }
        }
        out
    }

    /// Total duration of one pass in seconds.
    pub fn total_duration_secs(&self) -> f32 {
        self.total_duration_secs as f32
    }

    /// Grid dimensions `(rows, cols)` of this animation.
    pub fn dimensions(&self) -> (usize, usize) {
        self.device.dimensions()
    }

    /// Return the frame index at `elapsed_secs` (matching `WyvrnChroma`'s `ChromaPlayer`).
    pub fn frame_index_at(&self, elapsed_secs: f32, looping: bool) -> usize {
        let count = self.frames.len();
        if count <= 1 {
            return 0;
        }
        if !looping && elapsed_secs == f32::INFINITY {
            return count - 1;
        }
        if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
            return 0;
        }
        if self.total_duration_secs <= 0.0 {
            return if looping { 0 } else { count - 1 };
        }
        let elapsed = f64::from(elapsed_secs);
        let t = if elapsed >= self.total_duration_secs {
            if !looping {
                return count - 1;
            }
            elapsed % self.total_duration_secs
        } else {
            elapsed
        };
        // Binary search on cumulative frame end timestamps.
        let idx = self.frame_ends.partition_point(|&end| end <= t);
        idx.min(count - 1)
    }

    /// Whether a non-looping playback has finished at `elapsed_secs`.
    pub fn is_finished(&self, elapsed_secs: f32, looping: bool) -> bool {
        !looping && (!elapsed_secs.is_finite() || f64::from(elapsed_secs) >= self.total_duration_secs)
    }

    /// Sample frame at `elapsed_secs`, resampled (if needed) to `(dst_rows, dst_cols)`.
    pub fn sample_resampled(
        &self,
        elapsed_secs: f32,
        looping: bool,
        dst_rows: usize,
        dst_cols: usize,
    ) -> Vec<Rgb> {
        let idx = self.frame_index_at(elapsed_secs, looping);
        let frame = &self.frames[idx];
        let (src_rows, src_cols) = self.device.dimensions();
        resample_grid(&frame.colors, src_rows, src_cols, dst_rows, dst_cols)
    }

    /// Sample frame at `elapsed_secs`, projecting into `out` using topology-aware resampling
    /// ([`ProjectionMode::Area2D`], [`ProjectionMode::ColumnEnergy1D`], or
    /// [`ProjectionMode::DominantAccent`]). Reuses `out`'s allocation.
    pub fn sample_projected_into(
        &self,
        elapsed_secs: f32,
        looping: bool,
        dst_rows: usize,
        dst_cols: usize,
        out: &mut Vec<Rgb>,
    ) {
        let idx = self.frame_index_at(elapsed_secs, looping);
        let frame = &self.frames[idx];
        let (src_rows, src_cols) = self.device.dimensions();
        project_grid_into(&frame.colors, src_rows, src_cols, dst_rows, dst_cols, out);
    }
}

/// Decode a Windows `COLORREF` (`0x00BBGGRR`, upper byte ignored) to [`Rgb`].
#[inline]
pub fn colorref_to_rgb(word: u32) -> Rgb {
    Rgb((word & 0xFF) as u8, ((word >> 8) & 0xFF) as u8, ((word >> 16) & 0xFF) as u8)
}

/// Encode [`Rgb`] to a Windows `COLORREF` (`0x00BBGGRR`).
#[inline]
pub fn rgb_to_colorref(c: Rgb) -> u32 {
    u32::from(c.0) | (u32::from(c.1) << 8) | (u32::from(c.2) << 16)
}

/// Nearest-neighbor 2D/1D grid resampling (`8×24 -> 6×22`, `1×15 -> 1×20`, etc.), matching
/// `WyvrnChroma`'s `ChromaGrid` formula.
pub fn resample_grid(
    src: &[Rgb],
    src_rows: usize,
    src_cols: usize,
    dst_rows: usize,
    dst_cols: usize,
) -> Vec<Rgb> {
    let Some(dst_len) = dst_rows.checked_mul(dst_cols) else {
        return Vec::new();
    };
    if dst_len == 0 {
        return Vec::new();
    }
    if src_rows == dst_rows && src_cols == dst_cols && src.len() == dst_len {
        return src.to_vec();
    }
    if src.is_empty() || src_rows == 0 || src_cols == 0 {
        return vec![Rgb(0, 0, 0); dst_len];
    }

    let mut out = Vec::with_capacity(dst_len);
    for dr in 0..dst_rows {
        let sr = nearest_axis(dr, dst_rows, src_rows);
        for dc in 0..dst_cols {
            let sc = nearest_axis(dc, dst_cols, src_cols);
            let Some(sidx) = sr.checked_mul(src_cols).and_then(|o| o.checked_add(sc)) else {
                out.push(Rgb(0, 0, 0));
                continue;
            };
            out.push(src.get(sidx).copied().unwrap_or(Rgb(0, 0, 0)));
        }
    }
    out
}

#[inline]
fn nearest_axis(dst_idx: usize, dst_extent: usize, src_extent: usize) -> usize {
    if src_extent <= 1 || dst_extent <= 1 {
        return 0;
    }
    let ratio = (dst_idx as f64) * ((src_extent - 1) as f64) / ((dst_extent - 1) as f64);
    let rounded = ratio.round();
    if rounded <= 0.0 {
        0
    } else {
        (rounded as usize).min(src_extent - 1)
    }
}

/// Topology-aware projection mode selected automatically by source/destination geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionMode {
    /// Area/box average when downsampling and bilinear interpolation when upsampling (2D -> 2D).
    Area2D,
    /// Luminance-weighted full-height collapse across all source rows (2D -> 1D ambient strips).
    ColumnEnergy1D,
    /// Perceptual luma * chroma-spread weighted accent color (any -> 1x1 logo / single LED).
    DominantAccent,
}

/// Select the best [`ProjectionMode`] for `(src_rows, src_cols) -> (dst_rows, dst_cols)`.
#[must_use]
pub fn choose_projection(
    src_rows: usize,
    _src_cols: usize,
    dst_rows: usize,
    dst_cols: usize,
) -> ProjectionMode {
    if dst_rows == 1 && dst_cols == 1 {
        ProjectionMode::DominantAccent
    } else if dst_rows == 1 && src_rows > 1 {
        ProjectionMode::ColumnEnergy1D
    } else {
        ProjectionMode::Area2D
    }
}

/// Extract the dominant perceptual accent color from `src` (weighted by luminance and chroma
/// spread, ignoring pure black). Zero heap allocations.
#[must_use]
pub fn dominant_accent(src: &[Rgb]) -> Rgb {
    let mut peak_score = 0.0_f32;
    for &c in src {
        if c == Rgb(0, 0, 0) {
            continue;
        }
        let r = f32::from(c.0);
        let g = f32::from(c.1);
        let b = f32::from(c.2);
        let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let spread = (max_c - min_c) / 255.0;
        let score = luma * (0.35 + 0.65 * spread);
        if score > peak_score {
            peak_score = score;
        }
    }
    if peak_score <= 1e-4 {
        return Rgb(0, 0, 0);
    }
    let threshold = peak_score * 0.25;
    let mut rw = 0.0_f32;
    let mut gw = 0.0_f32;
    let mut bw = 0.0_f32;
    let mut wt = 0.0_f32;
    for &c in src {
        if c == Rgb(0, 0, 0) {
            continue;
        }
        let r = f32::from(c.0);
        let g = f32::from(c.1);
        let b = f32::from(c.2);
        let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let spread = (max_c - min_c) / 255.0;
        let score = luma * (0.35 + 0.65 * spread);
        if score >= threshold {
            rw += r * score;
            gw += g * score;
            bw += b * score;
            wt += score;
        }
    }
    if wt <= 1e-4 {
        Rgb(0, 0, 0)
    } else {
        Rgb(
            (rw / wt).round().clamp(0.0, 255.0) as u8,
            (gw / wt).round().clamp(0.0, 255.0) as u8,
            (bw / wt).round().clamp(0.0, 255.0) as u8,
        )
    }
}

/// Topology-aware grid projection into a caller-supplied buffer `out`.
/// Fast-paths exact-dimension copies, uses [`dominant_accent`] for `1x1` zones,
/// luminance-weighted full-height collapse for `2D -> 1D` strips, and area/bilinear resampling
/// for `2D -> 2D` matrices.
pub fn project_grid_into(
    src: &[Rgb],
    src_rows: usize,
    src_cols: usize,
    dst_rows: usize,
    dst_cols: usize,
    out: &mut Vec<Rgb>,
) {
    out.clear();
    let Some(dst_len) = dst_rows.checked_mul(dst_cols) else {
        return;
    };
    if dst_len == 0 {
        return;
    }
    if src_rows == dst_rows && src_cols == dst_cols && src.len() == dst_len {
        out.extend_from_slice(src);
        return;
    }
    if src.is_empty() || src_rows == 0 || src_cols == 0 {
        out.resize(dst_len, Rgb(0, 0, 0));
        return;
    }
    out.reserve(dst_len);
    match choose_projection(src_rows, src_cols, dst_rows, dst_cols) {
        ProjectionMode::DominantAccent => {
            out.push(dominant_accent(src));
        }
        ProjectionMode::ColumnEnergy1D => {
            let scale_c = (src_cols as f32) / (dst_cols as f32);
            for dc in 0..dst_cols {
                let c0 = (dc as f32) * scale_c;
                let c1 = ((dc + 1) as f32) * scale_c;
                let sc_start = (c0.floor() as usize).min(src_cols - 1);
                let sc_end = (c1.ceil() as usize).clamp(sc_start + 1, src_cols);
                let mut rw = 0.0_f32;
                let mut gw = 0.0_f32;
                let mut bw = 0.0_f32;
                let mut wt = 0.0_f32;
                for sr in 0..src_rows {
                    for sc in sc_start..sc_end {
                        let ov_c = (((sc + 1) as f32).min(c1) - (sc as f32).max(c0)).max(0.0);
                        let px = src.get(sr * src_cols + sc).copied().unwrap_or(Rgb(0, 0, 0));
                        let r = f32::from(px.0);
                        let g = f32::from(px.1);
                        let b = f32::from(px.2);
                        let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
                        // Weight active/bright cells strongly so WASD/ability flashes on rows 1..5
                        // shine onto 1D ambient strips instead of washing out against black keys.
                        let w = ov_c * (0.04 + 0.96 * luma);
                        rw += r * w;
                        gw += g * w;
                        bw += b * w;
                        wt += w;
                    }
                }
                if wt <= 1e-4 {
                    out.push(Rgb(0, 0, 0));
                } else {
                    out.push(Rgb(
                        (rw / wt).round().clamp(0.0, 255.0) as u8,
                        (gw / wt).round().clamp(0.0, 255.0) as u8,
                        (bw / wt).round().clamp(0.0, 255.0) as u8,
                    ));
                }
            }
        }
        ProjectionMode::Area2D => {
            let scale_r = (src_rows as f32) / (dst_rows as f32);
            let scale_c = (src_cols as f32) / (dst_cols as f32);
            for dr in 0..dst_rows {
                let r0 = (dr as f32) * scale_r;
                let r1 = ((dr + 1) as f32) * scale_r;
                for dc in 0..dst_cols {
                    let c0 = (dc as f32) * scale_c;
                    let c1 = ((dc + 1) as f32) * scale_c;
                    if scale_r >= 1.0 || scale_c >= 1.0 {
                        // Area box filter on downsampling axes (prevents dropped flashes/aliasing).
                        let sr_start = (r0.floor() as usize).min(src_rows - 1);
                        let sr_end = (r1.ceil() as usize).clamp(sr_start + 1, src_rows);
                        let sc_start = (c0.floor() as usize).min(src_cols - 1);
                        let sc_end = (c1.ceil() as usize).clamp(sc_start + 1, src_cols);
                        let mut rw = 0.0_f32;
                        let mut gw = 0.0_f32;
                        let mut bw = 0.0_f32;
                        let mut wt = 0.0_f32;
                        for sr in sr_start..sr_end {
                            let ov_r = (((sr + 1) as f32).min(r1) - (sr as f32).max(r0)).max(0.0);
                            for sc in sc_start..sc_end {
                                let ov_c = (((sc + 1) as f32).min(c1) - (sc as f32).max(c0)).max(0.0);
                                let w = ov_r * ov_c;
                                let px = src.get(sr * src_cols + sc).copied().unwrap_or(Rgb(0, 0, 0));
                                rw += f32::from(px.0) * w;
                                gw += f32::from(px.1) * w;
                                bw += f32::from(px.2) * w;
                                wt += w;
                            }
                        }
                        if wt <= 1e-4 {
                            out.push(Rgb(0, 0, 0));
                        } else {
                            out.push(Rgb(
                                (rw / wt).round().clamp(0.0, 255.0) as u8,
                                (gw / wt).round().clamp(0.0, 255.0) as u8,
                                (bw / wt).round().clamp(0.0, 255.0) as u8,
                            ));
                        }
                    } else {
                        // Bilinear interpolation when upsampling on both axes.
                        let fy = (((dr as f32) + 0.5) * scale_r - 0.5).clamp(0.0, (src_rows - 1) as f32);
                        let fx = (((dc as f32) + 0.5) * scale_c - 0.5).clamp(0.0, (src_cols - 1) as f32);
                        let y0 = fy.floor() as usize;
                        let x0 = fx.floor() as usize;
                        let y1 = (y0 + 1).min(src_rows - 1);
                        let x1 = (x0 + 1).min(src_cols - 1);
                        let ty = fy - (y0 as f32);
                        let tx = fx - (x0 as f32);
                        let c00 = src.get(y0 * src_cols + x0).copied().unwrap_or(Rgb(0, 0, 0));
                        let c10 = src.get(y0 * src_cols + x1).copied().unwrap_or(Rgb(0, 0, 0));
                        let c01 = src.get(y1 * src_cols + x0).copied().unwrap_or(Rgb(0, 0, 0));
                        let c11 = src.get(y1 * src_cols + x1).copied().unwrap_or(Rgb(0, 0, 0));
                        let bilerp = |v00: u8, v10: u8, v01: u8, v11: u8| -> u8 {
                            let top = f32::from(v00) * (1.0 - tx) + f32::from(v10) * tx;
                            let bot = f32::from(v01) * (1.0 - tx) + f32::from(v11) * tx;
                            (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8
                        };
                        out.push(Rgb(
                            bilerp(c00.0, c10.0, c01.0, c11.0),
                            bilerp(c00.1, c10.1, c01.1, c11.1),
                            bilerp(c00.2, c10.2, c01.2, c11.2),
                        ));
                    }
                }
            }
        }
    }
}

/// Linear RGB crossfade (`t = 0.0` → `from`, `t = 1.0` → `to`).
pub fn blend_frames(from: &[Rgb], to: &[Rgb], t: f32) -> Vec<Rgb> {
    let alpha = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    let inv = 1.0 - alpha;
    let len = from.len().max(to.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let a = from.get(i).copied().unwrap_or(Rgb(0, 0, 0));
        let b = to.get(i).copied().unwrap_or(Rgb(0, 0, 0));
        out.push(Rgb((f32::from(a.0) * inv + f32::from(b.0) * alpha).round() as u8, (f32::from(a.1) * inv + f32::from(b.1) * alpha).round() as u8, (f32::from(a.2) * inv + f32::from(b.2) * alpha).round() as u8));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_sample_file_sizes_match_all_seven_devices() {
        let cases = [
            (ChromaDevice::ChromaLink, 1usize, 34usize),
            (ChromaDevice::Headset, 1, 34),
            (ChromaDevice::Mousepad, 1, 74),
            (ChromaDevice::Keyboard, 1, 542),
            (ChromaDevice::Keypad, 1, 94),
            (ChromaDevice::Mouse, 1, 266),
            (ChromaDevice::KeyboardExtended, 300, 231_610),
        ];
        for (dev, frame_count, expected_bytes) in cases {
            let frames = (0..frame_count)
                .map(|i| ChromaFrame {
                    duration_secs: if frame_count == 300 { 0.033 } else { 0.1 },
                    colors: vec![
                        Rgb((i & 0xFF) as u8, 0x40, 0x80);
                        dev.led_count()
                    ],
                })
                .collect();
            let anim = ChromaAnimation::from_frames(dev, frames).unwrap();
            let encoded = anim.encode();
            assert_eq!(encoded.len(), expected_bytes, "size mismatch for {dev:?}");
            let decoded = ChromaAnimation::decode(&encoded).unwrap();
            assert_eq!(decoded.device, dev);
            assert_eq!(decoded.frames.len(), frame_count);
            assert_eq!(decoded.frames[0].colors[0], Rgb(0, 0x40, 0x80 ));
        }
    }

    #[test]
    fn colorref_decodes_bgr_and_ignores_high_byte() {
        assert_eq!(colorref_to_rgb(0x00_33_22_11), Rgb(0x11, 0x22, 0x33 ));
        assert_eq!(colorref_to_rgb(0x01_FF_80_10), Rgb(0x10, 0x80, 0xFF ));
        assert_eq!(rgb_to_colorref(Rgb(0x11, 0x22, 0x33 )), 0x00_33_22_11);
    }

    #[test]
    fn duration_below_30fps_clamps_to_033s() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&1_i32.to_le_bytes());
        raw.push(0); // 1D
        raw.push(0); // ChromaLink (5 LEDs)
        raw.extend_from_slice(&1_u32.to_le_bytes());
        raw.extend_from_slice(&0.001_f32.to_le_bytes());
        for _ in 0..5 {
            raw.extend_from_slice(&0x0000_00FF_u32.to_le_bytes());
        }
        let anim = ChromaAnimation::decode(&raw).unwrap();
        assert!((anim.frames[0].duration_secs - MIN_FRAME_DURATION_SECS).abs() < 1e-6);
    }

    #[test]
    fn playback_index_handles_oneshot_and_loop() {
        let frames = vec![
            ChromaFrame { duration_secs: 0.1, colors: vec![Rgb(0, 0, 0); 5] },
            ChromaFrame { duration_secs: 0.2, colors: vec![Rgb(0, 0, 0); 5] },
            ChromaFrame { duration_secs: 0.1, colors: vec![Rgb(0, 0, 0); 5] },
        ];
        let anim = ChromaAnimation::from_frames(ChromaDevice::ChromaLink, frames).unwrap();
        assert_eq!(anim.frame_index_at(0.0, false), 0);
        assert_eq!(anim.frame_index_at(0.05, false), 0);
        assert_eq!(anim.frame_index_at(0.15, false), 1);
        assert_eq!(anim.frame_index_at(0.35, false), 2);
        assert_eq!(anim.frame_index_at(1.0, false), 2);
        assert!(anim.is_finished(0.4, false));
        assert!(!anim.is_finished(0.4, true));
        assert_eq!(anim.frame_index_at(0.45, true), 0);
        assert_eq!(anim.frame_index_at(0.55, true), 1);
    }

    #[test]
    fn resample_8x24_to_6x22_preserves_corners() {
        let mut src = vec![Rgb(0, 0, 0); 8 * 24];
        src[0] = Rgb(255, 0, 0 );
        src[23] = Rgb(0, 255, 0 );
        src[7 * 24] = Rgb(0, 0, 255 );
        src[7 * 24 + 23] = Rgb(255, 255, 255 );
        let dst = resample_grid(&src, 8, 24, 6, 22);
        assert_eq!(dst.len(), 6 * 22);
        assert_eq!(dst[0], Rgb(255, 0, 0 ));
        assert_eq!(dst[21], Rgb(0, 255, 0 ));
        assert_eq!(dst[5 * 22], Rgb(0, 0, 255 ));
        assert_eq!(dst[5 * 22 + 21], Rgb(255, 255, 255 ));
    }

    #[test]
    fn rejects_bad_version_and_truncation() {
        let mut raw = [0u8; 34];
        raw[0..4].copy_from_slice(&2_i32.to_le_bytes());
        assert_eq!(ChromaAnimation::decode(&raw), Err(ChromaDecodeError::UnsupportedVersion(2)));
        assert!(matches!(
            ChromaAnimation::decode(&raw[..8]),
            Err(ChromaDecodeError::TooShort { expected: 10, actual: 8 })
        ));
    }

    #[test]
    fn column_energy_1d_captures_wasd_rows_not_just_row_zero() {
        // 6x22 keyboard where row 0 is completely black and row 2 col 3 (W key) is bright cyan.
        let mut kb = vec![Rgb(0, 0, 0); 6 * 22];
        kb[2 * 22 + 3] = Rgb(0, 220, 255);
        let mut strip = Vec::new();
        project_grid_into(&kb, 6, 22, 1, 11, &mut strip);
        assert_eq!(strip.len(), 11);
        // Column 3 maps to strip LED 1 (cols 2..4); must be lit instead of dead row-0 black!
        assert!(strip[1].2 > 100, "1D strip must capture row-2 flash, got {:?}", strip[1]);
    }

    #[test]
    fn dominant_accent_ignores_dead_top_left_corner_on_1x1_surface() {
        let mut kb = vec![Rgb(0, 0, 0); 6 * 22];
        // (0,0) is dead black, center has vivid purple
        kb[3 * 22 + 10] = Rgb(180, 60, 240);
        let mut single = Vec::new();
        project_grid_into(&kb, 6, 22, 1, 1, &mut single);
        assert_eq!(single, vec![Rgb(180, 60, 240)]);
    }

    mod chroma_props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            #[test]
            fn project_grid_into_never_panics_for_any_dimensions(
                sr in 0usize..=16,
                sc in 0usize..=24,
                dr in 0usize..=16,
                dc in 0usize..=24,
                fill in any::<(u8, u8, u8)>(),
            ) {
                let src = vec![Rgb(fill.0, fill.1, fill.2); sr * sc];
                let mut out = Vec::new();
                project_grid_into(&src, sr, sc, dr, dc, &mut out);
                prop_assert_eq!(out.len(), dr * dc);
            }
        }

        #[test]
        fn project_grid_into_returns_empty_on_overflowing_dst_dims() {
            let src = vec![Rgb(1, 2, 3)];
            let mut out = vec![Rgb(9, 9, 9)];
            project_grid_into(&src, 1, 1, usize::MAX, 2, &mut out);
            assert!(out.is_empty());
        }
    }
}
