// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Razer WYVRN protocol adapter — pure state machine, wire codec, config engine, and catalog.
//!
//! Covers:
//! - Shared-memory UTF-16LE event ring buffer (`Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}`,
//!   100 slots × `0x8008` bytes, 1-indexed `u32` write counter at `0x0`, verified against
//!   `Aurora-RGB/Aurora#297` `ChromaEventReader.cs` and `WyvrnOfficial/RazerSensa_DevKit`).
//! - `v1` and legacy semicolon-delimited wire records (`load`, `unload`, `play`, `stop`).
//! - `SetEventName` parameter grammar (`;fallback=`, `;hotkeys=`, `;hotkey_cooldown=`,
//!   `@ClearHotkeys`, `_Chroma`/`_Haptic` channel suffixes, empty-string haptic stop).
//! - `WYVRN.config` (`Synesthesia.GameConfiguration`) case-insensitive loader, `AliasEvents`,
//!   `Groups`, `ExternalCommands`, regex `FallbackCommands`, `Interrupts_Commands`.
//! - Full Chroma RGB playback (`Idle`, `Loop`, `Interrupt`, `OnlyWhenIdle`, `Priority`, `Push`
//!   pause/resume stack, `Crossfade`, `Stop_*`, and keyboard-only `Hotkeys` overlay with
//!   animation-frame-counted cooldowns) pushing into [`HostApi`] at `band::SESSION`.
//! - Lockstep Sensa HD haptics playback via [`super::wyvrn_haps::HapticMixer`].
//! - Read-only diagnostic/HUD bus telemetry (`wyvrn.active_game`, `wyvrn.last_event`,
//!   `wyvrn.event_count`, `wyvrn.haptic_active`).
//!
//! **Fair-play boundary:** WYVRN is strictly one-way sensory output (lighting, haptics, and
//! feedback-only telemetry). Game-emitted events must never be exposed to Python macros or bound
//! to input-synthesizing / automation actions (matching `Trigger::is_game_event` /
//! `Action::is_feedback` in `neuron-core`).
//! - Canonical C ABI `AppInfoType` (`3,592` bytes) and `RZRESULT_*` codes from `WyvrnErrors.h`.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::adapters::wyvrn_chroma::{
    blend_frames, ChromaAnimation, ChromaCategory, MIN_FRAME_DURATION_SECS,
};
use crate::adapters::wyvrn_haps::{
    GamepadRumbleHint, HapsFile, HapticFrame, HapticMixer, HapticMixing, HapticTarget,
    HapticTargeting, Spatialization, WyvrnPriority,
};
use crate::api::{HostApi, LeaseSpec, SurfaceInfo};
use crate::arbiter::{band, Content, LayerId, Rgb, SourceId};
use crate::bus::Value;
use crate::paint::{PaintPolicy, PolicyLayer};

/// Shared-memory mapping GUID written by `RzChromatic64.dll` (`PluginCoreSetEventName`).
pub const WYVRN_EVENT_RING_GUID: &str = "280F4D44-6AC8-4B21-9F33-EFD0548D76B4";

/// Byte offset of slot 0 inside `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}`.
pub const RING_RECORD_BASE: usize = 0x8;

/// Byte stride per ring-buffer slot (`32,776` bytes).
pub const RING_RECORD_STRIDE: usize = 0x8008;

/// Number of ring-buffer slots.
pub const RING_SLOT_COUNT: usize = 100;
pub const RING_SLOT_COUNT_U32: u32 = 100;

/// Exact total byte length of the ring-buffer mapping (`0x8 + 100 * 0x8008 = 3,277,608`).
pub const RING_TOTAL_SIZE: usize = RING_RECORD_BASE + RING_SLOT_COUNT * RING_RECORD_STRIDE;

/// Maximum UTF-16 code units decoded per ring-buffer record (matches `ChromaEventReader.cs`).
pub const RING_MAX_CHARS: usize = 4096;

/// Session lease TTL for active WYVRN lighting layers.
pub const WYVRN_SESSION_TTL: Duration = Duration::from_secs(15);

/// Nominal WYVRN animation tick rate (30 FPS).
pub const WYVRN_TICK_SECS: f32 = MIN_FRAME_DURATION_SECS;

/// Default Razer public CDN manifest URL for `hapticFolders` (for opt-in offline catalog tools).
pub const RAZER_HAPTIC_FOLDERS_MANIFEST_URL: &str =
    "https://apps.razer.com/hapticfolders/manifest.json";

/// Official `RZRESULT` error codes from `WyvrnErrors.h`.
pub mod rz_result {
    pub const INVALID: i32 = -1;
    pub const SUCCESS: i32 = 0;
    pub const ACCESS_DENIED: i32 = 5;
    pub const INVALID_HANDLE: i32 = 6;
    pub const NOT_SUPPORTED: i32 = 50;
    pub const INVALID_PARAMETER: i32 = 87;
    pub const NO_MORE_ITEMS: i32 = 259;
    pub const SERVICE_NOT_ACTIVE: i32 = 1062;
    pub const SINGLE_INSTANCE_APP: i32 = 1152;
    pub const DEVICE_NOT_CONNECTED: i32 = 1167;
    pub const NOT_FOUND: i32 = 1168;
    pub const REQUEST_ABORTED: i32 = 1235;
    pub const ALREADY_INITIALIZED: i32 = 1247;
    pub const RESOURCE_DISABLED: i32 = 4309;
    pub const DEVICE_NOT_AVAILABLE: i32 = 4319;
    pub const NOT_VALID_STATE: i32 = 5023;
    pub const DLL_NOT_FOUND: i32 = 6023;
    pub const DLL_INVALID_SIGNATURE: i32 = 6033;
    pub const FAILED: i32 = -2_147_467_259; // 0x80004005 (E_FAIL)
}

/// Nested `Author` struct inside [`AppInfoType`].
#[repr(C)]
#[derive(Clone, Debug)]
pub struct AppInfoAuthor {
    pub name: [u16; 256],
    pub contact: [u16; 256],
}

/// Exact C ABI `WyvrnSDK::APPINFOTYPE` (`3,592` bytes, naturally aligned, UTF-16LE).
#[repr(C)]
#[derive(Clone, Debug)]
pub struct AppInfoType {
    pub title: [u16; 256],
    pub description: [u16; 1024],
    pub author: AppInfoAuthor,
    /// Bitmask (`0x01|0x02|0x04|0x08|0x10|0x20` = `63` for all 6 Chroma device classes).
    pub supported_device: u32,
    /// `0x01` = Utility/App, `0x02` = Game.
    pub category: u32,
}

const _: () = assert!(std::mem::size_of::<AppInfoAuthor>() == 1024);
const _: () = assert!(std::mem::size_of::<AppInfoType>() == 3592);
const _: () = assert!(std::mem::align_of::<AppInfoType>() == 4);
const _: () = assert!(std::mem::offset_of!(AppInfoType, supported_device) == 3584);
const _: () = assert!(std::mem::offset_of!(AppInfoType, category) == 3588);

impl AppInfoType {
    /// Construct a null-terminated UTF-16LE [`AppInfoType`].
    pub fn new(title: &str, description: &str, author: &str, contact: &str, category: u32) -> Self {
        Self {
            title: encode_utf16_fixed::<256>(title),
            description: encode_utf16_fixed::<1024>(description),
            author: AppInfoAuthor {
                name: encode_utf16_fixed::<256>(author),
                contact: encode_utf16_fixed::<256>(contact),
            },
            supported_device: 63,
            category,
        }
    }

    /// Decode `title` as a Rust `String`.
    pub fn title_string(&self) -> String {
        decode_utf16_z(&self.title)
    }
}

fn encode_utf16_fixed<const N: usize>(s: &str) -> [u16; N] {
    let mut buf = [0u16; N];
    if N <= 1 {
        return buf;
    }
    let max_units = N - 1;
    let mut pos = 0usize;
    let mut tmp = [0u16; 2];
    for ch in s.chars() {
        let encoded = ch.encode_utf16(&mut tmp);
        if pos + encoded.len() > max_units {
            break;
        }
        for &u in encoded.iter() {
            buf[pos] = u;
            pos += 1;
        }
    }
    buf
}

fn decode_utf16_z(units: &[u16]) -> String {
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..len])
}

// ── Shared-memory ring buffer codec ─────────────────────────────────────────────────────────

/// Wrap-safe distance from `older` to `newer` in the 1-indexed `1..=u32::MAX` ring (skipping `0`).
/// Returns `None` if either counter is `0`.
#[must_use]
pub fn ring_distance(newer: u32, older: u32) -> Option<u32> {
    if newer == 0 || older == 0 {
        return None;
    }
    Some(if newer >= older {
        newer - older
    } else {
        (u32::MAX - older).wrapping_add(newer)
    })
}

/// Outcome of reading a single ring slot under concurrent shared-memory access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotRead {
    Ok(String),
    Empty,
    Torn,
    Lapped,
}

/// Cumulative sequence-gap and torn-read counters tracked by [`EventRingReader`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollStats {
    pub lapped_dropped: u64,
    pub torn_retries: u64,
    pub torn_dropped: u64,
    pub rollbacks: u64,
}

/// Maximum consecutive polls to defer a torn slot before skipping it.
const MAX_TORN_DEFERRALS: u8 = 3;

/// Stateless/stateful reader over the `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}` ring buffer.
#[derive(Clone, Debug, Default)]
pub struct EventRingReader {
    last_counter: Option<u32>,
    deferred_seq: Option<u32>,
    deferred_polls: u8,
    lapped_accounted_to: Option<u32>,
    pending_rollback: Option<u32>,
    stats: PollStats,
}

impl EventRingReader {
    /// Create a fresh reader (baselines on first poll without replaying stale records).
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a reader starting from counter `0` (replays from record 1; useful for tests/mocks).
    pub fn from_zero() -> Self {
        Self { last_counter: Some(0), ..Self::default() }
    }

    /// Current counter value last observed.
    pub fn last_counter(&self) -> Option<u32> {
        self.last_counter
    }

    /// Cumulative torn-read and sequence-gap statistics.
    pub fn stats(&self) -> PollStats {
        self.stats
    }

    /// Poll with explicit [`SlotRead`] torn/lapped distinction, bounded torn-read deferral, and
    /// producer-restart rollback detection.
    pub fn poll_slots<F>(&mut self, counter: u32, mut read_slot: F) -> Vec<String>
    where
        F: FnMut(u32) -> SlotRead,
    {
        let Some(prev) = self.last_counter else {
            self.last_counter = Some(counter);
            return Vec::new();
        };
        if counter == 0 {
            return Vec::new();
        }
        if counter == prev && self.deferred_seq.is_none() {
            return Vec::new();
        }

        // Compute wrap-safe distance across 1..=u32::MAX (with prev == 0 special-cased for `from_zero`).
        let delta: u32 = if prev == 0 {
            counter
        } else {
            let d = ring_distance(counter, prev).unwrap_or(0);
            // Producer restart or transient counter regression: if counter jumped backwards
            // (apparent wrap > 1_000_000), never treat it as a ~4-billion-event burst.
            if counter < prev && d > 1_000_000 {
                self.stats.rollbacks += 1;
                let confirmed_restart = counter <= RING_SLOT_COUNT_U32
                    || self
                        .pending_rollback
                        .is_some_and(|p| counter >= p && counter.saturating_sub(p) <= 1_000_000);
                if confirmed_restart {
                    self.deferred_seq = None;
                    self.deferred_polls = 0;
                    self.lapped_accounted_to = None;
                    self.pending_rollback = None;
                    self.last_counter = Some(counter);
                } else {
                    self.pending_rollback = Some(counter);
                }
                return Vec::new();
            }
            self.pending_rollback = None;
            d
        };

        if delta > RING_SLOT_COUNT_U32 {
            if let Some(dseq) = self.deferred_seq {
                if ring_distance(counter, dseq).is_none_or(|d| d >= RING_SLOT_COUNT_U32) {
                    self.deferred_seq = None;
                    self.deferred_polls = 0;
                }
            }
            let newly_lapped = match self.lapped_accounted_to {
                Some(acct) => {
                    let step = ring_distance(counter, acct).unwrap_or(0);
                    // Guard against transient counter regression wrapping ring_distance to ~u32::MAX.
                    if step <= 1_000_000 { step } else { 0 }
                }
                None => delta - RING_SLOT_COUNT_U32,
            };
            self.stats.lapped_dropped += u64::from(newly_lapped);
            self.lapped_accounted_to = Some(counter);
        }
        let count = (delta as usize).min(RING_SLOT_COUNT);
        if count == 0 {
            self.deferred_seq = None;
            self.deferred_polls = 0;
            return Vec::new();
        }

        // Walk backward `count` steps from `counter` skipping 0 into a stack buffer (no heap alloc).
        let mut seq_buf = [0u32; RING_SLOT_COUNT];
        let mut seq_len = 0usize;
        let mut cur = counter;
        for _ in 0..count.min(RING_SLOT_COUNT) {
            if cur == 0 {
                break;
            }
            seq_buf[seq_len] = cur;
            seq_len += 1;
            cur = if cur == 1 { u32::MAX } else { cur - 1 };
        }
        let seqs = &mut seq_buf[..seq_len];
        seqs.reverse();

        let mut out = Vec::with_capacity(seq_len);
        let mut last_committed = prev;
        for &seq in &*seqs {
            match read_slot(seq) {
                SlotRead::Ok(record) => {
                    if !record.is_empty() {
                        out.push(record);
                    }
                    last_committed = seq;
                    if self.deferred_seq == Some(seq) {
                        self.deferred_seq = None;
                        self.deferred_polls = 0;
                    }
                }
                SlotRead::Empty => {
                    last_committed = seq;
                    if self.deferred_seq == Some(seq) {
                        self.deferred_seq = None;
                        self.deferred_polls = 0;
                    }
                }
                SlotRead::Lapped => {
                    self.stats.lapped_dropped += 1;
                    last_committed = seq;
                    if self.deferred_seq == Some(seq) {
                        self.deferred_seq = None;
                        self.deferred_polls = 0;
                    }
                }
                SlotRead::Torn => {
                    if self.deferred_seq == Some(seq) {
                        self.deferred_polls = self.deferred_polls.saturating_add(1);
                    } else {
                        self.deferred_seq = Some(seq);
                        self.deferred_polls = 1;
                    }
                    if self.deferred_polls <= MAX_TORN_DEFERRALS {
                        self.stats.torn_retries += 1;
                        self.last_counter = Some(last_committed);
                        if last_committed != prev && self.lapped_accounted_to.is_some() {
                            let safe_acct = if last_committed > u32::MAX - RING_SLOT_COUNT_U32 {
                                last_committed
                                    .wrapping_add(RING_SLOT_COUNT_U32)
                                    .wrapping_add(1)
                            } else {
                                last_committed + RING_SLOT_COUNT_U32
                            };
                            self.lapped_accounted_to = Some(safe_acct);
                        }
                        return out;
                    }
                    self.stats.torn_dropped += 1;
                    self.deferred_seq = None;
                    self.deferred_polls = 0;
                    last_committed = seq;
                }
            }
        }
        if last_committed != prev {
            self.lapped_accounted_to = None;
        }
        self.last_counter = Some(last_committed);
        out
    }

    /// Poll using an external counter + per-slot reader (avoids copying the 3.28 MB ring on
    /// every tick when reading Win32 shared memory).
    pub fn poll_with<F>(&mut self, counter: u32, mut read_slot: F) -> Vec<String>
    where
        F: FnMut(u32) -> Option<String>,
    {
        self.poll_slots(counter, |seq| match read_slot(seq) {
            Some(s) if !s.is_empty() => SlotRead::Ok(s),
            _ => SlotRead::Empty,
        })
    }

    /// Poll `buf` (must be at least [`RING_TOTAL_SIZE`] bytes) and return any newly written
    /// UTF-16LE record strings in chronological order.
    pub fn poll(&mut self, buf: &[u8]) -> Vec<String> {
        if buf.len() < RING_TOTAL_SIZE {
            return Vec::new();
        }
        let counter = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        self.poll_slots(counter, |seq| read_ring_slot_strict(buf, seq))
    }
}

/// Strictly decode the null-terminated UTF-16LE string at 1-indexed sequence `seq`.
/// Rejects unterminated buffers and torn lone UTF-16 surrogates as [`SlotRead::Torn`].
pub fn read_ring_slot_strict(buf: &[u8], seq: u32) -> SlotRead {
    if seq == 0 || buf.len() < RING_TOTAL_SIZE {
        return SlotRead::Empty;
    }
    let slot = ((seq.wrapping_sub(1)) as usize) % RING_SLOT_COUNT;
    let base = RING_RECORD_BASE + slot * RING_RECORD_STRIDE;
    let max_units = RING_MAX_CHARS.min(RING_RECORD_STRIDE / 2);
    let mut units = Vec::new();
    let mut saw_nul = false;
    for i in 0..max_units {
        let off = base + i * 2;
        let unit = u16::from_le_bytes([buf[off], buf[off + 1]]);
        if unit == 0 {
            saw_nul = true;
            break;
        }
        units.push(unit);
    }
    if !saw_nul {
        return SlotRead::Torn;
    }
    match String::from_utf16(&units) {
        Ok(s) if s.is_empty() => SlotRead::Empty,
        Ok(s) => SlotRead::Ok(s),
        Err(_) => SlotRead::Torn,
    }
}

/// Read the UTF-16LE string stored at 1-indexed sequence number `seq`.
pub fn read_ring_slot(buf: &[u8], seq: u32) -> Option<String> {
    match read_ring_slot_strict(buf, seq) {
        SlotRead::Ok(s) => Some(s),
        SlotRead::Empty => Some(String::new()),
        SlotRead::Torn | SlotRead::Lapped => None,
    }
}

/// Write a record string into the ring buffer (`Global\{280F4D44-...}`) and advance the counter.
/// Preserves UTF-16 surrogate pairs when truncating. Returns the new 1-indexed counter value, or
/// `None` if `buf` is too small.
pub fn write_ring_record(buf: &mut [u8], record: &str) -> Option<u32> {
    if buf.len() < RING_TOTAL_SIZE {
        return None;
    }
    let cur = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let next = if cur == u32::MAX { 1 } else { cur + 1 };
    let slot = ((next - 1) as usize) % RING_SLOT_COUNT;
    let base = RING_RECORD_BASE + slot * RING_RECORD_STRIDE;
    let max_units = RING_MAX_CHARS.min(RING_RECORD_STRIDE / 2).saturating_sub(1);

    let mut written = 0usize;
    let mut tmp = [0u16; 2];
    for ch in record.chars() {
        let encoded = ch.encode_utf16(&mut tmp);
        if written + encoded.len() > max_units {
            break;
        }
        for &unit in encoded.iter() {
            let off = base + written * 2;
            let bytes = unit.to_le_bytes();
            buf[off] = bytes[0];
            buf[off + 1] = bytes[1];
            written += 1;
        }
    }
    // Null-terminate.
    let term_off = base + written * 2;
    buf[term_off] = 0;
    buf[term_off + 1] = 0;

    buf[0..4].copy_from_slice(&next.to_le_bytes());
    Some(next)
}

// ── Wire command parsing (`v1;` and legacy formats) ─────────────────────────────────────────

/// Decoded WYVRN wire command from `Global\{280F4D44-...}` or `ChromaFakeClientData.txt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WyvrnWireCommand {
    Load {
        game_name: String,
        pid: Option<u32>,
    },
    Unload {
        game_name: String,
        pid: Option<u32>,
    },
    Play {
        event_name: String,
        game_name: Option<String>,
        pid: Option<u32>,
        priority: Option<i32>,
        fallback_event: Option<String>,
    },
    Stop {
        event_name: Option<String>,
    },
}

#[derive(Deserialize)]
struct PlayMetaOuter {
    #[serde(rename = "gameID", alias = "gameId", alias = "game_id")]
    game_id: Option<PlayMetaGameId>,
    name: Option<String>,
    #[serde(rename = "PID", alias = "pid")]
    pid: Option<u32>,
    priority: Option<i32>,
    #[serde(rename = "fallbackEvent", alias = "fallback_event")]
    fallback_event: Option<String>,
}

#[derive(Deserialize)]
struct PlayMetaGameId {
    name: Option<String>,
    #[serde(rename = "PID", alias = "pid")]
    pid: Option<u32>,
}

impl WyvrnWireCommand {
    /// Parse a single wire line (`v1;...` or legacy `load;...` / `play;...` / `stop;...`).
    pub fn parse(line: &str) -> Option<Self> {
        if line.len() > 16_384 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return None;
        }
        let rest = if let Some(after_v1) = trimmed.strip_prefix("v1;") {
            after_v1
        } else if let Some(after_v1) = trimmed.strip_prefix("V1;") {
            after_v1
        } else {
            trimmed
        };

        let (verb, arg_rest) = match rest.split_once(';') {
            Some((v, r)) => (v.trim().to_ascii_lowercase(), r),
            None => (rest.trim().to_ascii_lowercase(), ""),
        };

        match verb.as_str() {
            "load" => {
                let (game_name, pid) = parse_session_target(arg_rest);
                if game_name.is_empty() {
                    return None;
                }
                Some(Self::Load { game_name, pid })
            }
            "unload" => {
                let (game_name, pid) = parse_session_target(arg_rest);
                if game_name.is_empty() {
                    return None;
                }
                Some(Self::Unload { game_name, pid })
            }
            "stop" => {
                let ev = arg_rest.trim();
                Some(Self::Stop {
                    event_name: if ev.is_empty() { None } else { Some(ev.to_string()) },
                })
            }
            "play" => {
                // Note: `event_name` itself may contain `;fallback=...;hotkeys=...`, while an
                // optional trailing `;{...}` JSON metadata block starts with `;{`.
                let (event_part, meta_opt) = split_trailing_json(arg_rest);
                let mut game_name = None;
                let mut pid = None;
                let mut priority = None;
                let mut fallback_event = None;
                if let Some(meta) = meta_opt {
                    if let Some(gid) = meta.game_id {
                        game_name = gid.name;
                        pid = gid.pid;
                    }
                    if game_name.is_none() {
                        game_name = meta.name;
                    }
                    if pid.is_none() {
                        pid = meta.pid;
                    }
                    priority = meta.priority;
                    fallback_event = meta.fallback_event;
                }
                Some(Self::Play {
                    event_name: event_part.trim().to_string(),
                    game_name,
                    pid,
                    priority,
                    fallback_event,
                })
            }
            _ => None,
        }
    }

    /// Format into canonical `v1;...` wire format (for `wyvrn-mock` and round-trip tests).
    pub fn to_v1_wire(&self) -> String {
        match self {
            Self::Load { game_name, pid } => match pid {
                Some(p) => format!("v1;load;{game_name};{p}"),
                None => format!("v1;load;{game_name}"),
            },
            Self::Unload { game_name, pid } => match pid {
                Some(p) => format!("v1;unload;{game_name};{p}"),
                None => format!("v1;unload;{game_name}"),
            },
            Self::Stop { event_name } => match event_name {
                Some(ev) => format!("v1;stop;{ev}"),
                None => "v1;stop;".to_string(),
            },
            Self::Play {
                event_name,
                game_name,
                pid,
                priority,
                fallback_event,
            } => {
                if game_name.is_none()
                    && pid.is_none()
                    && priority.is_none()
                    && fallback_event.is_none()
                {
                    return format!("v1;play;{event_name}");
                }
                let mut map = serde_json::Map::new();
                if game_name.is_some() || pid.is_some() {
                    let mut gid = serde_json::Map::new();
                    if let Some(g) = game_name {
                        gid.insert("name".to_string(), serde_json::Value::String(g.clone()));
                    }
                    if let Some(p) = pid {
                        gid.insert("PID".to_string(), serde_json::Value::from(*p));
                    }
                    map.insert("gameID".to_string(), serde_json::Value::Object(gid));
                }
                if let Some(pr) = priority {
                    map.insert("priority".to_string(), serde_json::Value::from(*pr));
                }
                if let Some(fb) = fallback_event {
                    map.insert(
                        "fallbackEvent".to_string(),
                        serde_json::Value::String(fb.clone()),
                    );
                }
                let meta = serde_json::Value::Object(map).to_string();
                format!("v1;play;{event_name};{meta}")
            }
        }
    }
}

fn parse_session_target(s: &str) -> (String, Option<u32>) {
    let trimmed = s.trim();
    if trimmed.starts_with('{') {
        if let Ok(meta) = serde_json::from_str::<PlayMetaOuter>(trimmed) {
            let mut game_name = None;
            let mut pid = None;
            if let Some(gid) = meta.game_id {
                game_name = gid.name;
                pid = gid.pid;
            }
            if game_name.is_none() {
                game_name = meta.name;
            }
            if pid.is_none() {
                pid = meta.pid;
            }
            if let Some(name) = game_name {
                return (name.trim().to_string(), pid);
            }
        }
    }
    split_game_and_pid(trimmed)
}

fn split_game_and_pid(s: &str) -> (String, Option<u32>) {
    if let Some((left, right)) = s.rsplit_once(';') {
        if let Ok(pid) = right.trim().parse::<u32>() {
            return (left.trim().to_string(), Some(pid));
        }
    }
    (s.trim().to_string(), None)
}

fn split_trailing_json(s: &str) -> (&str, Option<PlayMetaOuter>) {
    let trimmed = s.trim_end();
    if !trimmed.ends_with('}') {
        return (s, None);
    }
    let bytes = trimmed.as_bytes();
    // Linear-time right-to-left brace matcher (avoids O(n^2) serde_json DoS on repeated `;{`).
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        let b = bytes[i];
        if b == b'"' {
            let mut bs = 0usize;
            let mut k = i;
            while k > 0 && bytes[k - 1] == b'\\' {
                bs += 1;
                k -= 1;
            }
            // Advance past the entire backslash run so scanning stays O(n).
            i = k;
            if bs.is_multiple_of(2) {
                in_str = !in_str;
            }
            continue;
        }
        if in_str {
            continue;
        }
        if b == b'}' {
            depth += 1;
        } else if b == b'{' {
            depth -= 1;
            if depth == 0 {
                if i > 0 && bytes[i - 1] == b';' {
                    let candidate = &trimmed[i..];
                    if let Ok(meta) = serde_json::from_str::<PlayMetaOuter>(candidate) {
                        return (&trimmed[..i - 1], Some(meta));
                    }
                    if serde_json::from_str::<serde::de::IgnoredAny>(candidate).is_ok() {
                        return (&trimmed[..i - 1], None);
                    }
                }
                break;
            } else if depth < 0 {
                break;
            }
        }
    }
    (s, None)
}

// ── `SetEventName` parameter parser & key vocabulary ────────────────────────────────────────

/// Channel filter suffix (`_Chroma` or `_Haptic`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventChannelFilter {
    Both,
    ChromaOnly,
    HapticOnly,
}

/// Parsed `CoreSetEventName` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedEventName {
    pub event: String,
    pub fallback: Option<String>,
    pub hotkeys: Vec<String>,
    pub hotkey_cooldown: Option<i32>,
    pub clear_hotkeys: bool,
    pub stop_haptics: bool,
    pub channel: EventChannelFilter,
}

impl ParsedEventName {
    /// Parse `<event>[;fallback=<B>][;hotkeys=<k1,k2>][;hotkey_cooldown=<n>]`.
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self {
                event: String::new(),
                fallback: None,
                hotkeys: Vec::new(),
                hotkey_cooldown: None,
                clear_hotkeys: false,
                stop_haptics: true,
                channel: EventChannelFilter::Both,
            };
        }

        let mut parts = trimmed.split(';');
        let raw_event = parts.next().unwrap_or("").trim();
        let clear_hotkeys = raw_event.eq_ignore_ascii_case("@ClearHotkeys");

        let mut fallback = None;
        let mut hotkeys = Vec::new();
        let mut hotkey_cooldown = None;

        for param in parts {
            let p = param.trim();
            if let Some((k, v)) = p.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "fallback" if !val.is_empty() => fallback = Some(val.to_string()),
                    "hotkeys" => {
                        for hk in val.split(',') {
                            if hotkeys.len() >= 128 {
                                break;
                            }
                            let h = hk.trim();
                            if !h.is_empty() {
                                let upper = h.to_ascii_uppercase();
                                if !hotkeys.contains(&upper) {
                                    hotkeys.push(upper);
                                }
                            }
                        }
                    }
                    "hotkey_cooldown" => {
                        if let Ok(n) = val.parse::<i32>() {
                            hotkey_cooldown = Some(n);
                        }
                    }
                    _ => {}
                }
            }
        }

        let (event, channel) = if let Some(stem) = strip_suffix_ci(raw_event, "_Chroma") {
            (stem.to_string(), EventChannelFilter::ChromaOnly)
        } else if let Some(stem) = strip_suffix_ci(raw_event, "_Haptic") {
            (stem.to_string(), EventChannelFilter::HapticOnly)
        } else {
            (raw_event.to_string(), EventChannelFilter::Both)
        };

        Self {
            event,
            fallback,
            hotkeys,
            hotkey_cooldown,
            clear_hotkeys,
            stop_haptics: false,
            channel,
        }
    }
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let start = s.len().checked_sub(suffix.len())?;
    if start == 0 || !s.is_char_boundary(start) {
        return None;
    }
    s[start..].eq_ignore_ascii_case(suffix).then_some(&s[..start])
}

/// Map a WYVRN hotkey name (case-insensitive, no `RZKEY_` prefix) to a Razer standard 6×22
/// keyboard matrix coordinate `(row, col)` (matching `RzChromaSDKTypes.h` `RZKEY`).
pub fn wyvrn_key_to_matrix(name: &str) -> Option<(usize, usize)> {
    let key = name.trim().to_ascii_uppercase();
    let key = key.strip_prefix("RZKEY_").unwrap_or(&key);
    match key {
        // Row 0: Function & status row
        "ESC" => Some((0, 1)),
        "F1" => Some((0, 3)),
        "F2" => Some((0, 4)),
        "F3" => Some((0, 5)),
        "F4" => Some((0, 6)),
        "F5" => Some((0, 7)),
        "F6" => Some((0, 8)),
        "F7" => Some((0, 9)),
        "F8" => Some((0, 10)),
        "F9" => Some((0, 11)),
        "F10" => Some((0, 12)),
        "F11" => Some((0, 13)),
        "F12" => Some((0, 14)),
        "PRINTSCREEN" => Some((0, 15)),
        "SCROLL" => Some((0, 16)),
        "PAUSE" => Some((0, 17)),
        // Row 1: Number row + nav + numpad top
        "MACRO1" => Some((1, 0)),
        "OEM_1" => Some((1, 1)), // ` ~
        "1" => Some((1, 2)),
        "2" => Some((1, 3)),
        "3" => Some((1, 4)),
        "4" => Some((1, 5)),
        "5" => Some((1, 6)),
        "6" => Some((1, 7)),
        "7" => Some((1, 8)),
        "8" => Some((1, 9)),
        "9" => Some((1, 10)),
        "0" => Some((1, 11)),
        "OEM_2" => Some((1, 12)), // - _
        "OEM_3" => Some((1, 13)), // = +
        "JPN_1" | "BACKSPACE" | "KOR_5" => Some((1, 14)),
        "INSERT" => Some((1, 15)),
        "HOME" => Some((1, 16)),
        "PAGEUP" => Some((1, 17)),
        "NUMLOCK" => Some((1, 18)),
        "NUMPAD_DIVIDE" => Some((1, 19)),
        "NUMPAD_MULTIPLY" => Some((1, 20)),
        "NUMPAD_SUBTRACT" => Some((1, 21)),
        // Row 2: QWERTY row
        "MACRO2" => Some((2, 0)),
        "TAB" => Some((2, 1)),
        "Q" => Some((2, 2)),
        "W" => Some((2, 3)),
        "E" => Some((2, 4)),
        "R" => Some((2, 5)),
        "T" => Some((2, 6)),
        "Y" => Some((2, 7)),
        "U" => Some((2, 8)),
        "I" => Some((2, 9)),
        "O" => Some((2, 10)),
        "P" => Some((2, 11)),
        "OEM_4" => Some((2, 12)), // [ {
        "OEM_5" => Some((2, 13)), // ] }
        "OEM_6" => Some((2, 14)), // \ |
        "DELETE" => Some((2, 15)),
        "END" => Some((2, 16)),
        "PAGEDOWN" => Some((2, 17)),
        "NUMPAD7" => Some((2, 18)),
        "NUMPAD8" => Some((2, 19)),
        "NUMPAD9" => Some((2, 20)),
        "NUMPAD_ADD" => Some((2, 21)),
        // Row 3: Home row
        "MACRO3" => Some((3, 0)),
        "CAPSLOCK" => Some((3, 1)),
        "A" => Some((3, 2)),
        "S" => Some((3, 3)),
        "D" => Some((3, 4)),
        "F" => Some((3, 5)),
        "G" => Some((3, 6)),
        "H" => Some((3, 7)),
        "J" => Some((3, 8)),
        "K" => Some((3, 9)),
        "L" => Some((3, 10)),
        "OEM_7" => Some((3, 11)), // ; :
        "OEM_8" => Some((3, 12)), // ' "
        "EUR_1" | "KOR_6" => Some((3, 13)),
        "ENTER" => Some((3, 14)),
        "NUMPAD4" => Some((3, 18)),
        "NUMPAD5" => Some((3, 19)),
        "NUMPAD6" => Some((3, 20)),
        // Row 4: Shift row
        "MACRO4" => Some((4, 0)),
        "LSHIFT" => Some((4, 1)),
        "EUR_2" | "KOR_7" => Some((4, 2)),
        "Z" => Some((4, 3)),
        "X" => Some((4, 4)),
        "C" => Some((4, 5)),
        "V" => Some((4, 6)),
        "B" => Some((4, 7)),
        "N" => Some((4, 8)),
        "M" => Some((4, 9)),
        "OEM_9" => Some((4, 10)),  // , <
        "OEM_10" => Some((4, 11)), // . >
        "OEM_11" => Some((4, 12)), // / ?
        "JPN_2" | "KOR_4" => Some((4, 13)),
        "RSHIFT" => Some((4, 14)),
        "UP" => Some((4, 16)),
        "NUMPAD1" => Some((4, 18)),
        "NUMPAD2" => Some((4, 19)),
        "NUMPAD3" => Some((4, 20)),
        "NUMPAD_ENTER" => Some((4, 21)),
        // Row 5: Bottom row
        "MACRO5" => Some((5, 0)),
        "LCTRL" => Some((5, 1)),
        "LWIN" => Some((5, 2)),
        "LALT" => Some((5, 3)),
        "JPN_3" | "KOR_1" => Some((5, 4)),
        "SPACE" => Some((5, 7)),
        "JPN_4" | "KOR_2" => Some((5, 9)),
        "JPN_5" | "KOR_3" => Some((5, 10)),
        "RALT" => Some((5, 11)),
        "FN" => Some((5, 12)),
        "RMENU" => Some((5, 13)),
        "RCTRL" => Some((5, 14)),
        "LEFT" => Some((5, 15)),
        "DOWN" => Some((5, 16)),
        "RIGHT" => Some((5, 17)),
        "NUMPAD0" => Some((5, 19)),
        "NUMPAD_DECIMAL" => Some((5, 20)),
        _ => None,
    }
}

/// Map a Razer 6×22 `RZKEY` coordinate `(r, c)` onto an arbitrary keyboard surface grid.
/// - `6×22`: identity.
/// - `8×24` (`KeyboardExtended`): exact `(+1, +1)` border inset.
/// - Other compact/QMK grids: nearest-axis scaling.
pub fn map_key_6x22_to_grid(
    r: usize,
    c: usize,
    dst_rows: usize,
    dst_cols: usize,
) -> Option<(usize, usize)> {
    if dst_rows == 0 || dst_cols == 0 || r >= 6 || c >= 22 {
        return None;
    }
    if dst_rows == 6 && dst_cols == 22 {
        return Some((r, c));
    }
    if dst_rows == 8 && dst_cols == 24 {
        return Some((r + 1, c + 1));
    }
    let mr = if dst_rows <= 1 {
        0
    } else {
        (((r as f64) * ((dst_rows - 1) as f64) / 5.0).round() as usize).min(dst_rows - 1)
    };
    let mc = if dst_cols <= 1 {
        0
    } else {
        (((c as f64) * ((dst_cols - 1) as f64) / 21.0).round() as usize).min(dst_cols - 1)
    };
    Some((mr, mc))
}

// ── `WYVRN.config` JSON schema ──────────────────────────────────────────────────────────────

/// Razer public CDN catalog manifest (`https://apps.razer.com/hapticfolders/manifest.json`).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct HapticCatalogManifest {
    pub version: String,
    pub file: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawWyvrnConfig {
    #[serde(alias = "externalCommands", alias = "external_commands", default)]
    external_commands: Vec<RawCommand>,
    #[serde(alias = "fallbackCommands", alias = "fallback_commands", default)]
    fallback_commands: Vec<RawCommand>,
    #[serde(alias = "aliasEvents", alias = "alias_events", default)]
    alias_events: Vec<RawAlias>,
    #[serde(alias = "groups", default)]
    groups: Vec<RawGroup>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawAlias {
    #[serde(rename = "From", alias = "from")]
    from: String,
    #[serde(rename = "To", alias = "to")]
    to: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RawGroup {
    #[serde(rename = "ID", alias = "Id", alias = "id")]
    id: String,
    #[serde(rename = "Members", alias = "members", default)]
    members: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawCommand {
    #[serde(rename = "External_Command_ID", alias = "external_command_id", default)]
    external_command_id: String,
    #[serde(rename = "Chroma_Events", alias = "chroma_events", default)]
    chroma_events: Vec<RawChromaEvent>,
    #[serde(rename = "Haptic_Events", alias = "haptic_events", default, deserialize_with = "de_flatten_haptic_events")]
    haptic_events: Vec<RawHapticEvent>,
    #[serde(rename = "Interrupts_Commands", alias = "interrupts_commands", default)]
    interrupts_commands: Option<serde_json::Value>,
}

fn de_haptic_loop<'de, D>(de: D) -> Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    Ok(match v {
        serde_json::Value::Bool(true) => Some(-1),
        serde_json::Value::Bool(false) => Some(1),
        serde_json::Value::Number(n) => n.as_i64().map(|k| k.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32),
        serde_json::Value::String(s) if s.trim().eq_ignore_ascii_case("infinity") => Some(-1),
        serde_json::Value::String(s) => s.trim().parse::<i32>().ok(),
        _ => None,
    })
}

fn de_flatten_haptic_events<'de, D>(de: D) -> Result<Vec<RawHapticEvent>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    let mut out = Vec::new();
    let serde_json::Value::Array(items) = v else { return Ok(out) };
    for item in items {
        if out.len() >= MAX_EVENTS_PER_COMMAND {
            break;
        }
        match item {
            serde_json::Value::Object(_) => {
                if let Ok(ev) = serde_json::from_value::<RawHapticEvent>(item) {
                    out.push(ev);
                }
            }
            serde_json::Value::Array(inner) => {
                for sub in inner {
                    if out.len() >= MAX_EVENTS_PER_COMMAND {
                        break;
                    }
                    if let Ok(ev) = serde_json::from_value::<RawHapticEvent>(sub) {
                        out.push(ev);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn de_chroma_loop<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(de)?;
    Ok(match v {
        serde_json::Value::Bool(b) => b,
        serde_json::Value::Number(n) => n.as_i64().is_some_and(|k| k == -1 || k > 1),
        serde_json::Value::String(s) => s.trim().eq_ignore_ascii_case("infinity"),
        _ => false,
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawChromaEvent {
    #[serde(rename = "Chroma_Effect", alias = "chroma_effect", default)]
    chroma_effect: String,
    #[serde(rename = "Animation", alias = "animation", default)]
    animation: Option<String>,
    #[serde(rename = "Loop", alias = "loop", default, deserialize_with = "de_chroma_loop")]
    loop_mode: bool,
    #[serde(rename = "Interrupt", alias = "interrupt", default)]
    interrupt: Option<bool>,
    #[serde(rename = "OnlyWhenIdle", alias = "onlyWhenIdle", default)]
    only_when_idle: Option<bool>,
    #[serde(rename = "Priority", alias = "priority", default)]
    priority: Option<String>,
    #[serde(rename = "Idle", alias = "idle", default)]
    idle: Option<String>,
    #[serde(rename = "Push", alias = "push", default)]
    push: Option<bool>,
    #[serde(rename = "Stop_Animation", alias = "stop_animation", default)]
    stop_animation: Option<bool>,
    #[serde(rename = "Stop_Category", alias = "stop_category", default)]
    stop_category: Option<String>,
    #[serde(rename = "Stop_All", alias = "stop_all", default)]
    stop_all: Option<bool>,
    #[serde(rename = "Crossfade", alias = "crossfade", default)]
    crossfade: Option<u32>,
    #[serde(rename = "Hotkeys", alias = "hotkeys", default)]
    hotkeys: Option<Vec<String>>,
    #[serde(rename = "Hotkey_Cooldown", alias = "hotkey_cooldown", default)]
    hotkey_cooldown: Option<i32>,
    #[serde(rename = "Clear_Hotkeys_All", alias = "clear_hotkeys_all", default)]
    clear_hotkeys_all: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawHapticEvent {
    #[serde(rename = "Haptic_Effect", alias = "haptic_effect", default)]
    haptic_effect: String,
    #[serde(rename = "Mixing", alias = "mixing", default)]
    mixing: Option<String>,
    #[serde(rename = "Priority", alias = "priority", default)]
    priority: Option<String>,
    #[serde(rename = "Loop", alias = "loop", default, deserialize_with = "de_haptic_loop")]
    loop_count: Option<i32>,
    #[serde(rename = "Targeting", alias = "targeting", default)]
    targeting: Vec<RawHapticTarget>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawHapticTarget {
    #[serde(rename = "Target", alias = "target", default)]
    target: String,
    #[serde(rename = "Spatialization", alias = "spatialization", default)]
    spatialization: Option<String>,
    #[serde(rename = "Gain", alias = "gain", default)]
    gain: Option<f32>,
}

/// Normalized `Idle` directive on a `ChromaEventSpec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleDirective {
    Set,
    Unset,
    NoneAll,
}

/// Normalized `Interrupts_Commands` directive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InterruptSpec {
    #[default]
    None,
    All,
    Ids(Vec<String>),
}

/// Normalized Chroma event entry from `WYVRN.config`.
#[derive(Clone, Debug)]
pub struct ChromaEventSpec {
    pub chroma_effect: String,
    pub looping: bool,
    /// `false` prevents self-interruption when the same effect is already playing.
    pub interrupt_self: bool,
    pub only_when_idle: bool,
    pub priority: WyvrnPriority,
    pub idle: Option<IdleDirective>,
    pub push: bool,
    pub stop_animation: bool,
    pub stop_category: Option<ChromaCategory>,
    pub stop_all: bool,
    pub crossfade_frames: u32,
    pub hotkeys: Vec<String>,
    pub hotkey_cooldown: Option<i32>,
    pub clear_hotkeys_all: bool,
}

/// Normalized Haptic event entry from `WYVRN.config`.
#[derive(Clone, Debug)]
pub struct HapticEventSpec {
    pub haptic_effect: String,
    pub mixing: HapticMixing,
    pub priority: WyvrnPriority,
    pub loop_count: i32,
    pub targeting: Vec<HapticTargeting>,
}

/// Normalized command entry (exact or fallback regex).
#[derive(Clone, Debug)]
pub struct WyvrnCommandSpec {
    pub id: String,
    pub chroma_events: Vec<ChromaEventSpec>,
    pub haptic_events: Vec<HapticEventSpec>,
    pub interrupts: InterruptSpec,
    /// Precompiled linear-time Thompson NFA for `FallbackCommands` entries.
    compiled_regex: Option<CompiledRegex>,
}

/// Parsed `WYVRN.config` for one game (or `GenericEvent`).
#[derive(Clone, Debug, Default)]
pub struct WyvrnConfig {
    /// Lowercase `From` -> `To`.
    pub aliases: HashMap<String, String>,
    /// Lowercase `Group.ID` -> member command IDs.
    pub groups: HashMap<String, Vec<String>>,
    /// Lowercase `External_Command_ID` -> aggregated command spec.
    pub external_commands: HashMap<String, WyvrnCommandSpec>,
    /// Ordered regex fallback commands.
    pub fallback_commands: Vec<WyvrnCommandSpec>,
}

const MAX_CONFIG_ALIASES: usize = 1024;
const MAX_CONFIG_GROUPS: usize = 256;
const MAX_CONFIG_GROUP_MEMBERS: usize = 256;
const MAX_CONFIG_EXTERNAL_COMMANDS: usize = 4096;
const MAX_CONFIG_FALLBACK_COMMANDS: usize = 256;
const MAX_EVENTS_PER_COMMAND: usize = 64;
const MAX_EXPANDED_INTERRUPTS: usize = 512;

impl WyvrnConfig {
    /// Parse a `WYVRN.config` JSON string (UTF-8, BOM tolerated).
    pub fn parse_json(text: &str) -> Result<Self, serde_json::Error> {
        if text.len() > MAX_CONFIG_BYTES as usize {
            return Err(serde::de::Error::custom("WYVRN.config exceeds 4 MiB safety limit"));
        }
        let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw: RawWyvrnConfig = serde_json::from_str(clean)?;
        let mut cfg = Self::default();

        for a in raw.alias_events.into_iter().take(MAX_CONFIG_ALIASES) {
            if !a.from.is_empty() && !a.to.is_empty() {
                cfg.aliases.insert(a.from.to_ascii_lowercase(), a.to);
            }
        }
        for mut g in raw.groups.into_iter().take(MAX_CONFIG_GROUPS) {
            if !g.id.is_empty() {
                g.members.truncate(MAX_CONFIG_GROUP_MEMBERS);
                cfg.groups.insert(g.id.to_ascii_lowercase(), g.members);
            }
        }
        for cmd in raw.external_commands.into_iter().take(MAX_CONFIG_EXTERNAL_COMMANDS) {
            let mut norm = normalize_command(cmd);
            if norm.id.is_empty() {
                continue;
            }
            norm.chroma_events.truncate(MAX_EVENTS_PER_COMMAND);
            norm.haptic_events.truncate(MAX_EVENTS_PER_COMMAND);
            if let InterruptSpec::Ids(ids) = &mut norm.interrupts {
                ids.truncate(MAX_EXPANDED_INTERRUPTS);
            }
            let key = norm.id.to_ascii_lowercase();
            // Aggregate duplicate `External_Command_ID` entries (matches `WyvrnConfig.cs`).
            if let Some(existing) = cfg.external_commands.get_mut(&key) {
                let c_room = MAX_EVENTS_PER_COMMAND.saturating_sub(existing.chroma_events.len());
                existing.chroma_events.extend(norm.chroma_events.into_iter().take(c_room));
                let h_room = MAX_EVENTS_PER_COMMAND.saturating_sub(existing.haptic_events.len());
                existing.haptic_events.extend(norm.haptic_events.into_iter().take(h_room));
                match (&mut existing.interrupts, norm.interrupts) {
                    (_, InterruptSpec::All) => existing.interrupts = InterruptSpec::All,
                    (InterruptSpec::None, InterruptSpec::Ids(ids)) => {
                        existing.interrupts = InterruptSpec::Ids(ids);
                    }
                    (InterruptSpec::Ids(dst), InterruptSpec::Ids(src)) => {
                        let i_room = MAX_EXPANDED_INTERRUPTS.saturating_sub(dst.len());
                        dst.extend(src.into_iter().take(i_room));
                    }
                    _ => {}
                }
            } else {
                cfg.external_commands.insert(key, norm);
            }
        }
        for cmd in raw.fallback_commands.into_iter().take(MAX_CONFIG_FALLBACK_COMMANDS) {
            let mut norm = normalize_command(cmd);
            if !norm.id.is_empty() {
                norm.chroma_events.truncate(MAX_EVENTS_PER_COMMAND);
                norm.haptic_events.truncate(MAX_EVENTS_PER_COMMAND);
                if let InterruptSpec::Ids(ids) = &mut norm.interrupts {
                    ids.truncate(MAX_EXPANDED_INTERRUPTS);
                }
                norm.compiled_regex = CompiledRegex::compile(&norm.id);
                cfg.fallback_commands.push(norm);
            }
        }
        Ok(cfg)
    }

    /// Resolve an event ID against `AliasEvents` (chained, cycle-safe) -> `ExternalCommands`
    /// -> `FallbackCommands`.
    pub fn resolve<'a>(&'a self, event_id: &str) -> Option<&'a WyvrnCommandSpec> {
        let mut current = event_id;
        if !self.aliases.is_empty() {
            let mut visited: HashSet<String> = HashSet::new();
            for _ in 0..16 {
                let key = current.to_ascii_lowercase();
                if let Some(next) = self.aliases.get(&key) {
                    if !visited.insert(key) {
                        break;
                    }
                    current = next.as_str();
                } else {
                    break;
                }
            }
        }
        let lower = current.to_ascii_lowercase();
        if let Some(exact) = self.external_commands.get(&lower) {
            return Some(exact);
        }
        let mut budget = MAX_FALLBACK_REGEX_TOTAL_STEPS;
        self.fallback_commands.iter().find(|fb| {
            if budget == 0 {
                return false;
            }
            fb.compiled_regex
                .as_ref()
                .is_some_and(|re| re.is_match_budgeted(current, &mut budget))
        })
    }

    /// Expand an [`InterruptSpec`] using `Groups` (deduplicated and bounded against quadratic expansion).
    pub fn expand_interrupts(&self, spec: &InterruptSpec) -> (bool, Vec<String>) {
        match spec {
            InterruptSpec::None => (false, Vec::new()),
            InterruptSpec::All => (true, Vec::new()),
            InterruptSpec::Ids(ids) => {
                let mut out = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                let mut seen_groups: HashSet<String> = HashSet::new();
                for id in ids {
                    if out.len() >= MAX_EXPANDED_INTERRUPTS {
                        break;
                    }
                    let lower = id.to_ascii_lowercase();
                    if let Some(members) = self.groups.get(&lower) {
                        if !seen_groups.insert(lower) {
                            continue;
                        }
                        for m in members {
                            if out.len() >= MAX_EXPANDED_INTERRUPTS {
                                break;
                            }
                            if seen.insert(m.to_ascii_lowercase()) {
                                out.push(m.clone());
                            }
                        }
                    } else if seen.insert(lower) {
                        out.push(id.clone());
                    }
                }
                (false, out)
            }
        }
    }
}

fn normalize_command(raw: RawCommand) -> WyvrnCommandSpec {
    let chroma_events = raw
        .chroma_events
        .into_iter()
        .map(|ce| {
            let effect = if ce.chroma_effect.is_empty() {
                ce.animation.unwrap_or_default()
            } else {
                ce.chroma_effect
            };
            let idle = ce.idle.as_deref().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "unset" => Some(IdleDirective::Unset),
                "none" => Some(IdleDirective::NoneAll),
                "" => None,
                _ => Some(IdleDirective::Set),
            });
            ChromaEventSpec {
                chroma_effect: effect,
                looping: ce.loop_mode,
                interrupt_self: ce.interrupt.unwrap_or(true),
                only_when_idle: ce.only_when_idle.unwrap_or(false),
                priority: ce
                    .priority
                    .as_deref()
                    .and_then(WyvrnPriority::from_name)
                    .unwrap_or(WyvrnPriority::Medium),
                idle,
                push: ce.push.unwrap_or(false),
                stop_animation: ce.stop_animation.unwrap_or(false),
                stop_category: ce.stop_category.as_deref().and_then(ChromaCategory::from_name),
                stop_all: ce.stop_all.unwrap_or(false),
                crossfade_frames: ce.crossfade.unwrap_or(0).min(300),
                hotkeys: ce
                    .hotkeys
                    .unwrap_or_default()
                    .into_iter()
                    .map(|k| k.trim().to_ascii_uppercase())
                    .filter(|k| !k.is_empty())
                    .collect(),
                hotkey_cooldown: ce.hotkey_cooldown,
                clear_hotkeys_all: ce.clear_hotkeys_all.unwrap_or(false),
            }
        })
        .collect();

    let haptic_events = raw
        .haptic_events
        .into_iter()
        .map(|he| {
            let targeting = he
                .targeting
                .into_iter()
                .map(|t| HapticTargeting {
                    target: HapticTarget::from_name(&t.target).unwrap_or(HapticTarget::All),
                    spatialization: t
                        .spatialization
                        .as_deref()
                        .and_then(Spatialization::from_name)
                        .unwrap_or(Spatialization::Global),
                    gain: t.gain.unwrap_or(1.0).clamp(0.0, 1.0),
                })
                .collect();
            HapticEventSpec {
                haptic_effect: he.haptic_effect,
                mixing: he
                    .mixing
                    .as_deref()
                    .and_then(HapticMixing::from_name)
                    .unwrap_or(HapticMixing::Override),
                priority: he
                    .priority
                    .as_deref()
                    .and_then(WyvrnPriority::from_name)
                    .unwrap_or(WyvrnPriority::Medium),
                loop_count: he.loop_count.unwrap_or(1),
                targeting,
            }
        })
        .collect();

    let interrupts = match raw.interrupts_commands {
        Some(serde_json::Value::String(s)) if s.trim().eq_ignore_ascii_case("all") => {
            InterruptSpec::All
        }
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            InterruptSpec::Ids(vec![s.trim().to_string()])
        }
        Some(serde_json::Value::Array(arr)) => {
            let ids: Vec<String> = arr
                .into_iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if ids.iter().any(|s| s.eq_ignore_ascii_case("all")) {
                InterruptSpec::All
            } else if ids.is_empty() {
                InterruptSpec::None
            } else {
                InterruptSpec::Ids(ids)
            }
        }
        _ => InterruptSpec::None,
    };

    WyvrnCommandSpec {
        id: raw.external_command_id,
        chroma_events,
        haptic_events,
        interrupts,
        compiled_regex: None,
    }
}

/// Hard limits for the zero-dependency iterative Thompson NFA regex engine.
const MAX_PATTERN_BYTES: usize = 1024;
const MAX_NFA_STATES: usize = 512;
const MAX_GROUP_DEPTH: usize = 16;
const MAX_REPEAT_BOUND: usize = 64;
const MAX_REPEAT_EXPANSION: usize = 256;
/// Cumulative Thompson NFA step budget across all `FallbackCommands` in one `resolve` call.
const MAX_FALLBACK_REGEX_TOTAL_STEPS: usize = 262_144;
const MAX_VM_STEPS: usize = 65_536;

/// Defensive cap on nested `Push: true` animation frames per device category.
const MAX_PUSH_DEPTH: usize = 16;

#[derive(Clone, Debug)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
}

impl ClassItem {
    fn matches(&self, c: char) -> bool {
        match *self {
            Self::Single(ch) => ch == c,
            Self::Range(lo, hi) => c >= lo && c <= hi,
            Self::Digit => c.is_ascii_digit(),
            Self::NonDigit => !c.is_ascii_digit(),
            Self::Word => c.is_ascii_alphanumeric() || c == '_',
            Self::NonWord => !(c.is_ascii_alphanumeric() || c == '_'),
            Self::Space => c.is_ascii_whitespace(),
            Self::NonSpace => !c.is_ascii_whitespace(),
        }
    }
}

#[derive(Clone, Debug)]
enum NfaInst {
    Match,
    Any,
    Lit(char),
    Class { items: Vec<ClassItem>, negated: bool },
    AssertStart,
    AssertEnd,
    Split(usize, usize),
    Jmp(usize),
}

#[derive(Clone, Debug)]
enum RegexToken {
    Any,
    Lit(char),
    Class { items: Vec<ClassItem>, negated: bool },
    AssertStart,
    AssertEnd,
    LParen,
    RParen,
    Pipe,
    Quant { min: usize, max: Option<usize> },
}

/// Precompiled zero-dependency iterative Thompson NFA regex (`O(N * M)` time, zero recursion,
/// zero backtracking). Supports `^`, `$`, `.` (non-newline), `[a-z]`, `[^...]`, `\d`/`\D`/
/// `\w`/`\W`/`\s`/`\S`, `(...)`, `(?:...)`, `|`, `?`, `*`, `+`, `{m}`, `{m,}`, `{m,n}`, and
/// non-greedy quantifier suffixes (`*?`, `+?`, `??`, `{m,n}?`), with ASCII case-insensitivity.
#[derive(Clone, Debug)]
pub struct CompiledRegex {
    insts: Vec<NfaInst>,
}

#[derive(Clone, Copy, Debug)]
enum PatchTarget {
    SplitB(usize),
    Jmp(usize),
}

#[derive(Clone, Debug)]
struct Frag {
    start: usize,
    outs: Vec<PatchTarget>,
}

fn lex_regex(pattern: &str) -> Option<Vec<RegexToken>> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return None;
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if i + 1 >= chars.len() {
                    return None;
                }
                i += 1;
                let tok = match chars[i] {
                    'd' => RegexToken::Class { items: vec![ClassItem::Digit], negated: false },
                    'D' => RegexToken::Class { items: vec![ClassItem::NonDigit], negated: false },
                    'w' => RegexToken::Class { items: vec![ClassItem::Word], negated: false },
                    'W' => RegexToken::Class { items: vec![ClassItem::NonWord], negated: false },
                    's' => RegexToken::Class { items: vec![ClassItem::Space], negated: false },
                    'S' => RegexToken::Class { items: vec![ClassItem::NonSpace], negated: false },
                    'n' => RegexToken::Lit('\n'),
                    'r' => RegexToken::Lit('\r'),
                    't' => RegexToken::Lit('\t'),
                    c => RegexToken::Lit(c.to_ascii_lowercase()),
                };
                tokens.push(tok);
                i += 1;
            }
            '[' => {
                i += 1;
                let mut negated = false;
                if i < chars.len() && chars[i] == '^' {
                    negated = true;
                    i += 1;
                }
                let mut items = Vec::new();
                let mut closed = false;
                let first_pos = i;
                while i < chars.len() {
                    if chars[i] == ']' && i > first_pos {
                        closed = true;
                        i += 1;
                        break;
                    }
                    let (item, single_char) = if chars[i] == '\\' {
                        if i + 1 >= chars.len() {
                            return None;
                        }
                        i += 1;
                        let res = match chars[i] {
                            'd' => (ClassItem::Digit, None),
                            'D' => (ClassItem::NonDigit, None),
                            'w' => (ClassItem::Word, None),
                            'W' => (ClassItem::NonWord, None),
                            's' => (ClassItem::Space, None),
                            'S' => (ClassItem::NonSpace, None),
                            'n' => (ClassItem::Single('\n'), Some('\n')),
                            'r' => (ClassItem::Single('\r'), Some('\r')),
                            't' => (ClassItem::Single('\t'), Some('\t')),
                            c => {
                                let lc = c.to_ascii_lowercase();
                                (ClassItem::Single(lc), Some(c))
                            }
                        };
                        i += 1;
                        res
                    } else {
                        let raw_c = chars[i];
                        let lc = raw_c.to_ascii_lowercase();
                        i += 1;
                        (ClassItem::Single(lc), Some(raw_c))
                    };
                    if let Some(raw_lo) = single_char {
                        if i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] != ']' {
                            i += 1;
                            let raw_hi = if chars[i] == '\\' {
                                if i + 1 >= chars.len() {
                                    return None;
                                }
                                i += 1;
                                let c = match chars[i] {
                                    'n' => '\n',
                                    'r' => '\r',
                                    't' => '\t',
                                    other => other,
                                };
                                i += 1;
                                c
                            } else {
                                let c = chars[i];
                                i += 1;
                                c
                            };
                            if raw_hi < raw_lo {
                                return None;
                            }
                            items.push(ClassItem::Range(raw_lo, raw_hi));
                            continue;
                        }
                    }
                    items.push(item);
                }
                if !closed || items.is_empty() {
                    return None;
                }
                tokens.push(RegexToken::Class { items, negated });
            }
            '(' => {
                if i + 2 < chars.len() && chars[i + 1] == '?' && chars[i + 2] == ':' {
                    i += 3;
                } else {
                    i += 1;
                }
                tokens.push(RegexToken::LParen);
            }
            ')' => {
                tokens.push(RegexToken::RParen);
                i += 1;
            }
            '|' => {
                tokens.push(RegexToken::Pipe);
                i += 1;
            }
            '^' => {
                tokens.push(RegexToken::AssertStart);
                i += 1;
            }
            '$' => {
                tokens.push(RegexToken::AssertEnd);
                i += 1;
            }
            '.' => {
                tokens.push(RegexToken::Any);
                i += 1;
            }
            '*' => {
                i += 1;
                if i < chars.len() && chars[i] == '?' {
                    i += 1;
                }
                tokens.push(RegexToken::Quant { min: 0, max: None });
            }
            '+' => {
                i += 1;
                if i < chars.len() && chars[i] == '?' {
                    i += 1;
                }
                tokens.push(RegexToken::Quant { min: 1, max: None });
            }
            '?' => {
                i += 1;
                if i < chars.len() && chars[i] == '?' {
                    i += 1;
                }
                tokens.push(RegexToken::Quant { min: 0, max: Some(1) });
            }
            '{' => {
                let mut j = i + 1;
                let mut min_val: usize = 0;
                let mut has_min = false;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    has_min = true;
                    min_val = min_val.saturating_mul(10).saturating_add((chars[j] as u8 - b'0') as usize);
                    j += 1;
                }
                if !has_min || min_val > MAX_REPEAT_BOUND {
                    return None;
                }
                let max_val = if j < chars.len() && chars[j] == ',' {
                    j += 1;
                    if j < chars.len() && chars[j] == '}' {
                        None
                    } else {
                        let mut mv: usize = 0;
                        let mut has_max = false;
                        while j < chars.len() && chars[j].is_ascii_digit() {
                            has_max = true;
                            mv = mv.saturating_mul(10).saturating_add((chars[j] as u8 - b'0') as usize);
                            j += 1;
                        }
                        if !has_max || mv < min_val || mv > MAX_REPEAT_BOUND {
                            return None;
                        }
                        Some(mv)
                    }
                } else {
                    Some(min_val)
                };
                if j >= chars.len() || chars[j] != '}' {
                    return None;
                }
                i = j + 1;
                if i < chars.len() && chars[i] == '?' {
                    i += 1;
                }
                tokens.push(RegexToken::Quant { min: min_val, max: max_val });
            }
            c => {
                tokens.push(RegexToken::Lit(c.to_ascii_lowercase()));
                i += 1;
            }
        }
    }
    Some(tokens)
}

#[derive(Clone, Debug)]
enum AstNode {
    Empty,
    Any,
    Lit(char),
    Class { items: Vec<ClassItem>, negated: bool },
    AssertStart,
    AssertEnd,
    Concat(Vec<AstNode>),
    Alt(Vec<AstNode>),
    Repeat { inner: Box<AstNode>, min: usize, max: Option<usize> },
}

fn parse_ast(tokens: &[RegexToken]) -> Option<AstNode> {
    struct Frame {
        branches: Vec<Vec<AstNode>>,
        cur: Vec<AstNode>,
    }
    let mut stack: Vec<Frame> = vec![Frame { branches: Vec::new(), cur: Vec::new() }];
    for tok in tokens {
        match tok {
            RegexToken::LParen => {
                if stack.len() >= MAX_GROUP_DEPTH {
                    return None;
                }
                stack.push(Frame { branches: Vec::new(), cur: Vec::new() });
            }
            RegexToken::RParen => {
                if stack.len() <= 1 {
                    return None;
                }
                let mut frame = stack.pop()?;
                frame.branches.push(frame.cur);
                let node = fold_branches(frame.branches);
                stack.last_mut()?.cur.push(node);
            }
            RegexToken::Pipe => {
                let top = stack.last_mut()?;
                let cur = std::mem::take(&mut top.cur);
                top.branches.push(cur);
            }
            RegexToken::Quant { min, max } => {
                let top = stack.last_mut()?;
                let prev = top.cur.pop()?;
                if matches!(prev, AstNode::Repeat { .. }) {
                    return None;
                }
                top.cur.push(AstNode::Repeat { inner: Box::new(prev), min: *min, max: *max });
            }
            RegexToken::Any => stack.last_mut()?.cur.push(AstNode::Any),
            RegexToken::Lit(c) => stack.last_mut()?.cur.push(AstNode::Lit(*c)),
            RegexToken::Class { items, negated } => {
                stack.last_mut()?.cur.push(AstNode::Class { items: items.clone(), negated: *negated });
            }
            RegexToken::AssertStart => stack.last_mut()?.cur.push(AstNode::AssertStart),
            RegexToken::AssertEnd => stack.last_mut()?.cur.push(AstNode::AssertEnd),
        }
    }
    if stack.len() != 1 {
        return None;
    }
    let mut root = stack.pop()?;
    root.branches.push(root.cur);
    Some(fold_branches(root.branches))
}

fn fold_branches(branches: Vec<Vec<AstNode>>) -> AstNode {
    let mut alts = Vec::with_capacity(branches.len());
    for mut seq in branches {
        let node = match seq.len() {
            0 => AstNode::Empty,
            1 => seq.pop().unwrap_or(AstNode::Empty),
            _ => AstNode::Concat(seq),
        };
        alts.push(node);
    }
    if alts.len() == 1 {
        alts.pop().unwrap_or(AstNode::Empty)
    } else {
        AstNode::Alt(alts)
    }
}

struct NfaBuilder {
    insts: Vec<NfaInst>,
    expansions: usize,
}

impl NfaBuilder {
    fn emit(&mut self, inst: NfaInst) -> Option<usize> {
        if self.insts.len() >= MAX_NFA_STATES {
            return None;
        }
        let idx = self.insts.len();
        self.insts.push(inst);
        Some(idx)
    }

    fn patch(&mut self, outs: &[PatchTarget], target: usize) {
        for &p in outs {
            match p {
                PatchTarget::SplitB(i) => {
                    if let Some(NfaInst::Split(_, b)) = self.insts.get_mut(i) {
                        *b = target;
                    }
                }
                PatchTarget::Jmp(i) => {
                    if let Some(NfaInst::Jmp(t)) = self.insts.get_mut(i) {
                        *t = target;
                    }
                }
            }
        }
    }

    fn compile_node(&mut self, node: &AstNode, depth: usize) -> Option<Frag> {
        if depth > MAX_GROUP_DEPTH + 8 {
            return None;
        }
        match node {
            AstNode::Empty => {
                let idx = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(idx)] })
            }
            AstNode::Any => {
                let idx = self.emit(NfaInst::Any)?;
                let jmp = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(jmp)] })
            }
            AstNode::Lit(c) => {
                let idx = self.emit(NfaInst::Lit(*c))?;
                let jmp = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(jmp)] })
            }
            AstNode::Class { items, negated } => {
                let idx = self.emit(NfaInst::Class { items: items.clone(), negated: *negated })?;
                let jmp = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(jmp)] })
            }
            AstNode::AssertStart => {
                let idx = self.emit(NfaInst::AssertStart)?;
                let jmp = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(jmp)] })
            }
            AstNode::AssertEnd => {
                let idx = self.emit(NfaInst::AssertEnd)?;
                let jmp = self.emit(NfaInst::Jmp(0))?;
                Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(jmp)] })
            }
            AstNode::Concat(nodes) => {
                let mut iter = nodes.iter();
                let first = iter.next()?;
                let mut acc = self.compile_node(first, depth + 1)?;
                for n in iter {
                    let next = self.compile_node(n, depth + 1)?;
                    self.patch(&acc.outs, next.start);
                    acc.outs = next.outs;
                }
                Some(acc)
            }
            AstNode::Alt(branches) => {
                let mut iter = branches.iter();
                let first = iter.next()?;
                let mut acc = self.compile_node(first, depth + 1)?;
                for b in iter {
                    let right = self.compile_node(b, depth + 1)?;
                    let split = self.emit(NfaInst::Split(acc.start, right.start))?;
                    let mut outs = acc.outs;
                    outs.extend(right.outs);
                    acc = Frag { start: split, outs };
                }
                Some(acc)
            }
            AstNode::Repeat { inner, min, max } => {
                self.expansions = self.expansions.saturating_add((*min).max(1));
                if self.expansions > MAX_REPEAT_EXPANSION {
                    return None;
                }
                let mut parts: Vec<Frag> = Vec::new();
                for _ in 0..*min {
                    parts.push(self.compile_node(inner, depth + 1)?);
                }
                if let Some(mx) = max {
                    let opt_count = mx.saturating_sub(*min);
                    self.expansions = self.expansions.saturating_add(opt_count);
                    if self.expansions > MAX_REPEAT_EXPANSION {
                        return None;
                    }
                    for _ in 0..opt_count {
                        let f = self.compile_node(inner, depth + 1)?;
                        let split = self.emit(NfaInst::Split(f.start, 0))?;
                        let mut outs = f.outs;
                        outs.push(PatchTarget::SplitB(split));
                        parts.push(Frag { start: split, outs });
                    }
                } else {
                    let f = self.compile_node(inner, depth + 1)?;
                    let split = self.emit(NfaInst::Split(f.start, 0))?;
                    self.patch(&f.outs, split);
                    parts.push(Frag { start: split, outs: vec![PatchTarget::SplitB(split)] });
                }
                if parts.is_empty() {
                    let idx = self.emit(NfaInst::Jmp(0))?;
                    return Some(Frag { start: idx, outs: vec![PatchTarget::Jmp(idx)] });
                }
                let mut iter = parts.into_iter();
                let mut acc = iter.next()?;
                for next in iter {
                    self.patch(&acc.outs, next.start);
                    acc.outs = next.outs;
                }
                Some(acc)
            }
        }
    }
}

impl CompiledRegex {
    /// Compile a pattern into a bounded, linear-time Thompson NFA. Returns `None` on malformed
    /// syntax or patterns exceeding complexity limits.
    pub fn compile(pattern: &str) -> Option<Self> {
        let tokens = lex_regex(pattern)?;
        let ast = parse_ast(&tokens)?;
        let mut builder = NfaBuilder { insts: Vec::new(), expansions: 0 };
        let entry = builder.emit(NfaInst::Jmp(0))?;
        let frag = builder.compile_node(&ast, 0)?;
        let m = builder.emit(NfaInst::Match)?;
        builder.patch(&[PatchTarget::Jmp(entry)], frag.start);
        builder.patch(&frag.outs, m);
        Some(Self { insts: builder.insts })
    }

    /// Run linear-time NFA simulation (unanchored search unless pattern uses `^`/`$`).
    pub fn is_match(&self, text: &str) -> bool {
        let mut budget = MAX_FALLBACK_REGEX_TOTAL_STEPS;
        self.is_match_budgeted(text, &mut budget)
    }

    /// Run linear-time NFA simulation deducting executed VM steps from a caller-owned `budget`.
    pub fn is_match_budgeted(&self, text: &str, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        let t_chars: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
        let n = self.insts.len();
        let mut curr: Vec<usize> = Vec::with_capacity(n);
        let mut next: Vec<usize> = Vec::with_capacity(n);
        let mut stack: Vec<usize> = Vec::with_capacity(n);
        let mut seen: Vec<u32> = vec![0; n];
        let mut gen_id: u32 = 1;
        let per_call_cap = t_chars
            .len()
            .saturating_mul(n)
            .saturating_mul(4)
            .clamp(MAX_VM_STEPS, MAX_FALLBACK_REGEX_TOTAL_STEPS);
        let initial_steps = per_call_cap.min(*budget);
        let mut steps_left = initial_steps;

        let add_closure = |start_pc: usize,
                           pos: usize,
                           text_len: usize,
                           insts: &[NfaInst],
                           out: &mut Vec<usize>,
                           stack: &mut Vec<usize>,
                           seen: &mut [u32],
                           gen_id: u32,
                           steps: &mut usize|
         -> bool {
            stack.clear();
            stack.push(start_pc);
            while let Some(pc) = stack.pop() {
                if *steps == 0 {
                    return false;
                }
                *steps -= 1;
                if pc >= insts.len() || seen[pc] == gen_id {
                    continue;
                }
                seen[pc] = gen_id;
                match &insts[pc] {
                    NfaInst::Match => return true,
                    NfaInst::Jmp(t) => stack.push(*t),
                    NfaInst::Split(a, b) => {
                        stack.push(*b);
                        stack.push(*a);
                    }
                    NfaInst::AssertStart => {
                        if pos == 0 {
                            stack.push(pc + 1);
                        }
                    }
                    NfaInst::AssertEnd => {
                        if pos == text_len {
                            stack.push(pc + 1);
                        }
                    }
                    NfaInst::Any | NfaInst::Lit(_) | NfaInst::Class { .. } => {
                        out.push(pc);
                    }
                }
            }
            false
        };

        let mut matched_any = false;
        'outer: for pos in 0..=t_chars.len() {
            if steps_left == 0 {
                break;
            }
            if add_closure(
                0,
                pos,
                t_chars.len(),
                &self.insts,
                &mut curr,
                &mut stack,
                &mut seen,
                gen_id,
                &mut steps_left,
            ) {
                matched_any = true;
                break;
            }
            if pos == t_chars.len() {
                break;
            }
            let ch = t_chars[pos];
            gen_id = gen_id.wrapping_add(1);
            if gen_id == 0 {
                seen.fill(0);
                gen_id = 1;
            }
            next.clear();
            for &pc in &curr {
                let matched = match &self.insts[pc] {
                    NfaInst::Any => ch != '\n',
                    NfaInst::Lit(expected) => *expected == ch,
                    NfaInst::Class { items, negated } => {
                        let hit = items.iter().any(|it| it.matches(ch));
                        if *negated { !hit } else { hit }
                    }
                    _ => false,
                };
                if matched
                    && add_closure(
                        pc + 1,
                        pos + 1,
                        t_chars.len(),
                        &self.insts,
                        &mut next,
                        &mut stack,
                        &mut seen,
                        gen_id,
                        &mut steps_left,
                    )
                {
                    matched_any = true;
                    break 'outer;
                }
            }
            std::mem::swap(&mut curr, &mut next);
        }
        let spent = initial_steps.saturating_sub(steps_left);
        *budget = budget.saturating_sub(spent);
        matched_any
    }
}

/// Lightweight zero-dependency case-insensitive Thompson NFA regex matcher for `WYVRN.config`
/// `FallbackCommands`. Guaranteed linear time, zero recursion, zero backtracking.
pub fn simple_regex_matches(pattern: &str, text: &str) -> bool {
    CompiledRegex::compile(pattern).is_some_and(|re| re.is_match(text))
}

// ── Game catalog (`HapticFolders`) ──────────────────────────────────────────────────────────

/// One loaded game's WYVRN configuration and cached `.chroma` / `.haps` assets.
#[derive(Clone, Debug, Default)]
pub struct GameCatalogEntry {
    pub name: String,
    pub config: WyvrnConfig,
    /// Normalized lowercase relative stem (forward slashes, no extension) -> decoded `.chroma`.
    pub chroma_assets: HashMap<String, ChromaAnimation>,
    /// Normalized lowercase relative stem (forward slashes, no extension) -> parsed `.haps`.
    pub haps_assets: HashMap<String, HapsFile>,
    /// Indexed `.chroma` paths waiting for first-use decode.
    chroma_paths: HashMap<String, PathBuf>,
    /// Indexed `.haps` paths waiting for first-use decode.
    haps_paths: HashMap<String, PathBuf>,
    /// Cumulative bytes read into this entry (config + assets, bounded by `MAX_CATALOG_TOTAL_BYTES`).
    loaded_bytes: u64,
    /// O(1) basename -> full normalized key index for subfolder-omitted lookups.
    chroma_basenames: HashMap<String, String>,
    /// O(1) basename -> full normalized key index for subfolder-omitted lookups.
    haps_basenames: HashMap<String, String>,
}

impl GameCatalogEntry {
    pub fn insert_chroma(&mut self, stem: &str, anim: ChromaAnimation) {
        let key = normalize_asset_stem(stem);
        let base = key.rsplit('/').next().unwrap_or(&key).to_string();
        self.chroma_basenames.entry(base).or_insert_with(|| key.clone());
        self.chroma_paths.remove(&key);
        self.chroma_assets.insert(key, anim);
    }

    pub fn insert_haps(&mut self, stem: &str, haps: HapsFile) {
        let key = normalize_asset_stem(stem);
        let base = key.rsplit('/').next().unwrap_or(&key).to_string();
        self.haps_basenames.entry(base).or_insert_with(|| key.clone());
        self.haps_paths.remove(&key);
        self.haps_assets.insert(key, haps);
    }

    pub fn index_chroma_path(&mut self, stem: &str, path: PathBuf) {
        let key = normalize_asset_stem(stem);
        let base = key.rsplit('/').next().unwrap_or(&key).to_string();
        self.chroma_basenames.entry(base).or_insert_with(|| key.clone());
        if !self.chroma_assets.contains_key(&key) {
            self.chroma_paths.entry(key).or_insert(path);
        }
    }

    pub fn index_haps_path(&mut self, stem: &str, path: PathBuf) {
        let key = normalize_asset_stem(stem);
        let base = key.rsplit('/').next().unwrap_or(&key).to_string();
        self.haps_basenames.entry(base).or_insert_with(|| key.clone());
        if !self.haps_assets.contains_key(&key) {
            self.haps_paths.entry(key).or_insert(path);
        }
    }

    pub fn get_chroma(&self, stem: &str) -> Option<&ChromaAnimation> {
        let key = normalize_asset_stem(stem);
        self.chroma_assets.get(&key).or_else(|| {
            let base = key.rsplit('/').next().unwrap_or(&key);
            let full = self.chroma_basenames.get(base)?;
            self.chroma_assets.get(full)
        })
    }

    pub fn get_haps(&self, stem: &str) -> Option<&HapsFile> {
        let key = normalize_asset_stem(stem);
        self.haps_assets.get(&key).or_else(|| {
            let base = key.rsplit('/').next().unwrap_or(&key);
            let full = self.haps_basenames.get(base)?;
            self.haps_assets.get(full)
        })
    }

    /// Return a decoded `.chroma` asset, lazily reading and caching its indexed file on first use.
    pub fn get_or_load_chroma(&mut self, stem: &str) -> Option<&ChromaAnimation> {
        let key = normalize_asset_stem(stem);
        let resolved = if self.chroma_assets.contains_key(&key) || self.chroma_paths.contains_key(&key) {
            key
        } else {
            let base = key.rsplit('/').next().unwrap_or(&key);
            self.chroma_basenames.get(base)?.clone()
        };
        if !self.chroma_assets.contains_key(&resolved) {
            if let Some(path) = self.chroma_paths.remove(&resolved) {
                let remaining = MAX_CATALOG_TOTAL_BYTES.saturating_sub(self.loaded_bytes);
                let limit = (crate::adapters::wyvrn_chroma::MAX_CHROMA_FILE_BYTES as u64).min(remaining);
                if let Ok(Some(bytes)) = read_regular_file_bounded(&path, limit) {
                    self.loaded_bytes = self.loaded_bytes.saturating_add(bytes.len() as u64);
                    if let Ok(anim) = ChromaAnimation::decode(&bytes) {
                        self.chroma_assets.insert(resolved.clone(), anim);
                    }
                }
            }
        }
        self.chroma_assets.get(&resolved)
    }

    /// Return a parsed `.haps` asset, lazily reading and caching its indexed file on first use.
    pub fn get_or_load_haps(&mut self, stem: &str) -> Option<&HapsFile> {
        let key = normalize_asset_stem(stem);
        let resolved = if self.haps_assets.contains_key(&key) || self.haps_paths.contains_key(&key) {
            key
        } else {
            let base = key.rsplit('/').next().unwrap_or(&key);
            self.haps_basenames.get(base)?.clone()
        };
        if !self.haps_assets.contains_key(&resolved) {
            if let Some(path) = self.haps_paths.remove(&resolved) {
                let remaining = MAX_CATALOG_TOTAL_BYTES.saturating_sub(self.loaded_bytes);
                let limit = MAX_HAPS_BYTES.min(remaining);
                if let Ok(Some(bytes)) = read_regular_file_bounded(&path, limit) {
                    self.loaded_bytes = self.loaded_bytes.saturating_add(bytes.len() as u64);
                    if let Ok(text) = String::from_utf8(bytes) {
                        if let Ok(haps) = HapsFile::parse_json(&text) {
                            self.haps_assets.insert(resolved.clone(), haps);
                        }
                    }
                }
            }
        }
        self.haps_assets.get(&resolved)
    }
}

fn normalize_asset_stem(stem: &str) -> String {
    let s = stem.replace('\\', "/");
    let s = s.trim_start_matches("./").trim_start_matches('/');
    let lower = s.to_ascii_lowercase();
    lower
        .strip_suffix(".chroma")
        .or_else(|| lower.strip_suffix(".haps"))
        .unwrap_or(&lower)
        .to_string()
}

/// Collection of per-game folders plus the `GenericEvent` library.
///
/// Supports both eager loading ([`Self::load_from_dir`]) and zero-idle-RAM lazy per-game
/// indexing ([`Self::index_from_dir_cancellable`]), where only the active game's `WYVRN.config`,
/// `.chroma`, and `.haps` assets are read into memory on `load_game` and evicted on `unload_game`.
#[derive(Clone, Debug, Default)]
pub struct HapticCatalog {
    /// Lowercase game name -> entry (eagerly inserted or currently active lazy-loaded game).
    pub games: HashMap<String, GameCatalogEntry>,
    /// Lowercase game name -> on-disk folder path for lazy per-game loading.
    pub game_dirs: HashMap<String, (String, PathBuf)>,
    /// Keys in `games` that were loaded lazily from `game_dirs` (safe to evict on unload).
    lazy_loaded: HashSet<String>,
    pub generic: Option<GameCatalogEntry>,
}

impl HapticCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a game entry (or `GenericEvent` if `entry.name` equals `"GenericEvent"`).
    pub fn insert_game(&mut self, entry: GameCatalogEntry) {
        if entry.name.eq_ignore_ascii_case("GenericEvent") {
            self.generic = Some(entry);
        } else {
            let key = entry.name.to_ascii_lowercase();
            self.lazy_loaded.remove(&key);
            self.games.insert(key, entry);
        }
    }

    /// Lookup a game entry case-insensitively.
    pub fn game(&self, name: &str) -> Option<&GameCatalogEntry> {
        self.games.get(&name.to_ascii_lowercase())
    }

    /// Number of indexed games available (eager + lazy directories).
    pub fn available_game_count(&self) -> usize {
        let mut count = self.games.len();
        for k in self.game_dirs.keys() {
            if !self.games.contains_key(k) {
                count += 1;
            }
        }
        count
    }

    /// Index game folder paths under `root` without eagerly reading `.chroma`/`.haps` assets into
    /// memory. Supports full vendor catalogs (261+ games, 23,000+ files, 350+ MiB) with minimal
    /// startup latency and near-zero idle RAM.
    pub fn index_from_dir_cancellable(
        root: &Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> std::io::Result<Self> {
        let mut catalog = Self::new();
        let mut indexed: usize = 0;
        for dir_entry in std::fs::read_dir(root)? {
            if indexed >= MAX_CATALOG_GAMES
                || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            {
                break;
            }
            let dir_entry = dir_entry?;
            let Ok(ft) = dir_entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let path = dir_entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let key = name.to_ascii_lowercase();
            if key == "genericevent" {
                let mut total_bytes: u64 = 0;
                if let Ok(Some(entry)) = index_game_folder(&path, name, &mut total_bytes, cancel) {
                    catalog.generic = Some(entry);
                }
            } else {
                catalog.game_dirs.insert(key, (name.to_string(), path));
            }
            indexed += 1;
        }
        Ok(catalog)
    }

    /// Ensure `name` is loaded if it exists in `game_dirs` (no-op if already loaded eagerly).
    pub fn ensure_game_loaded(
        &mut self,
        name: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        let key = name.to_ascii_lowercase();
        if self.games.contains_key(&key) {
            return true;
        }
        let Some((orig_name, dir)) = self.game_dirs.get(&key).cloned() else {
            return false;
        };
        let mut total_bytes: u64 = 0;
        if let Ok(Some(entry)) = load_game_folder(&dir, &orig_name, &mut total_bytes, cancel) {
            self.games.insert(key.clone(), entry);
            self.lazy_loaded.insert(key);
            true
        } else {
            false
        }
    }

    /// Ensure `name`'s `WYVRN.config` and asset paths are indexed (no-op if already present).
    ///
    /// Unlike [`Self::ensure_game_loaded`], `.chroma` and `.haps` files are only decoded on first
    /// playback instead of opening thousands of files synchronously when a game launches.
    pub fn ensure_game_indexed(
        &mut self,
        name: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        let key = name.to_ascii_lowercase();
        if self.games.contains_key(&key) {
            return true;
        }
        let Some((orig_name, dir)) = self.game_dirs.get(&key).cloned() else {
            return false;
        };
        let mut total_bytes: u64 = 0;
        if let Ok(Some(entry)) = index_game_folder(&dir, &orig_name, &mut total_bytes, cancel) {
            self.games.insert(key.clone(), entry);
            self.lazy_loaded.insert(key);
            true
        } else {
            false
        }
    }

    /// Evict a lazily-loaded game's assets from RAM on `unload_game` (preserves eager entries).
    pub fn evict_lazy(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        if self.lazy_loaded.remove(&key) {
            self.games.remove(&key);
        }
    }

    /// Load all game folders from a `HapticFolders` root directory on disk (case-insensitive
    /// `wyvrn.config` resolution for Linux/Windows parity).
    pub fn load_from_dir(root: &Path) -> std::io::Result<Self> {
        Self::load_from_dir_cancellable(root, None)
    }

    /// Load all game folders from a `HapticFolders` root directory while checking an optional
    /// cancellation flag between folders and skipping symlinks.
    pub fn load_from_dir_cancellable(
        root: &Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> std::io::Result<Self> {
        let mut catalog = Self::new();
        let mut total_bytes: u64 = 0;
        let mut loaded_games: usize = 0;
        for dir_entry in std::fs::read_dir(root)? {
            if loaded_games >= MAX_CATALOG_GAMES
                || total_bytes >= MAX_CATALOG_TOTAL_BYTES
                || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            {
                break;
            }
            let dir_entry = dir_entry?;
            let Ok(ft) = dir_entry.file_type() else { continue };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let path = dir_entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Ok(Some(entry)) = load_game_folder(&path, name, &mut total_bytes, cancel) {
                catalog.insert_game(entry);
                loaded_games += 1;
            }
        }
        Ok(catalog)
    }

    /// Merge `overlay` on top of `self` (user-authored local game packs override vendor packs).
    pub fn merge_overlay(&mut self, overlay: Self) {
        for (k, v) in overlay.game_dirs {
            // Evict any earlier vendor pack for `k` so the user overlay directory takes precedence.
            self.games.remove(&k);
            self.lazy_loaded.remove(&k);
            self.game_dirs.insert(k, v);
        }
        for (k, v) in overlay.games {
            self.lazy_loaded.remove(&k);
            self.games.insert(k, v);
        }
        if let Some(g) = overlay.generic {
            self.generic = Some(g);
        }
    }

    /// Verify a downloaded `hapticFolders` ZIP archive against a manifest SHA-256 hex digest
    /// using `neuron-host`'s zero-dep SHA-256 implementation.
    pub fn verify_manifest_sha256(zip_bytes: &[u8], expected_hex: &str) -> bool {
        let digest = crate::crypto::sha256(zip_bytes);
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex.eq_ignore_ascii_case(expected_hex.trim())
    }

    /// Default Windows `HapticFolders` install directories checked by Synapse/Interhaptics.
    ///
    /// On Windows, reads `ProgramFiles(x86)`, `ProgramFiles`, and `ProgramData` (falling back to
    /// the standard `C:\` locations when unset) and deduplicates ASCII-case-insensitively while
    /// preserving priority order. Returns an empty list on non-Windows platforms so POSIX callers
    /// never resolve literal backslash relative paths.
    #[must_use]
    pub fn default_windows_dirs() -> Vec<PathBuf> {
        #[cfg(not(windows))]
        {
            Vec::new()
        }
        #[cfg(windows)]
        {
            let mut dirs: Vec<PathBuf> = Vec::with_capacity(3);
            let mut push_unique = |base: PathBuf| {
                let candidate = base.join("Interhaptics").join("HapticFolders");
                let cand_str = candidate.to_string_lossy();
                if !dirs
                    .iter()
                    .any(|existing| existing.to_string_lossy().eq_ignore_ascii_case(&cand_str))
                {
                    dirs.push(candidate);
                }
            };
            if let Some(pf86) = std::env::var_os("ProgramFiles(x86)").filter(|v| !v.is_empty()) {
                push_unique(PathBuf::from(pf86));
            } else {
                push_unique(PathBuf::from(r"C:\Program Files (x86)"));
            }
            if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
                push_unique(PathBuf::from(pf));
            } else {
                push_unique(PathBuf::from(r"C:\Program Files"));
            }
            if let Some(pd) = std::env::var_os("ProgramData").filter(|v| !v.is_empty()) {
                push_unique(PathBuf::from(pd));
            } else {
                push_unique(PathBuf::from(r"C:\ProgramData"));
            }
            dirs
        }
    }
}


/// Errors returned by [`HapticCatalog::sanitize_archive_entry_path`] and archive import helpers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZipImportError {
    Sha256Mismatch,
    InvalidArchive(String),
    PathTraversal(String),
    SizeLimitExceeded(usize),
    Io(String),
}

impl std::fmt::Display for ZipImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sha256Mismatch => write!(f, "catalog ZIP SHA-256 digest mismatch"),
            Self::InvalidArchive(e) => write!(f, "invalid catalog ZIP archive: {e}"),
            Self::PathTraversal(p) => write!(f, "unsafe path in catalog ZIP: {p}"),
            Self::SizeLimitExceeded(n) => write!(f, "catalog ZIP decompressed size exceeded {n} bytes"),
            Self::Io(e) => write!(f, "catalog ZIP I/O error: {e}"),
        }
    }
}

impl std::error::Error for ZipImportError {}

impl HapticCatalog {
    /// Normalize and validate a catalog archive entry path (converts Windows `\` separators to
    /// `/`, strips an optional top-level `hapticFolders/` wrapper, and rejects absolute paths,
    /// drive letters/ADS `:`, and `..` traversal components).
    pub fn sanitize_archive_entry_path(raw_name: &str) -> Result<Option<PathBuf>, ZipImportError> {
        if raw_name.contains('\0') {
            return Err(ZipImportError::PathTraversal(raw_name.to_string()));
        }
        let normalized = raw_name.replace('\\', "/");
        if normalized.starts_with('/') || normalized.contains(':') {
            return Err(ZipImportError::PathTraversal(normalized));
        }
        let stripped = if normalized
            .as_bytes()
            .get(..14)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"hapticfolders/"))
        {
            &normalized[14..]
        } else {
            normalized.as_str()
        };
        if stripped.is_empty() || stripped.ends_with('/') {
            return Ok(None);
        }
        let mut rel = PathBuf::new();
        for comp in stripped.split('/') {
            if comp.is_empty() || comp == "." {
                continue;
            }
            if comp == ".."
                || comp.ends_with('.')
                || comp.ends_with(' ')
                || comp
                    .chars()
                    .any(|ch| ch.is_ascii_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
                || is_windows_reserved_name(comp)
            {
                return Err(ZipImportError::PathTraversal(normalized));
            }
            rel.push(comp);
        }
        if rel.as_os_str().is_empty() {
            Ok(None)
        } else {
            Ok(Some(rel))
        }
    }
}

fn read_regular_file_bounded(path: &Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let meta_no_follow = std::fs::symlink_metadata(path)?;
        if meta_no_follow.file_type().is_symlink() || !meta_no_follow.is_file() {
            return Ok(None);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        opts.custom_flags(0x20000);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        opts.custom_flags(0x10000);
        #[cfg(target_os = "macos")]
        opts.custom_flags(0x0100);
        match opts.open(path) {
            Ok(f) => f,
            // ELOOP (40 on Linux, 62 on macOS): symlink swapped in after metadata check -> skip.
            Err(e) if matches!(e.raw_os_error(), Some(40 | 62)) => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        if meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || !meta.is_file()
        {
            return Ok(None);
        }
        file
    };
    #[cfg(all(not(unix), not(windows)))]
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit {
        return Ok(None);
    }
    let cap = usize::try_from(meta.len().min(limit)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn load_game_folder(
    dir: &Path,
    name: &str,
    total_bytes: &mut u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<Option<GameCatalogEntry>> {
    load_game_folder_with_mode(dir, name, total_bytes, cancel, true)
}

fn index_game_folder(
    dir: &Path,
    name: &str,
    total_bytes: &mut u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<Option<GameCatalogEntry>> {
    load_game_folder_with_mode(dir, name, total_bytes, cancel, false)
}

fn load_game_folder_with_mode(
    dir: &Path,
    name: &str,
    total_bytes: &mut u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    eager: bool,
) -> std::io::Result<Option<GameCatalogEntry>> {
    if *total_bytes >= MAX_CATALOG_TOTAL_BYTES
        || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Ok(None);
    }
    let mut config_path: Option<PathBuf> = None;
    for entry in std::fs::read_dir(dir)? {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return Ok(None);
        }
        let entry = entry?;
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let p = entry.path();
        if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
            let lower = fname.to_ascii_lowercase();
            if lower == "wyvrn.config" || lower.ends_with(".config") {
                config_path = Some(p);
                if lower == "wyvrn.config" {
                    break;
                }
            }
        }
    }
    let Some(cfg_path) = config_path else {
        return Ok(None);
    };
    let remaining = MAX_CATALOG_TOTAL_BYTES.saturating_sub(*total_bytes);
    let Some(cfg_bytes) = read_regular_file_bounded(&cfg_path, MAX_CONFIG_BYTES.min(remaining))? else {
        return Ok(None);
    };
    let cfg_len = cfg_bytes.len() as u64;
    *total_bytes = total_bytes.saturating_add(cfg_len);
    let Ok(text) = String::from_utf8(cfg_bytes) else {
        return Ok(None);
    };
    let Ok(config) = WyvrnConfig::parse_json(&text) else {
        return Ok(None);
    };
    let mut entry = GameCatalogEntry {
        name: name.to_string(),
        config,
        chroma_assets: HashMap::new(),
        haps_assets: HashMap::new(),
        chroma_paths: HashMap::new(),
        haps_paths: HashMap::new(),
        loaded_bytes: cfg_len,
        chroma_basenames: HashMap::new(),
        haps_basenames: HashMap::new(),
    };
    let mut loaded_files = 0usize;
    let mut scanned_entries = 0usize;
    walk_assets(
        dir,
        dir,
        &mut entry,
        0,
        &mut loaded_files,
        &mut scanned_entries,
        total_bytes,
        cancel,
        eager,
    )?;
    entry.loaded_bytes = *total_bytes;
    Ok(Some(entry))
}

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HAPS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CATALOG_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CATALOG_GAMES: usize = 1024;
const MAX_WALK_DEPTH: usize = 16;
const MAX_CATALOG_FILES: usize = 16_384;
const MAX_SCANNED_ENTRIES: usize = 32_768;
const MAX_SUBDIRS_PER_DIR: usize = 256;

fn is_windows_reserved_name(comp: &str) -> bool {
    let trimmed = comp.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_assets(
    root: &Path,
    dir: &Path,
    entry: &mut GameCatalogEntry,
    depth: usize,
    loaded_files: &mut usize,
    scanned_entries: &mut usize,
    total_bytes: &mut u64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    eager: bool,
) -> std::io::Result<()> {
    if depth >= MAX_WALK_DEPTH
        || *loaded_files >= MAX_CATALOG_FILES
        || *scanned_entries >= MAX_SCANNED_ENTRIES
        || *total_bytes >= MAX_CATALOG_TOTAL_BYTES
        || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Ok(());
    }
    // Collect subdirectories before recursing so the parent `ReadDir` FD closes first
    // (important on macOS where default `RLIMIT_NOFILE` is 256).
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for item in std::fs::read_dir(dir)? {
        if *loaded_files >= MAX_CATALOG_FILES
            || *scanned_entries >= MAX_SCANNED_ENTRIES
            || *total_bytes >= MAX_CATALOG_TOTAL_BYTES
            || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Ok(());
        }
        *scanned_entries += 1;
        let item = item?;
        let Ok(ft) = item.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let p = item.path();
        if ft.is_dir() {
            if subdirs.len() < MAX_SUBDIRS_PER_DIR {
                subdirs.push(p);
            }
        } else if ft.is_file() {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            let rel = p.strip_prefix(root).unwrap_or(&p);
            let rel_str = rel.to_string_lossy().into_owned();
            let remaining = MAX_CATALOG_TOTAL_BYTES.saturating_sub(*total_bytes);
            match ext.as_deref() {
                Some("chroma") => {
                    *loaded_files += 1;
                    if eager {
                        let limit = (crate::adapters::wyvrn_chroma::MAX_CHROMA_FILE_BYTES as u64)
                            .min(remaining);
                        if let Ok(Some(bytes)) = read_regular_file_bounded(&p, limit) {
                            *total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                            if let Ok(anim) = ChromaAnimation::decode(&bytes) {
                                entry.insert_chroma(&rel_str, anim);
                            }
                        }
                    } else {
                        entry.index_chroma_path(&rel_str, p);
                    }
                }
                Some("haps") => {
                    *loaded_files += 1;
                    if eager {
                        let limit = MAX_HAPS_BYTES.min(remaining);
                        if let Ok(Some(bytes)) = read_regular_file_bounded(&p, limit) {
                            *total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                            if let Ok(text) = String::from_utf8(bytes) {
                                if let Ok(haps) = HapsFile::parse_json(&text) {
                                    entry.insert_haps(&rel_str, haps);
                                }
                            }
                        }
                    } else {
                        entry.index_haps_path(&rel_str, p);
                    }
                }
                _ => {}
            }
        }
    }
    for sub in subdirs {
        if *loaded_files >= MAX_CATALOG_FILES
            || *scanned_entries >= MAX_SCANNED_ENTRIES
            || *total_bytes >= MAX_CATALOG_TOTAL_BYTES
            || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            break;
        }
        walk_assets(
            root,
            &sub,
            entry,
            depth + 1,
            loaded_files,
            scanned_entries,
            total_bytes,
            cancel,
            eager,
        )?;
    }
    Ok(())
}

// ── Per-category playback state machine & `WyvrnAdapter` ────────────────────────────────────

#[derive(Clone, Debug)]
struct PlayingAnim {
    playback_id: u64,
    command_id: String,
    effect_stem: String,
    anim: ChromaAnimation,
    looping: bool,
    priority: WyvrnPriority,
    elapsed_secs: f32,
    last_frame_idx: usize,
}

#[derive(Clone, Debug)]
struct CrossfadeState {
    from_frame: Vec<Rgb>,
    from_rows: usize,
    from_cols: usize,
    elapsed_secs: f32,
    total_secs: f32,
}

#[derive(Clone, Debug, Default)]
struct CategoryState {
    idle: Option<PlayingAnim>,
    active: Option<PlayingAnim>,
    pushed: Vec<PlayingAnim>,
    crossfade: Option<CrossfadeState>,
}

#[derive(Clone, Copy, Debug)]
struct ActiveHotkey {
    color: Rgb,
    /// `None` = persist until overwritten/cleared; `Some(n)` = remaining advancing frames.
    remaining_frames: Option<u32>,
}

/// Priority for unmatched WYVRN cross-surface projections: strictly above `band::BASE` and
/// `band::AMBIENT`, and strictly below `band::SESSION` so native Chroma SHM/REST/OpenRGB
/// per-device claims always win deterministically over projected fallbacks.
const WYVRN_PROJECTION_PRIORITY: i32 = band::SESSION - 1;

/// Lightweight fingerprint of the last frame written to a `SurfaceClaim`.
/// When unchanged on a 30 Hz tick (e.g. static/idle or <30 FPS animation between frames),
/// `paint_all_surfaces` skips resampling, allocations, and locking `cells`, only refreshing the lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderKey {
    playback_id: u64,
    frame_idx: usize,
    is_projected: bool,
    crossfade_active: bool,
    hotkey_gen: u64,
    has_hotkeys: bool,
    grid: Option<(usize, usize)>,
    matrix_map_len: usize,
}

/// Claimed PolicyLayer handle + shared pixel buffer per surface.
struct SurfaceClaim {
    id: LayerId,
    leds: usize,
    priority: i32,
    last_key: Option<RenderKey>,
    cells: Arc<Mutex<Vec<Option<Rgb>>>>,
}

/// Pure WYVRN protocol adapter driving [`HostApi`] lighting surfaces (through [`PolicyLayer`]),
/// [`HapticMixer`], and bus telemetry.
pub struct WyvrnAdapter {
    catalog: HapticCatalog,
    policy: Arc<PaintPolicy>,
    project_unmatched: bool,
    active_game: Option<String>,
    active_pid: Option<u32>,
    pid_alive_probe: fn(u32) -> bool,
    owner: Option<SourceId>,
    layers: HashMap<String, SurfaceClaim>,
    categories: HashMap<ChromaCategory, CategoryState>,
    hotkeys: HashMap<(usize, usize), ActiveHotkey>,
    hotkey_gen: u64,
    next_playback_id: u64,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    scratch_rgb: Vec<Rgb>,
    scratch_from: Vec<Rgb>,
    cooldown_accum_secs: f32,
    pub haptics: HapticMixer,
    last_tick: Option<Instant>,
    origin: Option<Instant>,
    event_count: u64,
    last_event: Option<String>,
}

impl WyvrnAdapter {
    /// Construct a new adapter backed by `catalog` with default (identity, instant-fade) policy.
    pub fn new(catalog: HapticCatalog) -> Self {
        Self::with_policy(catalog, PaintPolicy::opaque())
    }

    /// Construct a new adapter backed by `catalog` and shared [`PaintPolicy`] (hue/sat/brightness
    /// lens, blend mode, fade ramp, and per-device scope toggles).
    pub fn with_policy(catalog: HapticCatalog, policy: Arc<PaintPolicy>) -> Self {
        Self {
            catalog,
            policy,
            project_unmatched: true,
            active_game: None,
            active_pid: None,
            pid_alive_probe: default_pid_alive,
            owner: None,
            layers: HashMap::new(),
            categories: HashMap::new(),
            hotkeys: HashMap::new(),
            hotkey_gen: 0,
            next_playback_id: 1,
            cancel: None,
            scratch_rgb: Vec::new(),
            scratch_from: Vec::new(),
            cooldown_accum_secs: 0.0,
            haptics: HapticMixer::new(),
            last_tick: None,
            origin: None,
            event_count: 0,
            last_event: None,
        }
    }

    /// Currently loaded game title (if any).
    pub fn active_game(&self) -> Option<&str> {
        self.active_game.as_deref()
    }

    /// PID of the currently loaded game (if supplied by `v1;load` / `v1;play`).
    pub fn active_pid(&self) -> Option<u32> {
        self.active_pid
    }

    /// Arbiter [`SourceId`] owned by the currently loaded game session (if any).
    pub fn owner(&self) -> Option<SourceId> {
        self.owner
    }

    /// True when WYVRN currently holds at least one direct (`band::SESSION`) lighting layer on a
    /// surface (excluding lower-priority `WYVRN_PROJECTION_PRIORITY` fallbacks so Chroma SHM
    /// promotion is never suppressed by an unmatched projection).
    pub fn has_lighting_claims(&self) -> bool {
        self.layers.values().any(|c| c.priority >= band::SESSION)
    }

    /// Total number of `play` events processed.
    pub fn event_count(&self) -> u64 {
        self.event_count
    }

    /// Most recent WYVRN event summary (if any) for UI telemetry.
    pub fn last_event(&self) -> Option<&str> {
        self.last_event.as_deref()
    }

    /// Number of games indexed in the active [`HapticCatalog`].
    pub fn catalog_game_count(&self) -> usize {
        self.catalog.available_game_count()
    }

    /// Replace or hot-reload the backing [`HapticCatalog`].
    pub fn set_catalog(&mut self, catalog: HapticCatalog) {
        self.catalog = catalog;
    }

    /// Hot-reload the backing [`HapticCatalog`], re-loading any currently active game so
    /// newly fetched or overlaid configs take effect without restarting the game.
    pub fn reload_catalog(
        &mut self,
        catalog: HapticCatalog,
        host: &mut dyn HostApi,
        now: Instant,
    ) {
        self.catalog = catalog;
        if let Some(name) = self.active_game.clone() {
            let pid = self.active_pid;
            let origin = *self.origin.get_or_insert(now);
            let now_secs = now.saturating_duration_since(origin).as_secs_f64();
            self.load_game(&name, pid, host, now, now_secs);
        }
    }

    /// Wire an optional cancellation flag (e.g. `WyvrnPump`'s `stop_flag`) so lazy game loads
    /// abort immediately during host shutdown instead of blocking teardown.
    pub fn set_cancel_flag(&mut self, cancel: Arc<std::sync::atomic::AtomicBool>) {
        self.cancel = Some(cancel);
    }

    /// Override the process-liveness probe (used by tests to simulate crashed game PIDs).
    pub fn set_pid_alive_probe(&mut self, probe: fn(u32) -> bool) {
        self.pid_alive_probe = probe;
    }

    fn alloc_playback_id(&mut self) -> u64 {
        let id = self.next_playback_id;
        self.next_playback_id = self.next_playback_id.wrapping_add(1).max(1);
        id
    }

    /// Process a raw wire record string from `Global\{280F4D44-...}` or `ChromaFakeClientData.txt`.
    pub fn handle_wire_line(&mut self, line: &str, host: &mut dyn HostApi, now: Instant) -> bool {
        let Some(cmd) = WyvrnWireCommand::parse(line) else {
            return false;
        };
        self.handle_command(&cmd, host, now);
        true
    }

    fn session_owned_by_other_live(&self, req_pid: Option<u32>) -> bool {
        let Some(cur_pid) = self.active_pid else {
            return false;
        };
        if req_pid == Some(cur_pid) {
            return false;
        }
        (self.pid_alive_probe)(cur_pid)
    }

    /// Execute a parsed [`WyvrnWireCommand`] against `host`.
    pub fn handle_command(
        &mut self,
        cmd: &WyvrnWireCommand,
        host: &mut dyn HostApi,
        now: Instant,
    ) {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();

        match cmd {
            WyvrnWireCommand::Load { game_name, pid } => {
                let req_pid = (*pid).filter(|&p| p != 0);
                if self.session_owned_by_other_live(req_pid) {
                    return;
                }
                self.load_game(game_name, *pid, host, now, now_secs);
            }
            WyvrnWireCommand::Unload { game_name, pid } => {
                let name_ok = self
                    .active_game
                    .as_deref()
                    .is_some_and(|g| !game_name.is_empty() && g.eq_ignore_ascii_case(game_name));
                let pid_ok = match (self.active_pid, *pid) {
                    (Some(cur), Some(req)) => cur == req,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                if name_ok && pid_ok {
                    self.unload_game(host);
                }
            }
            // Note: the `v1;stop;` wire format carries no caller PID, so authorization cannot
            // distinguish the owning game from another local writer on the shared ring.
            WyvrnWireCommand::Stop { event_name } => match event_name {
                Some(ev) if !ev.is_empty() => {
                    self.haptics.interrupt_commands(std::slice::from_ref(ev));
                    if self.haptics.active_count() == 0 {
                        host.publish("wyvrn.haptic_active", Value::Bool(false));
                    }
                    for st in self.categories.values_mut() {
                        st.pushed.retain(|a| !a.command_id.eq_ignore_ascii_case(ev));
                        if st
                            .active
                            .as_ref()
                            .is_some_and(|a| a.command_id.eq_ignore_ascii_case(ev))
                        {
                            st.active = st.pushed.pop();
                            st.crossfade = None;
                        }
                    }
                    self.paint_all_surfaces(host, now);
                }
                _ => {
                    self.haptics.stop_all();
                    host.publish("wyvrn.haptic_active", Value::Bool(false));
                }
            },
            WyvrnWireCommand::Play {
                event_name,
                game_name,
                pid,
                fallback_event,
                ..
            } => {
                let req_pid = (*pid).filter(|&p| p != 0);
                if let Some(g) = game_name.as_deref().filter(|s| !s.trim().is_empty()) {
                    let same_game = self
                        .active_game
                        .as_deref()
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(g));
                    if !same_game {
                        if self.session_owned_by_other_live(req_pid) {
                            return;
                        }
                        self.load_game(g, *pid, host, now, now_secs);
                    } else if let (Some(cur_pid), Some(p)) = (self.active_pid, req_pid) {
                        if cur_pid != p {
                            if (self.pid_alive_probe)(cur_pid) {
                                return;
                            }
                            // Same game relaunched with a new PID after an unclean exit: reload cleanly.
                            self.load_game(g, *pid, host, now, now_secs);
                        }
                    }
                } else if let (Some(cur_pid), Some(p)) = (self.active_pid, req_pid) {
                    if cur_pid != p {
                        if (self.pid_alive_probe)(cur_pid) {
                            return;
                        }
                        // Dead session with no game_name to reload: unload cleanly and drop.
                        self.unload_game(host);
                        return;
                    }
                }
                self.dispatch_event_name(event_name, fallback_event.as_deref(), host, now, now_secs);
            }
        }
    }

    fn load_game(
        &mut self,
        game_name: &str,
        pid: Option<u32>,
        host: &mut dyn HostApi,
        now: Instant,
        now_secs: f64,
    ) {
        self.unload_game(host);
        if self
            .cancel
            .as_deref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            return;
        }
        let _ = self.catalog.ensure_game_indexed(game_name, self.cancel.as_deref());
        if self
            .cancel
            .as_deref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        {
            self.catalog.evict_lazy(game_name);
            return;
        }
        let owner = host.next_source();
        host.label_source(owner, &format!("wyvrn: {game_name}"));
        self.owner = Some(owner);
        self.active_game = Some(game_name.to_string());
        self.active_pid = pid.filter(|&p| p != 0);
        self.last_tick = Some(now);
        host.publish("wyvrn.active_game", Value::Text(game_name.to_string()));

        // Fire the automatic `"Start"` command if defined in the game's `WYVRN.config`.
        self.dispatch_event_name("Start", None, host, now, now_secs);
    }

    /// Release all lighting claims, stop haptics, and clear active session state.
    pub fn unload_game(&mut self, host: &mut dyn HostApi) {
        if let Some(owner) = self.owner.take() {
            host.release_owner(owner);
        }
        self.layers.clear();
        self.categories.clear();
        self.hotkeys.clear();
        self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
        self.cooldown_accum_secs = 0.0;
        self.last_tick = None;
        self.haptics.stop_all();
        if let Some(prev) = self.active_game.take() {
            self.catalog.evict_lazy(&prev);
        }
        self.active_pid = None;
        self.last_event = None;
        host.publish("wyvrn.active_game", Value::Text(String::new()));
        host.publish("wyvrn.haptic_active", Value::Bool(false));
    }

    fn dispatch_event_name(
        &mut self,
        raw_event: &str,
        wire_fallback: Option<&str>,
        host: &mut dyn HostApi,
        now: Instant,
        now_secs: f64,
    ) {
        let parsed = ParsedEventName::parse(raw_event);
        self.event_count += 1;
        let summary: String = raw_event.chars().take(128).collect();
        self.last_event = Some(summary.clone());
        host.publish("wyvrn.last_event", Value::Text(summary));
        host.publish("wyvrn.event_count", Value::Int(self.event_count as i64));

        if parsed.stop_haptics {
            self.haptics.stop_all();
            host.publish("wyvrn.haptic_active", Value::Bool(false));
            return;
        }
        if parsed.clear_hotkeys {
            self.hotkeys.clear();
        self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
            self.paint_all_surfaces(host, now);
            return;
        }

        // Resolution order:
        // 1. Game config (`AliasEvents` -> `ExternalCommands` -> `FallbackCommands`)
        // 2. If unmatched and `;fallback=` (or wire `fallbackEvent`), repeat against game config
        // 3. `GenericEvent` library (for primary event, then fallback event)
        let fallback_str = parsed.fallback.as_deref().or(wire_fallback);
        let resolved = self.resolve_command_and_source(&parsed.event, fallback_str);
        let Some((is_generic, cmd_spec)) = resolved else {
            return;
        };

        // Expand `Interrupts_Commands`.
        let (interrupt_all, interrupt_ids) = if is_generic {
            self.catalog
                .generic
                .as_ref()
                .map_or((false, Vec::new()), |g| g.config.expand_interrupts(&cmd_spec.interrupts))
        } else {
            self.active_game
                .as_deref()
                .and_then(|n| self.catalog.game(n))
                .map_or((false, Vec::new()), |g| g.config.expand_interrupts(&cmd_spec.interrupts))
        };

        if interrupt_all {
            self.haptics.stop_all();
            host.publish("wyvrn.haptic_active", Value::Bool(false));
            for st in self.categories.values_mut() {
                st.active = None;
                st.pushed.clear();
                st.crossfade = None;
            }
        } else if !interrupt_ids.is_empty() {
            self.haptics.interrupt_commands(&interrupt_ids);
            if self.haptics.active_count() == 0 {
                host.publish("wyvrn.haptic_active", Value::Bool(false));
            }
            for st in self.categories.values_mut() {
                st.pushed.retain(|a| {
                    !interrupt_ids
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(&a.command_id))
                });
                if st.active.as_ref().is_some_and(|a| {
                    interrupt_ids
                        .iter()
                        .any(|id| id.eq_ignore_ascii_case(&a.command_id))
                }) {
                    st.active = st.pushed.pop();
                    st.crossfade = None;
                }
            }
        }

        // Apply Chroma events (unless `_Haptic` filter).
        if parsed.channel != EventChannelFilter::HapticOnly {
            for ce in &cmd_spec.chroma_events {
                self.apply_chroma_event(&cmd_spec.id, ce, &parsed, is_generic);
            }
            self.paint_all_surfaces(host, now);
        }

        // Apply Haptic events (unless `_Chroma` filter).
        if parsed.channel != EventChannelFilter::ChromaOnly {
            for he in &cmd_spec.haptic_events {
                if let Some(haps) = self.lookup_haps_mut(&he.haptic_effect, is_generic).cloned() {
                    self.haptics.trigger(
                        &cmd_spec.id,
                        haps,
                        he.priority,
                        he.mixing,
                        he.loop_count,
                        he.targeting.clone(),
                        now_secs,
                    );
                }
            }
            host.publish("wyvrn.haptic_active", Value::Bool(self.haptics.active_count() > 0));
        }
    }

    fn resolve_command_and_source(
        &self,
        primary: &str,
        fallback: Option<&str>,
    ) -> Option<(bool, WyvrnCommandSpec)> {
        if let Some(game) = self.active_game.as_deref().and_then(|n| self.catalog.game(n)) {
            if let Some(cmd) = game.config.resolve(primary) {
                return Some((false, cmd.clone()));
            }
            if let Some(fb) = fallback {
                if let Some(cmd) = game.config.resolve(fb) {
                    return Some((false, cmd.clone()));
                }
            }
        }
        if let Some(gen_entry) = &self.catalog.generic {
            if let Some(cmd) = gen_entry.config.resolve(primary) {
                return Some((true, cmd.clone()));
            }
            if let Some(fb) = fallback {
                if let Some(cmd) = gen_entry.config.resolve(fb) {
                    return Some((true, cmd.clone()));
                }
            }
        }
        None
    }

    fn lookup_chroma_mut(&mut self, stem: &str, prefer_generic: bool) -> Option<&ChromaAnimation> {
        let game_key = self.active_game.as_deref().map(str::to_ascii_lowercase);
        let found_in_generic = if prefer_generic {
            if self.catalog.generic.as_mut().and_then(|g| g.get_or_load_chroma(stem)).is_some() {
                Some(true)
            } else if game_key
                .as_deref()
                .and_then(|k| self.catalog.games.get_mut(k))
                .and_then(|g| g.get_or_load_chroma(stem))
                .is_some()
            {
                Some(false)
            } else {
                None
            }
        } else if game_key
            .as_deref()
            .and_then(|k| self.catalog.games.get_mut(k))
            .and_then(|g| g.get_or_load_chroma(stem))
            .is_some()
        {
            Some(false)
        } else if self.catalog.generic.as_mut().and_then(|g| g.get_or_load_chroma(stem)).is_some() {
            Some(true)
        } else {
            None
        };
        match found_in_generic {
            Some(true) => self.catalog.generic.as_ref()?.get_chroma(stem),
            Some(false) => self.catalog.games.get(game_key.as_deref()?)?.get_chroma(stem),
            None => None,
        }
    }

    fn lookup_haps_mut(&mut self, stem: &str, prefer_generic: bool) -> Option<&HapsFile> {
        let game_key = self.active_game.as_deref().map(str::to_ascii_lowercase);
        let found_in_generic = if prefer_generic {
            if self.catalog.generic.as_mut().and_then(|g| g.get_or_load_haps(stem)).is_some() {
                Some(true)
            } else if game_key
                .as_deref()
                .and_then(|k| self.catalog.games.get_mut(k))
                .and_then(|g| g.get_or_load_haps(stem))
                .is_some()
            {
                Some(false)
            } else {
                None
            }
        } else if game_key
            .as_deref()
            .and_then(|k| self.catalog.games.get_mut(k))
            .and_then(|g| g.get_or_load_haps(stem))
            .is_some()
        {
            Some(false)
        } else if self.catalog.generic.as_mut().and_then(|g| g.get_or_load_haps(stem)).is_some() {
            Some(true)
        } else {
            None
        };
        match found_in_generic {
            Some(true) => self.catalog.generic.as_ref()?.get_haps(stem),
            Some(false) => self.catalog.games.get(game_key.as_deref()?)?.get_haps(stem),
            None => None,
        }
    }

    fn apply_chroma_event(
        &mut self,
        command_id: &str,
        ce: &ChromaEventSpec,
        parsed: &ParsedEventName,
        is_generic: bool,
    ) {
        if ce.clear_hotkeys_all {
            self.hotkeys.clear();
        self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
        }
        if ce.stop_all {
            for st in self.categories.values_mut() {
                st.active = None;
                st.pushed.clear();
                st.crossfade = None;
            }
            return;
        }
        if let Some(cat) = ce.stop_category {
            if let Some(st) = self.categories.get_mut(&cat) {
                st.active = None;
                st.pushed.clear();
                st.crossfade = None;
            }
            return;
        }
        if ce.idle == Some(IdleDirective::NoneAll) {
            for st in self.categories.values_mut() {
                st.idle = None;
            }
            return;
        }

        // Determine hotkeys list (config `Hotkeys` or `SetEventName` `;hotkeys=`).
        let hotkeys_list: &[String] = if ce.hotkeys.is_empty() {
            &parsed.hotkeys
        } else {
            &ce.hotkeys
        };
        // Config `Hotkey_Cooldown` overrides `SetEventName` `;hotkey_cooldown=`.
        let cooldown = ce.hotkey_cooldown.or(parsed.hotkey_cooldown);

        // Hotkey-only overlay mode: do NOT replace the full keyboard animation.
        if !hotkeys_list.is_empty() {
            let color = self
                .lookup_chroma_mut(&ce.chroma_effect, is_generic)
                .and_then(first_nonzero_color)
                .unwrap_or(Rgb(255, 255, 255));
            for hk in hotkeys_list {
                let Some(coord) = wyvrn_key_to_matrix(hk) else {
                    continue;
                };
                match cooldown {
                    Some(n) if n <= 0 => {
                        if self.hotkeys.remove(&coord).is_some() {
                            self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
                        }
                    }
                    Some(n) => {
                        self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
                        self.hotkeys.insert(
                            coord,
                            ActiveHotkey {
                                color,
                                remaining_frames: Some(n as u32),
                            },
                        );
                    }
                    None => {
                        self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
                        self.hotkeys.insert(
                            coord,
                            ActiveHotkey {
                                color,
                                remaining_frames: None,
                            },
                        );
                    }
                }
            }
            return;
        }

        let Some(cat) = self
            .lookup_chroma_mut(&ce.chroma_effect, is_generic)
            .map(|a| a.device.category())
        else {
            return;
        };
        let st = self.categories.entry(cat).or_default();

        if ce.stop_animation {
            st.pushed
                .retain(|a| !a.effect_stem.eq_ignore_ascii_case(&ce.chroma_effect));
            if st
                .active
                .as_ref()
                .is_some_and(|a| a.effect_stem.eq_ignore_ascii_case(&ce.chroma_effect))
            {
                st.active = st.pushed.pop();
                st.crossfade = None;
            }
            return;
        }

        if ce.idle == Some(IdleDirective::Unset) {
            st.idle = None;
            return;
        }

        if ce.idle == Some(IdleDirective::Set) {
            let Some(anim) = self.lookup_chroma_mut(&ce.chroma_effect, is_generic).cloned() else {
                return;
            };
            let playback_id = self.alloc_playback_id();
            let st = self.categories.entry(cat).or_default();
            st.idle = Some(PlayingAnim {
                playback_id,
                command_id: command_id.to_string(),
                effect_stem: ce.chroma_effect.clone(),
                anim,
                looping: true,
                priority: WyvrnPriority::VeryLow,
                elapsed_secs: 0.0,
                last_frame_idx: 0,
            });
            return;
        }

        // `OnlyWhenIdle`: ignore only while a non-idle animation is still actively playing.
        if ce.only_when_idle
            && st
                .active
                .as_ref()
                .is_some_and(|cur| !cur.anim.is_finished(cur.elapsed_secs, cur.looping))
        {
            return;
        }

        // Priority & self-interrupt checks (finished one-shots may always restart).
        if let Some(cur) = &st.active {
            let cur_finished = cur.anim.is_finished(cur.elapsed_secs, cur.looping);
            if !cur_finished && ce.priority < cur.priority {
                return;
            }
            if !cur_finished
                && !ce.interrupt_self
                && cur.effect_stem.eq_ignore_ascii_case(&ce.chroma_effect)
            {
                return;
            }
        }

        // Clone the animation only after all early-return guards have passed.
        let Some(anim) = self.lookup_chroma_mut(&ce.chroma_effect, is_generic).cloned() else {
            return;
        };
        let next_playback_id = self.alloc_playback_id();
        let st = self.categories.entry(cat).or_default();

        // Capture current frame at its NATIVE dimensions for single-pass crossfade.
        let prev_frame = if ce.crossfade_frames > 0 {
            st.active.as_ref().or(st.idle.as_ref()).map(|cur| {
                let (r, c) = cur.anim.dimensions();
                let frame = cur.anim.sample_resampled(cur.elapsed_secs, cur.looping, r, c);
                (frame, r, c)
            })
        } else {
            None
        };

        if ce.push {
            if let Some(prev) = st.active.take() {
                if st.pushed.len() >= MAX_PUSH_DEPTH {
                    st.pushed.remove(0);
                }
                st.pushed.push(prev);
            }
        }

        st.active = Some(PlayingAnim {
            playback_id: next_playback_id,
            command_id: command_id.to_string(),
            effect_stem: ce.chroma_effect.clone(),
            anim,
            looping: ce.looping,
            priority: ce.priority,
            elapsed_secs: 0.0,
            last_frame_idx: 0,
        });
        st.crossfade = prev_frame.map(|(from_frame, from_rows, from_cols)| CrossfadeState {
            from_frame,
            from_rows,
            from_cols,
            elapsed_secs: 0.0,
            total_secs: (ce.crossfade_frames as f32) * WYVRN_TICK_SECS,
        });
    }

    /// Advance animation clocks, decrement hotkey cooldowns on advancing keyboard frames, and
    /// push updated frames into [`HostApi`]. Call at ~30 Hz (or at any injected `Instant`).
    pub fn tick(&mut self, host: &mut dyn HostApi, now: Instant) {
        let raw_dt = match self.last_tick {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
            None => 0.0,
        };
        let dt = if raw_dt.is_finite() { raw_dt.clamp(0.0, 5.0) } else { 0.0 };
        self.last_tick = Some(now);
        if self.active_game.is_none() || self.owner.is_none() {
            return;
        }

        let mut kb_anim_running = false;

        for (&cat, st) in &mut self.categories {
            if let Some(active) = &mut st.active {
                active.elapsed_secs += dt;
                if active.looping && active.anim.total_duration_secs() > 0.0 {
                    active.elapsed_secs %= active.anim.total_duration_secs();
                }
                let new_idx = active.anim.frame_index_at(active.elapsed_secs, active.looping);
                active.last_frame_idx = new_idx;
                let finished = active.anim.is_finished(active.elapsed_secs, active.looping);
                if (!finished || active.looping) && cat == ChromaCategory::Keyboard {
                    kb_anim_running = true;
                }
                if finished {
                    let mut resumed_live = None;
                    while let Some(resumed) = st.pushed.pop() {
                        if resumed.looping || !resumed.anim.is_finished(resumed.elapsed_secs, false) {
                            resumed_live = Some(resumed);
                            break;
                        }
                    }
                    if let Some(resumed) = resumed_live {
                        if cat == ChromaCategory::Keyboard {
                            kb_anim_running = true;
                        }
                        st.active = Some(resumed);
                        st.crossfade = None;
                    } else {
                        st.active = None;
                        st.crossfade = None;
                        if st.idle.is_some() && cat == ChromaCategory::Keyboard {
                            kb_anim_running = true;
                        }
                    }
                }
            } else if let Some(idle) = &mut st.idle {
                idle.elapsed_secs += dt;
                if idle.anim.total_duration_secs() > 0.0 {
                    idle.elapsed_secs %= idle.anim.total_duration_secs();
                }
                idle.last_frame_idx = idle.anim.frame_index_at(idle.elapsed_secs, true);
                if cat == ChromaCategory::Keyboard {
                    kb_anim_running = true;
                }
            }

            if let Some(cf) = &mut st.crossfade {
                cf.elapsed_secs += dt;
                if cf.elapsed_secs >= cf.total_secs {
                    st.crossfade = None;
                }
            }
        }

        // Advance keyboard hotkey cooldowns at 30 FPS while any keyboard animation is running
        // (including 1-frame looping idle animations), pausing when no animation is running.
        let kb_advanced_frames = if kb_anim_running && dt > 0.0 {
            self.cooldown_accum_secs += dt;
            let ticks = (self.cooldown_accum_secs / WYVRN_TICK_SECS).floor() as u32;
            if ticks == u32::MAX || !self.cooldown_accum_secs.is_finite() {
                self.cooldown_accum_secs = 0.0;
            } else {
                self.cooldown_accum_secs = (self.cooldown_accum_secs - (ticks as f32) * WYVRN_TICK_SECS).max(0.0);
            }
            ticks
        } else {
            0
        };
        if kb_advanced_frames > 0 {
            let before_hk = self.hotkeys.len();
            self.hotkeys.retain(|_, hk| match &mut hk.remaining_frames {
                None => true,
                Some(rem) => {
                    if *rem <= kb_advanced_frames {
                        false
                    } else {
                        *rem -= kb_advanced_frames;
                        true
                    }
                }
            });
            if self.hotkeys.len() != before_hk {
                self.hotkey_gen = self.hotkey_gen.wrapping_add(1);
            }
        }

        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        let had_haptics = self.haptics.active_count() > 0;
        self.haptics.prune(now_secs);
        if had_haptics && self.haptics.active_count() == 0 {
            host.publish("wyvrn.haptic_active", Value::Bool(false));
        }

        self.paint_all_surfaces(host, now);
    }

    /// Evaluate the current wideband haptic frame for `target` at `now`.
    pub fn sample_haptics(&mut self, target: HapticTarget, now: Instant) -> HapticFrame {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        self.haptics.sample_for_target(target, now_secs)
    }

    /// Evaluate the body-aggregated stereo haptic frame (`Hand`/`All`/`Chest`/`Head`) at `now`,
    /// ready to feed into `neuron::haptics::HapticGamutState`.
    pub fn sample_body_haptics(&mut self, now: Instant) -> HapticFrame {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        self.haptics.sample_body_frame(now_secs)
    }

    /// Evaluate the current 4-motor gamepad rumble hint at `now`.
    pub fn sample_gamepad_rumble(&mut self, now: Instant) -> GamepadRumbleHint {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        self.haptics.sample_gamepad_rumble(now_secs)
    }

    /// Enable or disable cross-surface projection of active animations onto unmatched surfaces.
    pub fn set_project_unmatched(&mut self, enabled: bool) {
        self.project_unmatched = enabled;
    }

    fn paint_all_surfaces(&mut self, host: &mut dyn HostApi, now: Instant) {
        let Some(owner) = self.owner else {
            return;
        };
        let surfaces = host.surfaces();
        // Prune claims for hot-unplugged surfaces without per-tick HashSet/Vec allocation.
        self.layers.retain(|k, claim| {
            let still_live = surfaces.iter().any(|s| s.key == *k);
            if !still_live {
                host.release(claim.id);
            }
            still_live
        });
        for surface in &surfaces {
            let cat = surface_kind_to_category(surface.kind);
            let Some((render_key, is_projected)) = self.render_key_for_surface(cat, surface) else {
                if let Some(claim) = self.layers.remove(&surface.key) {
                    host.release(claim.id);
                }
                continue;
            };
            let target_priority = if is_projected {
                WYVRN_PROJECTION_PRIORITY
            } else {
                band::SESSION
            };
            // Fast path: when source animation, frame index, crossfade state, hotkey generation,
            // LED count, and priority are all unchanged, skip pixel resampling and mutex locking
            // entirely — just refresh the arbiter lease.
            if let Some(claim) = self.layers.get(&surface.key) {
                if claim.leds == surface.leds
                    && claim.priority == target_priority
                    && !render_key.crossfade_active
                    && claim.last_key.as_ref() == Some(&render_key)
                    && host.refresh(claim.id, now)
                {
                    continue;
                }
            }
            let Some((cells, is_projected)) = self.render_surface(cat, surface) else {
                if let Some(claim) = self.layers.remove(&surface.key) {
                    host.release(claim.id);
                }
                continue;
            };
            let target_priority = if is_projected {
                WYVRN_PROJECTION_PRIORITY
            } else {
                band::SESSION
            };
            let mut priority_only_transition = false;
            if let Some(claim) = self.layers.get_mut(&surface.key) {
                if claim.leds == surface.leds && claim.priority == target_priority {
                    claim
                        .cells
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone_from(&cells);
                    claim.last_key = Some(render_key);
                    if host.refresh(claim.id, now) {
                        continue;
                    }
                }
            }
            if let Some(old_claim) = self.layers.remove(&surface.key) {
                priority_only_transition =
                    old_claim.leds == surface.leds && old_claim.priority != target_priority;
                host.release(old_claim.id);
            }
            let buf = Arc::new(Mutex::new(cells));
            let initial_alpha = if self.policy.allows_key(&surface.key)
                && (self.policy.fade_secs() <= 0.0 || priority_only_transition)
            {
                1.0
            } else {
                0.0
            };
            let layer = PolicyLayer::new(
                surface.key.clone(),
                surface.leds,
                Arc::clone(&buf),
                Arc::clone(&self.policy),
                initial_alpha,
            );
            if let Some(id) = host.claim(
                &surface.key,
                owner,
                target_priority,
                LeaseSpec::Ttl(WYVRN_SESSION_TTL),
                Content::Live(Box::new(layer)),
                now,
            ) {
                self.layers.insert(
                    surface.key.clone(),
                    SurfaceClaim {
                        id,
                        leds: surface.leds,
                        priority: target_priority,
                        last_key: Some(render_key),
                        cells: buf,
                    },
                );
            }
        }
    }

    fn resolve_surface_source(&self, cat: ChromaCategory) -> (Option<&CategoryState>, Option<&PlayingAnim>, bool, bool) {
        let mut st = self.categories.get(&cat);
        let has_hotkeys = cat == ChromaCategory::Keyboard && !self.hotkeys.is_empty();
        let mut current = st.and_then(|s| s.active.as_ref().or(s.idle.as_ref()));
        let mut is_projected = false;
        if current.is_none() && !has_hotkeys && self.project_unmatched {
            let fallbacks: &[ChromaCategory] = match cat {
                ChromaCategory::ChromaLink => &[
                    ChromaCategory::Keyboard,
                    ChromaCategory::Mousepad,
                    ChromaCategory::Keypad,
                    ChromaCategory::Mouse,
                    ChromaCategory::Headset,
                ],
                ChromaCategory::Headset | ChromaCategory::Mousepad => &[
                    ChromaCategory::Keyboard,
                    ChromaCategory::ChromaLink,
                    ChromaCategory::Mouse,
                    ChromaCategory::Keypad,
                ],
                ChromaCategory::Mouse | ChromaCategory::Keypad => &[
                    ChromaCategory::Keyboard,
                    ChromaCategory::ChromaLink,
                    ChromaCategory::Mousepad,
                    ChromaCategory::Headset,
                ],
                ChromaCategory::Keyboard => &[
                    ChromaCategory::Mousepad,
                    ChromaCategory::ChromaLink,
                ],
            };
            for &fallback_cat in fallbacks {
                if let Some(fb_st) = self.categories.get(&fallback_cat) {
                    if let Some(fb_cur) = fb_st.active.as_ref().or(fb_st.idle.as_ref()) {
                        st = Some(fb_st);
                        current = Some(fb_cur);
                        is_projected = true;
                        break;
                    }
                }
            }
        }
        (st, current, has_hotkeys, is_projected)
    }

    fn render_key_for_surface(
        &self,
        cat: ChromaCategory,
        surface: &SurfaceInfo,
    ) -> Option<(RenderKey, bool)> {
        let (st, current, has_hotkeys, is_projected) = self.resolve_surface_source(cat);
        if current.is_none() && !has_hotkeys {
            return None;
        }
        let key = RenderKey {
            playback_id: current.map_or(0, |p| p.playback_id),
            frame_idx: current.map_or(0, |p| p.last_frame_idx),
            is_projected,
            crossfade_active: st.is_some_and(|s| s.crossfade.is_some()),
            hotkey_gen: if has_hotkeys { self.hotkey_gen } else { 0 },
            has_hotkeys,
            grid: surface.grid.map(|g| (g.rows, g.cols)),
            matrix_map_len: surface.matrix_map.as_ref().map_or(0, Vec::len),
        };
        Some((key, is_projected))
    }

    fn render_surface(
        &mut self,
        cat: ChromaCategory,
        surface: &SurfaceInfo,
    ) -> Option<(Vec<Option<Rgb>>, bool)> {
        let (dst_rows, dst_cols) = surface
            .grid
            .map_or((1, surface.leds), |g| (g.rows, g.cols));
        let total_cells = dst_rows.checked_mul(dst_cols)?;

        // Take reusable scratch buffers before borrowing `self` via `resolve_surface_source`.
        let mut scratch_rgb = std::mem::take(&mut self.scratch_rgb);
        let mut scratch_from = std::mem::take(&mut self.scratch_from);
        let (st, current, has_hotkeys, is_projected) = self.resolve_surface_source(cat);
        if current.is_none() && !has_hotkeys {
            self.scratch_rgb = scratch_rgb;
            self.scratch_from = scratch_from;
            return None;
        }

        // When only hotkeys are active (no base animation), keep non-hotkey keys transparent
        // (`None`) so Neuron's user lighting shines through underneath.
        let mut grid: Vec<Option<Rgb>> = if current.is_some() {
            let out_grid = if let Some(playing) = current {
                playing.anim.sample_projected_into(
                    playing.elapsed_secs,
                    playing.looping,
                    dst_rows,
                    dst_cols,
                    &mut scratch_rgb,
                );
                let out: Vec<Option<Rgb>> = if let Some(cf) = st.and_then(|s| s.crossfade.as_ref()) {
                    crate::adapters::wyvrn_chroma::project_grid_into(
                        &cf.from_frame,
                        cf.from_rows,
                        cf.from_cols,
                        dst_rows,
                        dst_cols,
                        &mut scratch_from,
                    );
                    let progress = if cf.total_secs > 0.0 {
                        (cf.elapsed_secs / cf.total_secs).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    blend_frames(&scratch_from, &scratch_rgb, progress)
                        .into_iter()
                        .map(Some)
                        .collect()
                } else {
                    scratch_rgb.iter().copied().map(Some).collect()
                };
                let _ = (playing, has_hotkeys);
                out
            } else {
                vec![None; total_cells]
            };
            out_grid
        } else {
            vec![None; total_cells]
        };
        self.scratch_rgb = scratch_rgb;
        self.scratch_from = scratch_from;

        // Overlay keyboard hotkeys mapped cleanly from 6×22 to 6×22, 8×24 (+1,+1), or compact grids.
        if has_hotkeys {
            for (&(r, c), hk) in &self.hotkeys {
                if let Some((dr, dc)) = map_key_6x22_to_grid(r, c, dst_rows, dst_cols) {
                    if let Some(slot) = grid.get_mut(dr * dst_cols + dc) {
                        *slot = Some(hk.color);
                    }
                }
            }
        }

        // Map grid cells to linear surface LEDs safely (honouring `matrix_map` when present).
        if surface.matrix_map.is_some() {
            let mut leds = vec![None; surface.leds];
            for r in 0..dst_rows {
                for c in 0..dst_cols {
                    if let Some(led_idx) = surface.led_at(r, c) {
                        if let Some(slot) = leds.get_mut(led_idx) {
                            *slot = grid[r * dst_cols + c];
                        }
                    }
                }
            }
            Some((leds, is_projected))
        } else {
            grid.resize(surface.leds, None);
            Some((grid, is_projected))
        }
    }
}

fn default_pid_alive(pid: u32) -> bool {
    #[cfg(all(windows, feature = "bridge"))]
    {
        crate::adapters::chroma_shm::server::process_alive(pid)
    }
    #[cfg(not(all(windows, feature = "bridge")))]
    {
        let _ = pid;
        true
    }
}

fn surface_kind_to_category(kind: crate::api::SurfaceKind) -> ChromaCategory {
    match kind {
        crate::api::SurfaceKind::Keyboard => ChromaCategory::Keyboard,
        crate::api::SurfaceKind::Mouse => ChromaCategory::Mouse,
        crate::api::SurfaceKind::Mousepad => ChromaCategory::Mousepad,
        crate::api::SurfaceKind::Headset => ChromaCategory::Headset,
        crate::api::SurfaceKind::Keypad => ChromaCategory::Keypad,
        crate::api::SurfaceKind::Generic => ChromaCategory::ChromaLink,
    }
}

fn first_nonzero_color(anim: &ChromaAnimation) -> Option<Rgb> {
    anim.frames.iter().take(8).find_map(|f| {
        let c = crate::adapters::wyvrn_chroma::dominant_accent(&f.colors);
        (c != Rgb(0, 0, 0)).then_some(c)
    })
}

/// Minimum `RzChromatic64.dll` PE file version accepted by Razer's WYVRN SDK (`UnicodeWyvrnAPI.cpp`).
pub const RZ_CHROMATIC_MIN_VERSION: [u16; 4] = [2, 0, 2, 0];

/// Exported entry points resolved by Razer's WYVRN SDK (`UnicodeWyvrnAPI.cpp`).
pub const RZ_CHROMATIC_REQUIRED_EXPORTS: [&str; 3] = [
    "PluginCoreInitSDK",
    "PluginCoreSetEventName",
    "PluginCoreUnInit",
];

const MAX_RZ_CHROMATIC_BYTES: u64 = 16 * 1024 * 1024;

/// Read-only inspection result for Windows' `System32\RzChromatic64.dll`.
///
/// Games built against the WYVRN SDK hardcode this path, require file version `>= 2.0.2.0`,
/// verify Authenticode signer `"Razer USA Ltd."`, and resolve [`RZ_CHROMATIC_REQUIRED_EXPORTS`].
/// Neuron inspects version and exports without loading or executing the DLL; Authenticode
/// verification itself is performed by the game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RzChromaticStatus {
    Missing,
    Ready { version: [u16; 4] },
    TooOld { version: [u16; 4] },
    MissingExports { version: Option<[u16; 4]>, missing: Vec<&'static str> },
    Unreadable(String),
}

impl RzChromaticStatus {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Format a 4-part PE file version tuple (`major.minor.build.revision`).
#[must_use]
pub fn format_file_version(v: [u16; 4]) -> String {
    format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
}

/// Inspect a `RzChromatic64.dll` path on disk without loading or executing it.
#[must_use]
pub fn probe_rzchromatic_file(path: &Path) -> RzChromaticStatus {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return RzChromaticStatus::Unreadable("not a regular file".into());
            }
            if meta.len() > MAX_RZ_CHROMATIC_BYTES {
                return RzChromaticStatus::Unreadable("file exceeds 16 MiB".into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RzChromaticStatus::Missing,
        Err(e) => return RzChromaticStatus::Unreadable(e.to_string()),
    }
    match read_regular_file_bounded(path, MAX_RZ_CHROMATIC_BYTES) {
        Ok(Some(bytes)) => probe_rzchromatic_pe(&bytes),
        Ok(None) => RzChromaticStatus::Unreadable("not a regular file".into()),
        Err(e) => RzChromaticStatus::Unreadable(e.to_string()),
    }
}

fn pe_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn pe_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

struct PeSection {
    vsize: u32,
    vaddr: u32,
    raw_size: u32,
    raw_ptr: u32,
}

fn pe_rva_to_off(sections: &[PeSection], rva: u32) -> Option<usize> {
    for s in sections {
        let span = s.vsize.max(s.raw_size);
        let end = s.vaddr.checked_add(span)?;
        if rva >= s.vaddr && rva < end {
            let delta = rva - s.vaddr;
            if delta >= s.raw_size {
                return None;
            }
            return usize::try_from(s.raw_ptr.checked_add(delta)?).ok();
        }
    }
    None
}

fn pe_version_from_rsrc(bytes: &[u8], sections: &[PeSection], rsrc_rva: u32) -> Option<[u16; 4]> {
    let rsrc_off = pe_rva_to_off(sections, rsrc_rva)?;
    let dir_entries = |dir_off: usize| -> Option<(usize, usize)> {
        let named = usize::from(pe_u16(bytes, dir_off.checked_add(12)?)?);
        let by_id = usize::from(pe_u16(bytes, dir_off.checked_add(14)?)?);
        let total = named.checked_add(by_id)?.min(64);
        Some((dir_off.checked_add(16)?, total))
    };
    let (l1_base, l1_cnt) = dir_entries(rsrc_off)?;
    let mut rt_ver_off = None;
    for i in 0..l1_cnt {
        let entry = l1_base.checked_add(i.checked_mul(8)?)?;
        let id = pe_u32(bytes, entry)?;
        let target = pe_u32(bytes, entry.checked_add(4)?)?;
        if id == 16 && (target & 0x8000_0000) != 0 {
            rt_ver_off = rsrc_off.checked_add(usize::try_from(target & 0x7FFF_FFFF).ok()?);
            break;
        }
    }
    let (l2_base, l2_cnt) = dir_entries(rt_ver_off?)?;
    for i in 0..l2_cnt {
        let e2 = l2_base.checked_add(i.checked_mul(8)?)?;
        let t2 = pe_u32(bytes, e2.checked_add(4)?)?;
        if (t2 & 0x8000_0000) == 0 {
            continue;
        }
        let l3_dir = rsrc_off.checked_add(usize::try_from(t2 & 0x7FFF_FFFF).ok()?)?;
        let Some((l3_base, l3_cnt)) = dir_entries(l3_dir) else { continue };
        for j in 0..l3_cnt {
            let e3 = l3_base.checked_add(j.checked_mul(8)?)?;
            let t3 = pe_u32(bytes, e3.checked_add(4)?)?;
            if (t3 & 0x8000_0000) != 0 {
                continue;
            }
            let data_entry = rsrc_off.checked_add(usize::try_from(t3).ok()?)?;
            let data_rva = pe_u32(bytes, data_entry)?;
            let data_size = usize::try_from(pe_u32(bytes, data_entry.checked_add(4)?)?).ok()?;
            let data_off = pe_rva_to_off(sections, data_rva)?;
            let res = bytes.get(data_off..data_off.checked_add(data_size)?)?;
            // VS_VERSIONINFO header: wLength, wValueLength, wType, "VS_VERSION_INFO\0" (32B), pad to 4B = offset 40.
            let key_utf16: [u8; 32] = [
                b'V', 0, b'S', 0, b'_', 0, b'V', 0, b'E', 0, b'R', 0, b'S', 0, b'I', 0,
                b'O', 0, b'N', 0, b'_', 0, b'I', 0, b'N', 0, b'F', 0, b'O', 0, 0, 0,
            ];
            let val_len = pe_u16(res, 2)?;
            if val_len >= 52
                && res.get(6..38) == Some(key_utf16.as_slice())
                && pe_u32(res, 40) == Some(0xFEEF_04BD)
            {
                let ms = pe_u32(res, 48)?;
                let ls = pe_u32(res, 52)?;
                return Some([(ms >> 16) as u16, ms as u16, (ls >> 16) as u16, ls as u16]);
            }
        }
    }
    None
}

/// Inspect raw bytes of a PE32+ `RzChromatic64.dll` image for version `>= 2.0.2.0` and required
/// `PluginCore*` named exports.
#[must_use]
pub fn probe_rzchromatic_pe(bytes: &[u8]) -> RzChromaticStatus {
    if bytes.get(0..2) != Some(b"MZ") {
        return RzChromaticStatus::Unreadable("not a PE image".into());
    }
    let Some(pe_u) = pe_u32(bytes, 0x3C) else {
        return RzChromaticStatus::Unreadable("truncated DOS header".into());
    };
    let Ok(pe) = usize::try_from(pe_u) else {
        return RzChromaticStatus::Unreadable("invalid PE offset".into());
    };
    if bytes.get(pe..pe.saturating_add(4)) != Some(b"PE\0\0") {
        return RzChromaticStatus::Unreadable("missing PE signature".into());
    }
    let Some(num_sections) = pe_u16(bytes, pe.saturating_add(6)).map(usize::from) else {
        return RzChromaticStatus::Unreadable("truncated COFF header".into());
    };
    if num_sections == 0 || num_sections > 96 {
        return RzChromaticStatus::Unreadable("invalid section count".into());
    }
    let Some(opt_size) = pe_u16(bytes, pe.saturating_add(20)).map(usize::from) else {
        return RzChromaticStatus::Unreadable("truncated optional header size".into());
    };
    if opt_size < 112 {
        return RzChromaticStatus::Unreadable("optional header too small".into());
    }
    let opt = pe.saturating_add(24);
    let Some(magic) = pe_u16(bytes, opt) else {
        return RzChromaticStatus::Unreadable("truncated optional header".into());
    };
    if magic != 0x20B {
        return RzChromaticStatus::Unreadable("not a PE32+ (x64) DLL".into());
    }
    let Some(num_dirs) = pe_u32(bytes, opt.saturating_add(108)) else {
        return RzChromaticStatus::Unreadable("truncated data directory count".into());
    };
    let dirs_off = opt.saturating_add(112);
    let exp_rva = if num_dirs > 0 { pe_u32(bytes, dirs_off).unwrap_or(0) } else { 0 };
    let rsrc_rva = if num_dirs > 2 {
        pe_u32(bytes, dirs_off.saturating_add(16)).unwrap_or(0)
    } else {
        0
    };
    let sec_table = opt.saturating_add(opt_size);
    let mut sections = Vec::with_capacity(num_sections);
    for i in 0..num_sections {
        let Some(off) = i.checked_mul(40).and_then(|d| sec_table.checked_add(d)) else {
            return RzChromaticStatus::Unreadable("section table overflow".into());
        };
        let (Some(vsize), Some(vaddr), Some(raw_size), Some(raw_ptr)) = (
            pe_u32(bytes, off + 8),
            pe_u32(bytes, off + 12),
            pe_u32(bytes, off + 16),
            pe_u32(bytes, off + 20),
        ) else {
            return RzChromaticStatus::Unreadable("truncated section table".into());
        };
        sections.push(PeSection { vsize, vaddr, raw_size, raw_ptr });
    }

    let version = if rsrc_rva != 0 {
        pe_version_from_rsrc(bytes, &sections, rsrc_rva)
    } else {
        None
    };

    let mut found = [false; 3];
    if exp_rva != 0 {
        if let Some(exp_off) = pe_rva_to_off(&sections, exp_rva) {
            if let (Some(n_names), Some(names_rva)) = (
                pe_u32(bytes, exp_off.saturating_add(24)),
                pe_u32(bytes, exp_off.saturating_add(32)),
            ) {
                if let Some(names_off) = pe_rva_to_off(&sections, names_rva) {
                    let count = usize::try_from(n_names).unwrap_or(0).min(4096);
                    for i in 0..count {
                        let Some(slot) = i.checked_mul(4).and_then(|d| names_off.checked_add(d)) else {
                            break;
                        };
                        let Some(name_rva) = pe_u32(bytes, slot) else { break };
                        let Some(name_off) = pe_rva_to_off(&sections, name_rva) else { continue };
                        let Some(tail) = bytes.get(name_off..) else { continue };
                        let end = tail.iter().take(128).position(|&b| b == 0).unwrap_or(tail.len().min(128));
                        let name = &tail[..end];
                        for (idx, req) in RZ_CHROMATIC_REQUIRED_EXPORTS.iter().enumerate() {
                            if name == req.as_bytes() {
                                found[idx] = true;
                            }
                        }
                    }
                }
            }
        }
    }

    let missing: Vec<&'static str> = RZ_CHROMATIC_REQUIRED_EXPORTS
        .iter()
        .enumerate()
        .filter_map(|(i, &name)| (!found[i]).then_some(name))
        .collect();

    if let Some(v) = version {
        if v < RZ_CHROMATIC_MIN_VERSION {
            return RzChromaticStatus::TooOld { version: v };
        }
        if missing.is_empty() {
            return RzChromaticStatus::Ready { version: v };
        }
        return RzChromaticStatus::MissingExports { version: Some(v), missing };
    }

    if missing.is_empty() {
        RzChromaticStatus::Unreadable("missing PE file version resource".into())
    } else {
        RzChromaticStatus::MissingExports { version: None, missing }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::wyvrn_chroma::{ChromaDevice, ChromaFrame};
    use crate::api::SurfaceKind;
    use crate::Kernel;

    fn solid_kb(color: Rgb, frames: usize, dur: f32) -> ChromaAnimation {
        let fs = (0..frames)
            .map(|_| ChromaFrame {
                duration_secs: dur,
                colors: vec![color; ChromaDevice::Keyboard.led_count()],
            })
            .collect();
        ChromaAnimation::from_frames(ChromaDevice::Keyboard, fs).unwrap()
    }

    #[test]
    fn ring_buffer_write_and_poll_round_trips_v1_records() {
        let mut buf = vec![0u8; RING_TOTAL_SIZE];
        let mut reader = EventRingReader::from_zero();
        assert!(reader.poll(&buf).is_empty());

        let load_cmd = WyvrnWireCommand::Load {
            game_name: "Marvel Rivals".to_string(),
            pid: Some(1234),
        };
        let play_cmd = WyvrnWireCommand::Play {
            event_name: "CaptainAmerica_FreedomCharge_On".to_string(),
            game_name: Some("Marvel Rivals".to_string()),
            pid: Some(1234),
            priority: Some(4),
            fallback_event: Some("@AssaultRifle".to_string()),
        };

        assert_eq!(write_ring_record(&mut buf, &load_cmd.to_v1_wire()), Some(1));
        assert_eq!(write_ring_record(&mut buf, &play_cmd.to_v1_wire()), Some(2));

        let records = reader.poll(&buf);
        assert_eq!(records.len(), 2);
        assert_eq!(WyvrnWireCommand::parse(&records[0]), Some(load_cmd));
        assert_eq!(WyvrnWireCommand::parse(&records[1]), Some(play_cmd));
        assert!(reader.poll(&buf).is_empty());
    }

    #[test]
    fn first_poll_baselines_without_replaying_stale_records() {
        let mut buf = vec![0u8; RING_TOTAL_SIZE];
        write_ring_record(&mut buf, "v1;play;StaleEvent");
        let mut reader = EventRingReader::new();
        assert!(reader.poll(&buf).is_empty());
        assert_eq!(reader.last_counter(), Some(1));
        write_ring_record(&mut buf, "v1;play;FreshEvent");
        assert_eq!(reader.poll(&buf), vec!["v1;play;FreshEvent".to_string()]);
    }

    #[test]
    fn parses_set_event_name_parameters_in_any_order() {
        let p = ParsedEventName::parse("@Idle_Red;hotkey_cooldown=30;hotkeys=W,A,S,D;fallback=@Heal");
        assert_eq!(p.event, "@Idle_Red");
        assert_eq!(p.fallback.as_deref(), Some("@Heal"));
        assert_eq!(p.hotkeys, vec!["W", "A", "S", "D"]);
        assert_eq!(p.hotkey_cooldown, Some(30));
        assert!(!p.clear_hotkeys);
        assert!(!p.stop_haptics);
        assert_eq!(p.channel, EventChannelFilter::Both);

        let clear = ParsedEventName::parse("@ClearHotkeys");
        assert!(clear.clear_hotkeys);

        let stop = ParsedEventName::parse("");
        assert!(stop.stop_haptics);

        let ch = ParsedEventName::parse("@Heal_Chroma");
        assert_eq!(ch.event, "@Heal");
        assert_eq!(ch.channel, EventChannelFilter::ChromaOnly);
    }

    #[test]
    fn regex_fallback_matches_wildcards_anchors_and_alternation() {
        assert!(simple_regex_matches(".*FALLBACK_ID", "PREFIX_FALLBACK_ID"));
        assert!(simple_regex_matches("FALLBACK_ID.*", "fallback_id_suffix"));
        assert!(simple_regex_matches("^boss_.*_phase[0-9]?$|heal", "heal"));
        assert!(!simple_regex_matches("^exact$", "not_exact"));
    }

    #[test]
    fn end_to_end_idle_priority_push_hotkeys_and_cooldown() {
        let cfg_json = r#"{
          "AliasEvents": [{ "From": "OldUlt", "To": "Ult" }],
          "ExternalCommands": [
            {
              "External_Command_ID": "Start",
              "Chroma_Events": [{ "Chroma_Effect": "Idle_Keyboard", "Idle": "set" }]
            },
            {
              "External_Command_ID": "Ult",
              "Chroma_Events": [{ "Chroma_Effect": "Ult_Keyboard", "Priority": "High", "Push": true }]
            }
          ]
        }"#;
        let gen_json = r#"{
          "ExternalCommands": [
            {
              "External_Command_ID": "@Idle_Green",
              "Chroma_Events": [{ "Chroma_Effect": "Green_Keyboard", "Loop": "infinity" }]
            }
          ]
        }"#;

        let mut game = GameCatalogEntry {
            name: "DemoGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        let blue = Rgb(0, 0, 255 );
        let red = Rgb(255, 0, 0 );
        let green = Rgb(0, 255, 0 );
        game.insert_chroma("Idle_Keyboard", solid_kb(blue, 4, 0.033));
        game.insert_chroma("Ult_Keyboard", solid_kb(red, 2, 0.033));

        let mut generic = GameCatalogEntry {
            name: "GenericEvent".to_string(),
            config: WyvrnConfig::parse_json(gen_json).unwrap(),
            ..Default::default()
        };
        generic.insert_chroma("Green_Keyboard", solid_kb(green, 1, 0.1));

        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);
        catalog.insert_game(generic);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);

        // Load triggers "Start" -> blue idle.
        adapter.handle_wire_line("v1;load;DemoGame;42", &mut kernel, t0);
        let frame = kernel.resolve("kb", t0).unwrap();
        assert_eq!(frame[0], Some(blue));

        // Alias "OldUlt" -> "Ult" plays red high-priority one-shot.
        adapter.handle_wire_line("v1;play;OldUlt", &mut kernel, t0);
        let frame = kernel.resolve("kb", t0).unwrap();
        assert_eq!(frame[0], Some(red));

        // Apply green hotkey on W (row 2, col 3) with 2-frame cooldown.
        adapter.handle_wire_line("v1;play;@Idle_Green;hotkeys=W;hotkey_cooldown=2", &mut kernel, t0);
        let frame = kernel.resolve("kb", t0).unwrap();
        let (wr, wc) = wyvrn_key_to_matrix("W").unwrap();
        assert_eq!(frame[wr * 22 + wc], Some(green));
        assert_eq!(frame[0], Some(red));

        // Advance 3 frames (0.10s): Ult finishes (falls back to blue idle) AND W hotkey expires.
        let t1 = t0 + Duration::from_millis(35);
        adapter.tick(&mut kernel, t1);
        let t2 = t1 + Duration::from_millis(35);
        adapter.tick(&mut kernel, t2);
        let t3 = t2 + Duration::from_millis(35);
        adapter.tick(&mut kernel, t3);
        let frame = kernel.resolve("kb", t3).unwrap();
        assert_eq!(frame[0], Some(blue));
        assert_eq!(frame[wr * 22 + wc], Some(blue));
    }

    #[test]
    fn red_team_utf8_suffix_and_ring_wraparound_never_panic_or_drop() {
        // Multi-byte UTF-8 where `len - 7` lands inside '🦀' (4 bytes).
        let parsed = ParsedEventName::parse("🦀ab_de");
        assert_eq!(parsed.event, "🦀ab_de");
        assert_eq!(parsed.channel, EventChannelFilter::Both);

        // 125-slot burst wraparound returns latest 100 in order.
        let mut buf = vec![0u8; RING_TOTAL_SIZE];
        let mut reader = EventRingReader::from_zero();
        for i in 1..=125u32 {
            write_ring_record(&mut buf, &format!("v1;play;Ev{i}"));
        }
        let recs = reader.poll(&buf);
        assert_eq!(recs.len(), 100);
        assert_eq!(recs.first().map(String::as_str), Some("v1;play;Ev26"));
        assert_eq!(recs.last().map(String::as_str), Some("v1;play;Ev125"));

        // u32::MAX -> 1 wraparound skips 0 cleanly.
        let mut wrap_reader = EventRingReader { last_counter: Some(u32::MAX - 1), ..EventRingReader::default() };
        let mut seen = Vec::new();
        let _ = wrap_reader.poll_with(2, |seq| {
            seen.push(seq);
            Some(format!("v1;play;Seq{seq}"))
        });
        assert_eq!(seen, vec![u32::MAX, 1, 2]);
    }

    #[test]
    fn red_team_alias_chaining_and_cycle_guard() {
        let cfg = WyvrnConfig::parse_json(r#"{
            "AliasEvents": [
                { "From": "A", "To": "B" },
                { "From": "B", "To": "C" },
                { "From": "Loop1", "To": "Loop2" },
                { "From": "Loop2", "To": "Loop1" }
            ],
            "ExternalCommands": [
                { "External_Command_ID": "C" }
            ]
        }"#).unwrap();
        assert_eq!(cfg.resolve("A").map(|c| c.id.as_str()), Some("C"));
        assert!(cfg.resolve("Loop1").is_none());
    }

    #[test]
    fn red_team_transparent_hotkeys_8x24_inset_and_paint_policy() {
        let gen_json = r#"{
          "ExternalCommands": [
            {
              "External_Command_ID": "@Idle_Green",
              "Chroma_Events": [{ "Chroma_Effect": "Green_Keyboard", "Loop": "infinity" }]
            }
          ]
        }"#;
        let mut generic = GameCatalogEntry {
            name: "GenericEvent".to_string(),
            config: WyvrnConfig::parse_json(gen_json).unwrap(),
            ..Default::default()
        };
        generic.insert_chroma("Green_Keyboard", solid_kb(Rgb(0, 255, 0), 1, 0.1));
        let mut catalog = HapticCatalog::new();
        catalog.insert_game(generic);

        let policy = PaintPolicy::opaque();
        let mut kernel = Kernel::new();
        // 8x24 KeyboardExtended surface.
        kernel.declare(SurfaceInfo::grid("kb_ext", "Huntsman", SurfaceKind::Keyboard, 8, 24));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::with_policy(catalog, Arc::clone(&policy));
        adapter.handle_wire_line("v1;load;EmptyGame;77", &mut kernel, t0);
        assert_eq!(adapter.active_pid(), Some(77));

        // Hotkey-only mode: W (2,3) maps to (3,4) on 8x24; all other keys are transparent (None).
        adapter.handle_wire_line("v1;play;@Idle_Green;hotkeys=W", &mut kernel, t0);
        let frame = kernel.resolve("kb_ext", t0).unwrap();
        assert_eq!(frame[3 * 24 + 4], Some(Rgb(0, 255, 0)));
        assert_eq!(frame[0], None, "unpainted keys must remain transparent");

        // Disabling kb_ext via PaintPolicy hides WYVRN paint immediately (fade_ms=0).
        policy.update(crate::arbiter::BlendMode::Over, 100, 0, Some(HashSet::new()));
        let frame_off = kernel.resolve("kb_ext", t0 + Duration::from_millis(10)).unwrap();
        assert_eq!(frame_off[3 * 24 + 4], None);
    }

    #[test]
    fn red_team_crossfade_midpoint_interrupt_chroma_and_merge_after_override() {
        let cfg_json = r#"{
          "Groups": [{ "ID": "G1", "Members": ["RedAnim"] }],
          "ExternalCommands": [
            { "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Blue_Kb", "Idle": "set" }] },
            { "External_Command_ID": "RedAnim", "Chroma_Events": [{ "Chroma_Effect": "Red_Kb", "Crossfade": 2, "Interrupt": false }] },
            { "External_Command_ID": "KillG1", "Interrupts_Commands": ["G1"] }
          ]
        }"#;
        let mut game = GameCatalogEntry {
            name: "CFGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        game.insert_chroma("Blue_Kb", solid_kb(Rgb(0, 0, 255), 1, 0.1));
        game.insert_chroma("Red_Kb", solid_kb(Rgb(255, 0, 0), 4, 0.033));
        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;CFGame;99", &mut kernel, t0);
        adapter.handle_wire_line("v1;play;RedAnim", &mut kernel, t0);
        // Tick 1 of 2-frame crossfade -> midpoint blend (128, 0, 128).
        let t1 = t0 + Duration::from_millis(33);
        adapter.tick(&mut kernel, t1);
        let mid = kernel.resolve("kb", t1).unwrap()[0].unwrap();
        assert!((i16::from(mid.0) - 128).abs() <= 2 && (i16::from(mid.2) - 128).abs() <= 2, "got {mid:?}");

        // Interrupts_Commands clears Chroma layer back to Blue idle.
        adapter.handle_wire_line("v1;play;KillG1", &mut kernel, t1);
        assert_eq!(kernel.resolve("kb", t1).unwrap()[0], Some(Rgb(0, 0, 255)));

        // Verify SHA-256 known-answer check for empty slice.
        assert!(HapticCatalog::verify_manifest_sha256(
            b"",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        ));
    }

    #[test]
    fn red_team_archive_path_sanitizer_and_openrgb_cross_projection() {
        assert_eq!(
            HapticCatalog::sanitize_archive_entry_path(r"hapticFolders\Marvel Rivals\Wyvrn.config"),
            Ok(Some(PathBuf::from("Marvel Rivals/Wyvrn.config")))
        );
        assert!(matches!(
            HapticCatalog::sanitize_archive_entry_path("../evil.chroma"),
            Err(ZipImportError::PathTraversal(_))
        ));
        assert!(matches!(
            HapticCatalog::sanitize_archive_entry_path("C:\\Windows\\system32\\x.dll"),
            Err(ZipImportError::PathTraversal(_))
        ));
        assert_eq!(
            HapticCatalog::sanitize_archive_entry_path("hapticFolders/"),
            Ok(None)
        );

        // OpenRGB/Generic surface with no ChromaLink effect mirrors active Keyboard animation.
        let cfg_json = r#"{
          "ExternalCommands": [
            { "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Kb_Purple", "Idle": "set" }] }
          ]
        }"#;
        let mut game = GameCatalogEntry {
            name: "DeskGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        let purple = Rgb(160, 0, 220);
        game.insert_chroma("Kb_Purple", solid_kb(purple, 1, 0.1));
        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        kernel.declare(SurfaceInfo::grid("openrgb-strip", "LED Strip", SurfaceKind::Generic, 1, 10));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;DeskGame;101", &mut kernel, t0);
        let strip = kernel.resolve("openrgb-strip", t0).unwrap();
        assert_eq!(strip.len(), 10);
        assert_eq!(strip[0], Some(purple));
        assert_eq!(strip[9], Some(purple));
    }

    #[test]
    fn thompson_nfa_handles_classes_groups_quantifiers_and_redos_inputs() {
        assert!(simple_regex_matches("^boss_.*_phase[0-9]?$", "boss_1_phase2"));
        assert!(!simple_regex_matches("^boss_.*_phase[0-9]?$", "boss_1_phaseX"));
        assert!(simple_regex_matches("^[^0-9]+$", "abc"));
        assert!(!simple_regex_matches("^[^0-9]+$", "ab3"));
        assert!(simple_regex_matches(r"^\d+\s+\w+$", "42 ok_1"));

        assert!(simple_regex_matches("^(foo|bar)_hit$", "bar_hit"));
        assert!(!simple_regex_matches("^(foo|bar)_hit$", "baz_hit"));
        assert!(simple_regex_matches(r"^(?:alpha|beta)_\d{2,4}$", "beta_123"));
        assert!(!simple_regex_matches(r"^(?:alpha|beta)_\d{2,4}$", "beta_1"));

        assert!(simple_regex_matches(r"^foo\\$", r"foo\"));
        assert!(simple_regex_matches(r"^foo\$", "foo$"));
        assert!(!simple_regex_matches(r"^foo\$", "foo"));

        assert!(simple_regex_matches("^a+?b$", "aab"));
        assert!(simple_regex_matches("🦀+", "🦀🦀"));

        let redos_pat = format!("{}b", "a*".repeat(12));
        assert!(!simple_regex_matches(&redos_pat, &"a".repeat(60)));
        assert!(!simple_regex_matches("(a*)*b", &"a".repeat(50)));
        assert!(!simple_regex_matches("(?:|a)*b", "aaaa"));
        assert!(simple_regex_matches("(?:^)*a", "a"));

        assert!(CompiledRegex::compile("[unclosed").is_none());
        assert!(CompiledRegex::compile("(unclosed").is_none());
        assert!(CompiledRegex::compile(r"trailing\").is_none());
        assert!(CompiledRegex::compile("a{5,2}").is_none());
        assert!(CompiledRegex::compile("[z-a]").is_none());
        assert!(CompiledRegex::compile("a{999}").is_none());
    }

    #[test]
    fn ring_distance_wraps_cleanly_and_torn_read_defers_without_dropping() {
        assert_eq!(ring_distance(1, u32::MAX - 98), Some(99));
        assert_eq!(ring_distance(1, u32::MAX), Some(1));
        assert_eq!(ring_distance(0, 1), None);

        let mut reader = EventRingReader::from_zero();
        let first = reader.poll_slots(2, |seq| {
            if seq == 1 {
                SlotRead::Ok("v1;play;Hit".to_string())
            } else {
                SlotRead::Torn
            }
        });
        assert_eq!(first, vec!["v1;play;Hit".to_string()]);
        assert_eq!(reader.last_counter(), Some(1), "must not advance past torn slot 2");
        assert_eq!(reader.stats().torn_retries, 1);

        let second = reader.poll_slots(2, |seq| {
            assert_eq!(seq, 2);
            SlotRead::Ok("v1;play;Heal".to_string())
        });
        assert_eq!(second, vec!["v1;play;Heal".to_string()]);
        assert_eq!(reader.last_counter(), Some(2));
        assert_eq!(reader.stats().torn_dropped, 0);

        let mut rb = EventRingReader::new();
        let _ = rb.poll_slots(500, |_| SlotRead::Empty);
        let out = rb.poll_slots(1, |_| panic!("must not read uninitialized high slots on rollback"));
        assert!(out.is_empty());
        assert_eq!(rb.last_counter(), Some(1));
        assert_eq!(rb.stats().rollbacks, 1);
    }

    #[test]
    fn archive_sanitizer_rejects_nul_reserved_names_and_trailing_dots() {
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/CON.config").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/nul").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/com1.haps").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/file. ").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/file.").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/bad\0name.haps").is_err());
        assert_eq!(
            HapticCatalog::sanitize_archive_entry_path("HAPTICFOLDERS/Demo/WYVRN.config").unwrap(),
            Some(PathBuf::from("Demo/WYVRN.config"))
        );
    }

    #[test]
    fn split_trailing_json_handles_adversarial_semicolon_braces_in_linear_time() {
        let evil = format!("v1;play;{}}}", ";{".repeat(2047));
        let cmd = WyvrnWireCommand::parse(&evil);
        assert!(cmd.is_some());
        let escaped = format!(r#"v1;play;boom;{{"gameID":{{"name":"{}","PID":42}}}}"#, r#"\""#.repeat(512));
        assert!(matches!(
            WyvrnWireCommand::parse(&escaped),
            Some(WyvrnWireCommand::Play { event_name, pid: Some(42), .. }) if event_name == "boom"
        ));
    }

    #[test]
    fn poll_slots_skips_zero_when_wrapping_deferred_lapped_account() {
        let mut r = EventRingReader::new();
        // Establish baseline near u32::MAX with a lap larger than RING_SLOT_COUNT_U32 so
        // `lapped_accounted_to` is active, then emit one ok slot at u32::MAX and a torn slot at 1.
        assert!(r.poll_slots(u32::MAX - 150, |_| SlotRead::Empty).is_empty());
        let got = r.poll_slots(1, |seq| match seq {
            u32::MAX => SlotRead::Ok("ok-max".to_string()),
            1 => SlotRead::Torn,
            _ => SlotRead::Empty,
        });
        assert_eq!(got, vec!["ok-max".to_string()]);
        // u32::MAX + 100 in 1-indexed 1..=u32::MAX space must skip 0 and land on 100, not 99.
        assert_eq!(r.lapped_accounted_to, Some(100));
    }

    mod wyvrn_props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            #[test]
            fn compiled_regex_never_panics_or_hangs_on_arbitrary_patterns(
                pat in ".*",
                text in ".*",
            ) {
                if let Some(re) = CompiledRegex::compile(&pat) {
                    let _ = re.is_match(&text);
                }
            }

            #[test]
            fn wire_parse_and_archive_sanitizer_never_panic(raw in ".*") {
                let _ = WyvrnWireCommand::parse(&raw);
                if let Ok(Some(rel)) = HapticCatalog::sanitize_archive_entry_path(&raw) {
                    for comp in rel.components() {
                        assert!(matches!(comp, std::path::Component::Normal(_)));
                    }
                }
            }

            #[test]
            fn ring_reader_poll_slots_survives_arbitrary_deltas_and_torn_reads(
                ops in prop::collection::vec((1u32..=250u32, 0u8..=3u8), 1..40),
            ) {
                let mut reader = EventRingReader::from_zero();
                let mut head: u32 = 0;
                for (step, kind) in ops {
                    head = head.wrapping_add(step);
                    if head == 0 {
                        head = 1;
                    }
                    let _ = reader.poll_slots(head, |seq| match kind {
                        0 => SlotRead::Ok(format!("v1;play;E{seq}")),
                        1 => SlotRead::Empty,
                        2 => SlotRead::Torn,
                        _ => SlotRead::Lapped,
                    });
                }
                // Idle poll after arbitrary churn must never panic.
                let _ = reader.poll_slots(head, |_| SlotRead::Empty);
            }
        }
    }

    #[test]
    fn round3_class_escapes_and_lapped_stats_no_double_count() {
        assert!(simple_regex_matches(r"[\n]", "\n"));
        assert!(!simple_regex_matches(r"[\n]", "n"));
        assert!(!simple_regex_matches(r"[^\n]+", "\n"));
        assert!(simple_regex_matches(r"[\t]+", "\t\t"));

        let mut r = EventRingReader::from_zero();
        let _ = r.poll_slots(1, |_| SlotRead::Ok("v1;play;Init".to_string()));
        for _ in 0..3 {
            let _ = r.poll_slots(110, |_| SlotRead::Torn);
        }
        assert_eq!(r.stats().lapped_dropped, 9, "must count lapped gap once, not per torn retry");
        // Advance head by 1 so deferred slot 11 itself is lapped: only +1 new drop (total 10, not 19).
        let _ = r.poll_slots(111, |seq| SlotRead::Ok(format!("v1;play;E{seq}")));
        assert_eq!(r.stats().lapped_dropped, 10, "advancing head past deferred slot must add only incremental lap");
    }

    #[test]
    fn cross_platform_sanitizer_and_default_dirs_contract() {
        for bad in ["game/bad<name>.chroma", "game/bad>name.chroma", "game/bad\"q.chroma", "game/a|b.chroma", "game/a?b.chroma", "game/a*b.chroma", "game/ctrl\x07.chroma"] {
            assert!(
                matches!(
                    HapticCatalog::sanitize_archive_entry_path(bad),
                    Err(ZipImportError::PathTraversal(_))
                ),
                "expected rejection for {bad:?}"
            );
        }
        #[cfg(not(windows))]
        assert!(
            HapticCatalog::default_windows_dirs().is_empty(),
            "POSIX platforms must not emit literal backslash Windows paths"
        );
    }

    #[test]
    fn wyvrn_projection_yields_to_native_chroma_session_and_reports_lighting_claims() {
        let cfg_json = r#"{
          "ExternalCommands": [
            { "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Pulse_Kb", "Idle": "set" }] },
            { "External_Command_ID": "MouseNative", "Chroma_Events": [{ "Chroma_Effect": "Green_Mouse", "Interrupt": true }] }
          ]
        }"#;
        let mut game = GameCatalogEntry {
            name: "CoexistGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        game.insert_chroma("Pulse_Kb", solid_kb(Rgb(255, 0, 0), 1, 0.1));
        let mouse_anim = ChromaAnimation::from_frames(
            ChromaDevice::Mouse,
            vec![ChromaFrame {
                duration_secs: 0.2,
                colors: vec![Rgb(0, 255, 0); ChromaDevice::Mouse.led_count()],
            }],
        )
        .unwrap();
        game.insert_chroma("Green_Mouse", mouse_anim);

        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        kernel.declare(SurfaceInfo::grid("mouse", "Mouse", SurfaceKind::Mouse, 9, 7));
        kernel.declare(SurfaceInfo::grid("strip", "Desk Strip", SurfaceKind::Generic, 1, 5));

        let t0 = Instant::now();
        // Native Chroma SHM/REST claims the Mouse at band::SESSION with blue BEFORE WYVRN loads.
        let chroma_src = kernel.next_source();
        kernel.claim(
            "mouse",
            chroma_src,
            band::SESSION,
            LeaseSpec::Ttl(Duration::from_secs(10)),
            Content::Fill(Rgb(0, 0, 255)),
            t0,
        );

        let mut adapter = WyvrnAdapter::new(catalog);
        assert!(!adapter.has_lighting_claims());
        adapter.handle_wire_line("v1;load;CoexistGame;42", &mut kernel, t0);
        assert!(adapter.has_lighting_claims());

        // Keyboard gets native WYVRN red; desk strip gets projected WYVRN red;
        // Mouse KEEPS native Chroma SHM/REST blue because projection is at band::SESSION - 1.
        assert_eq!(kernel.resolve("kb", t0).unwrap()[0], Some(Rgb(255, 0, 0)));
        assert_eq!(kernel.resolve("strip", t0).unwrap()[0], Some(Rgb(255, 0, 0)));
        assert_eq!(kernel.resolve("mouse", t0).unwrap()[0], Some(Rgb(0, 0, 255)));

        // When WYVRN plays a native Mouse animation, it upgrades to band::SESSION and wins as newer claim.
        let t1 = t0 + Duration::from_millis(33);
        adapter.handle_wire_line(r#"v1;play;MouseNative;{"name":"CoexistGame","pid":42}"#, &mut kernel, t1);
        assert_eq!(kernel.resolve("mouse", t1).unwrap()[0], Some(Rgb(0, 255, 0)));
    }

    #[test]
    fn play_ignores_foreign_pid_and_oneshot_without_idle_releases_claim() {
        let cfg_json = r#"{
          "ExternalCommands": [
            { "External_Command_ID": "Flash", "Chroma_Events": [{ "Chroma_Effect": "Flash_Kb", "Interrupt": true }] }
          ]
        }"#;
        let mut game = GameCatalogEntry {
            name: "PidGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        game.insert_chroma("Flash_Kb", solid_kb(Rgb(200, 100, 0), 2, 0.033));
        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.set_pid_alive_probe(|_| true);
        adapter.handle_wire_line("v1;load;PidGame;100", &mut kernel, t0);
        assert!(!adapter.has_lighting_claims(), "game with no Start lighting has zero lighting claims");

        // Foreign PID 999 must be ignored.
        adapter.handle_wire_line(r#"v1;play;Flash;{"name":"PidGame","pid":999}"#, &mut kernel, t0);
        assert!(!adapter.has_lighting_claims(), "foreign PID Play must be ignored");

        // Matching PID 100 plays the one-shot flash.
        adapter.handle_wire_line(r#"v1;play;Flash;{"name":"PidGame","pid":100}"#, &mut kernel, t0);
        assert!(adapter.has_lighting_claims());
        assert_eq!(kernel.resolve("kb", t0).unwrap()[0], Some(Rgb(200, 100, 0)));

        // After the 66ms one-shot finishes (with no idle fallback), WYVRN releases its surface claim.
        let t1 = t0 + Duration::from_millis(100);
        adapter.tick(&mut kernel, t1);
        assert!(!adapter.has_lighting_claims(), "finished one-shot without idle must release claim");
    }

    #[test]
    fn crossfade_is_framerate_independent_at_high_tick_rate() {
        let cfg_json = r#"{
          "ExternalCommands": [
            { "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Blue_Kb", "Idle": "set" }] },
            { "External_Command_ID": "RedAnim", "Chroma_Events": [{ "Chroma_Effect": "Red_Kb", "Crossfade": 4, "Interrupt": true }] }
          ]
        }"#;
        let mut game = GameCatalogEntry {
            name: "HighHzGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        game.insert_chroma("Blue_Kb", solid_kb(Rgb(0, 0, 255), 1, 0.1));
        game.insert_chroma("Red_Kb", solid_kb(Rgb(255, 0, 0), 10, 0.033));
        let mut catalog = HapticCatalog::new();
        catalog.insert_game(game);

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;HighHzGame;7", &mut kernel, t0);
        adapter.handle_wire_line(r#"v1;play;RedAnim;{"name":"HighHzGame","pid":7}"#, &mut kernel, t0);

        // 4 ticks at 120 Hz = 32 ms (~24% of 4-frame 133.3ms crossfade).
        // Old frame-decrement logic would have finished the entire crossfade in 4 ticks!
        let mut t = t0;
        for _ in 0..4 {
            t += Duration::from_millis(8);
            adapter.tick(&mut kernel, t);
        }
        let px = kernel.resolve("kb", t).unwrap()[0].unwrap();
        assert!(
            px.0 > 40 && px.0 < 90 && px.2 > 165 && px.2 < 215,
            "expected ~24% red / ~76% blue after 32ms of 133ms crossfade, got {px:?}"
        );
    }

    #[test]
    fn event_ring_lapped_dropped_ignores_transient_counter_regression() {
        let mut reader = EventRingReader::from_zero();
        // Advance to counter 150 (lapped 50 slots over 100-slot ring).
        let _ = reader.poll_slots(150, |_idx| SlotRead::Empty);
        let lapped_at_150 = reader.stats().lapped_dropped;
        assert_eq!(lapped_at_150, 50);

        // Transient regression to counter 145 (still > 100 ahead of prev=0 since slots were empty):
        // must NOT add ~u32::MAX to lapped_dropped.
        let _ = reader.poll_slots(145, |_idx| SlotRead::Empty);
        assert!(
            reader.stats().lapped_dropped < 1_000,
            "regression must not inflate lapped_dropped: {}",
            reader.stats().lapped_dropped
        );
    }

    #[test]
    fn event_ring_recovers_from_producer_restart_above_ring_slot_count() {
        let mut reader = EventRingReader::from_zero();
        // Normal operation reaches counter 5000.
        let _ = reader.poll_slots(5000, |_idx| SlotRead::Empty);
        let lapped_before = reader.stats().lapped_dropped;

        // Producer restarts and writes 150 events (> RING_SLOT_COUNT_U32=100) before next poll.
        // Poll 1 sees 150 (guarded as potential 1-poll transient jitter).
        let _ = reader.poll_slots(150, |_idx| SlotRead::Empty);
        assert_eq!(reader.stats().lapped_dropped, lapped_before);

        // Poll 2 sees 151 (confirmed new-era restart): re-baselines cleanly.
        let _ = reader.poll_slots(151, |_idx| SlotRead::Empty);
        // Poll 3 sees 152 and reads the new slot normally instead of stalling forever!
        let out = reader.poll_slots(152, |seq| {
            if seq == 152 {
                SlotRead::Ok("v1;play;Recovered".to_string())
            } else {
                SlotRead::Empty
            }
        });
        assert_eq!(out, vec!["v1;play;Recovered".to_string()]);
    }

    #[test]
    fn reserved_name_rejects_space_before_extension() {
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/CON .chroma").is_err());
        assert!(HapticCatalog::sanitize_archive_entry_path("Game/LPT1 .config").is_err());
    }

    #[test]
    fn lazy_catalog_index_loads_and_evicts_active_game_on_demand() {
        let dir = std::env::temp_dir().join(format!("neuron_wyvrn_lazy_{}", std::process::id()));
        let game_dir = dir.join("Marvel Rivals");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(
            game_dir.join("WYVRN.config"),
            r#"{ "ExternalCommands": [{ "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Idle_Keyboard", "Idle": "set" }] }] }"#,
        )
        .unwrap();
        let kb = solid_kb(Rgb(255, 0, 128), 1, 0.1);
        std::fs::write(game_dir.join("Idle_Keyboard.chroma"), kb.encode()).unwrap();

        let catalog = HapticCatalog::index_from_dir_cancellable(&dir, None).unwrap();
        assert_eq!(catalog.available_game_count(), 1);
        assert!(catalog.games.is_empty(), "lazy index must not eagerly load games into RAM");

        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;Marvel Rivals;1234", &mut kernel, t0);
        assert_eq!(kernel.resolve("kb", t0).unwrap()[0], Some(Rgb(255, 0, 128)));

        adapter.unload_game(&mut kernel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn on_demand_asset_decode_skips_unused_files_and_caches_on_first_play() {
        let dir = std::env::temp_dir().join(format!("neuron_wyvrn_ondemand_{}", std::process::id()));
        let game_dir = dir.join("Marvel Rivals");
        let sub_dir = game_dir.join("HeroFX");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            game_dir.join("WYVRN.config"),
            r#"{ "ExternalCommands": [
                { "External_Command_ID": "Start", "Chroma_Events": [{ "Chroma_Effect": "Idle_Keyboard", "Idle": "set" }] },
                { "External_Command_ID": "HeroCast", "Chroma_Events": [{ "Chroma_Effect": "HeroBurst" }], "Haptic_Events": [{ "Haptic_Effect": "HeroPulse" }] },
                { "External_Command_ID": "BrokenCast", "Chroma_Events": [{ "Chroma_Effect": "Corrupt" }] }
            ] }"#,
        )
        .unwrap();
        std::fs::write(
            game_dir.join("Idle_Keyboard.chroma"),
            solid_kb(Rgb(10, 20, 30), 1, 0.1).encode(),
        )
        .unwrap();
        std::fs::write(
            sub_dir.join("HeroBurst.chroma"),
            solid_kb(Rgb(0, 255, 128), 1, 0.1).encode(),
        )
        .unwrap();
        std::fs::write(
            game_dir.join("Unused_Effect.chroma"),
            solid_kb(Rgb(99, 99, 99), 1, 0.1).encode(),
        )
        .unwrap();
        std::fs::write(sub_dir.join("Corrupt.chroma"), b"not-a-chroma").unwrap();
        std::fs::write(
            sub_dir.join("HeroPulse.haps"),
            r#"{ "m_vibration": { "m_gain": 1, "m_melodies": [{ "m_gain": 1, "m_notes": [{ "m_startingPoint": 0.0, "m_length": 0.2, "m_gain": 0.8, "m_hapticEffect": { "m_type": 0 } }] }] } }"#,
        )
        .unwrap();
        std::fs::write(
            game_dir.join("Unused_Pulse.haps"),
            r#"{ "m_vibration": { "m_gain": 1, "m_melodies": [] } }"#,
        )
        .unwrap();

        let catalog = HapticCatalog::index_from_dir_cancellable(&dir, None).unwrap();
        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;Marvel Rivals;7777", &mut kernel, t0);

        let game = adapter.catalog.game("Marvel Rivals").unwrap();
        assert_eq!(game.chroma_assets.len(), 1, "only Start's Idle_Keyboard should be decoded on load");
        assert!(game.haps_assets.is_empty(), "unused .haps files must not be decoded on load");
        assert_eq!(game.chroma_paths.len(), 3, "remaining 3 .chroma files must stay indexed");
        assert_eq!(game.haps_paths.len(), 2, "both .haps files must stay indexed");

        // Triggering HeroCast decodes HeroBurst.chroma (via basename index) and HeroPulse.haps on demand.
        let t1 = t0 + Duration::from_millis(33);
        adapter.handle_wire_line(r#"v1;play;HeroCast;{"name":"Marvel Rivals","pid":7777}"#, &mut kernel, t1);
        assert_eq!(kernel.resolve("kb", t1).unwrap()[0], Some(Rgb(0, 255, 128)));
        let game = adapter.catalog.game("Marvel Rivals").unwrap();
        assert_eq!(game.chroma_assets.len(), 2);
        assert_eq!(game.haps_assets.len(), 1);
        assert!(game.chroma_paths.contains_key("unused_effect"), "unused asset stays unparsed");

        // Corrupt asset is evicted from pending paths on first attempt so it is never re-read.
        let t2 = t1 + Duration::from_millis(33);
        adapter.handle_wire_line(r#"v1;play;BrokenCast;{"name":"Marvel Rivals","pid":7777}"#, &mut kernel, t2);
        let game = adapter.catalog.game("Marvel Rivals").unwrap();
        assert!(!game.chroma_paths.contains_key("herofx/corrupt"));
        assert!(!game.chroma_assets.contains_key("herofx/corrupt"));

        adapter.unload_game(&mut kernel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires extracted official Razer hapticFolders at /tmp/hapticFolders_extracted/hapticFolders"]
    fn official_razer_catalog_and_marvel_rivals_real_world_validation() {
        let root = Path::new("/tmp/hapticFolders_extracted/hapticFolders");
        assert!(root.is_dir(), "missing official catalog at {}", root.display());

        let t_idx = Instant::now();
        let mut catalog = HapticCatalog::index_from_dir_cancellable(root, None).unwrap();
        let idx_ms = t_idx.elapsed().as_millis();
        assert!(
            catalog.available_game_count() >= 260,
            "expected >= 260 games indexed, got {}",
            catalog.available_game_count()
        );
        assert!(
            catalog.games.is_empty(),
            "lazy index must keep idle loaded game map empty"
        );

        // Load Marvel Rivals on demand — the largest game in the entire official catalog!
        let t_mr = Instant::now();
        assert!(catalog.ensure_game_loaded("Marvel Rivals", None));
        let mr_ms = t_mr.elapsed().as_millis();
        let mr = catalog.game("Marvel Rivals").expect("Marvel Rivals loaded");
        assert_eq!(mr.config.external_commands.len(), 1150);
        assert_eq!(
            mr.chroma_assets.len(),
            5086,
            "every single one of Marvel Rivals' 5,086 .chroma files must load!"
        );
        assert_eq!(
            mr.haps_assets.len(),
            1207,
            "every single one of Marvel Rivals' 1,207 .haps files must load!"
        );

        // Drive real Marvel Rivals Start / PlayerDie / AdamWarlock events through WyvrnAdapter!
        let mut kernel = Kernel::new();
        kernel.declare(SurfaceInfo::grid("kb", "KB", SurfaceKind::Keyboard, 6, 22));
        kernel.declare(SurfaceInfo::grid("mouse", "Mouse", SurfaceKind::Mouse, 9, 7));
        kernel.declare(SurfaceInfo::grid("strip", "OpenRGB Strip", SurfaceKind::Generic, 1, 10));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(catalog);
        adapter.handle_wire_line("v1;load;Marvel Rivals;7777", &mut kernel, t0);
        assert!(adapter.has_lighting_claims(), "Marvel Rivals Start must paint surfaces");
        assert!(kernel.resolve("kb", t0).is_some());
        assert!(kernel.resolve("strip", t0).is_some());

        let t1 = t0 + Duration::from_millis(33);
        adapter.handle_wire_line(r#"v1;play;PlayerDie;{"name":"Marvel Rivals","pid":7777}"#, &mut kernel, t1);
        adapter.tick(&mut kernel, t1);
        let head = adapter.sample_haptics(HapticTarget::Head, t1);
        let body = adapter.sample_body_haptics(t1);
        assert!(
            head.left.amplitude > 0.0 || head.left.transient > 0.0 || body.left.amplitude > 0.0 || body.left.transient > 0.0,
            "PlayerDie must produce live Sensa/body haptic output"
        );
        assert!(
            head.left.frequency_hz >= 40.0 && head.left.frequency_hz <= 300.0,
            "PlayerDie v6 normalized pitch must scale to real Hz via frequency_range, got {}",
            head.left.frequency_hz
        );

        // Execute ALL 1,150 real Marvel Rivals ExternalCommands end-to-end!
        let mr_cmds: Vec<String> = adapter
            .catalog
            .game("Marvel Rivals")
            .unwrap()
            .config
            .external_commands
            .values()
            .map(|c| c.id.clone())
            .collect();
        let mut t_sim = t1;
        let mut lit_cmds = 0usize;
        let mut hap_cmds = 0usize;
        for cmd_id in &mr_cmds {
            t_sim += Duration::from_millis(33);
            let line = format!(r#"v1;play;{cmd_id};{{"name":"Marvel Rivals","pid":7777}}"#);
            adapter.handle_wire_line(&line, &mut kernel, t_sim);
            adapter.tick(&mut kernel, t_sim);
            if adapter.has_lighting_claims() {
                lit_cmds += 1;
            }
            let h = adapter.sample_haptics(HapticTarget::Head, t_sim);
            let b = adapter.sample_body_haptics(t_sim);
            assert!(h.left.amplitude.is_finite() && h.left.frequency_hz.is_finite());
            assert!(b.left.amplitude.is_finite() && b.left.frequency_hz.is_finite());
            if h.left.amplitude > 0.0 || h.left.transient > 0.0 || b.left.amplitude > 0.0 || b.left.transient > 0.0 {
                hap_cmds += 1;
            }
        }
        assert_eq!(mr_cmds.len(), 1150);
        assert!(lit_cmds > 1000 && hap_cmds > 100, "lit={lit_cmds}, hap={hap_cmds}");
        eprintln!("ALL 1,150 MARVEL RIVALS COMMANDS EXECUTED CLEANLY: lit_ticks={lit_cmds}, haptic_ticks={hap_cmds}");
        adapter.unload_game(&mut kernel);
        assert!(!adapter.has_lighting_claims());
        eprintln!(
            "REAL MARVEL RIVALS PASS: index={idx_ms}ms, load={mr_ms}ms, 1150 cmds, 5086 chroma, 1207 haps, haptics={head:?}"
        );

        // Sweep EVERY indexed game in the official 261-game catalog through lazy load + evict!
        let mut swept_games = 0usize;
        let mut swept_cmds = 0usize;
        let mut swept_chroma = 0usize;
        let mut swept_haps = 0usize;
        let mut full_cat = HapticCatalog::index_from_dir_cancellable(root, None).unwrap();
        let names: Vec<String> = full_cat.game_dirs.values().map(|(n, _)| n.clone()).collect();
        let mut skipped = Vec::new();
        for name in &names {
            if full_cat.ensure_game_loaded(name, None) {
                if let Some(g) = full_cat.game(name) {
                    swept_games += 1;
                    swept_cmds += g.config.external_commands.len();
                    swept_chroma += g.chroma_assets.len();
                    swept_haps += g.haps_assets.len();
                }
                full_cat.evict_lazy(name);
            } else {
                skipped.push(name.clone());
            }
        }
        if !skipped.is_empty() {
            eprintln!("SKIPPED GAMES ({}): {skipped:?}", skipped.len());
        }
        assert!(full_cat.games.is_empty(), "evict_lazy must leave 0 games cached in RAM");
        assert_eq!(swept_games, 260, "expected 100% (260/260) of official Razer catalog games loaded!");
        eprintln!(
            "FULL 261-GAME SWEEP PASS: games={swept_games}, cmds={swept_cmds}, chroma={swept_chroma}, haps={swept_haps}, cached_after_evict={}",
            full_cat.games.len()
        );
    }

    #[test]
    fn parses_real_world_config_quirks_from_official_catalog() {
        let cfg = WyvrnConfig::parse_json(
            r#"{
              "ExternalCommands": [
                {
                  "External_Command_ID": "ScreamerIdle",
                  "Chroma_Events": [{ "Chroma_Effect": "Idle_Keyboard", "Loop": -1 }]
                },
                {
                  "External_Command_ID": "MechaOnce",
                  "Chroma_Events": [{ "Chroma_Effect": "Once_Keyboard", "Loop": 1 }]
                },
                {
                  "External_Command_ID": "MechaMulti",
                  "Chroma_Events": [{ "Chroma_Effect": "Multi_Keyboard", "Loop": 10 }]
                },
                {
                  "External_Command_ID": "Zipline",
                  "Haptic_Events": [{ "Haptic_Effect": "Zip", "Loop": "infinity", "Mixing": "Merge" }]
                },
                {
                  "External_Command_ID": "NestedHaptic",
                  "Haptic_Events": [[{ "Haptic_Effect": "Nested", "Loop": 0, "Mixing": "Merge" }]]
                }
              ]
            }"#,
        )
        .unwrap();
        assert!(cfg.resolve("ScreamerIdle").unwrap().chroma_events[0].looping);
        assert!(!cfg.resolve("MechaOnce").unwrap().chroma_events[0].looping);
        assert!(cfg.resolve("MechaMulti").unwrap().chroma_events[0].looping);
        assert_eq!(cfg.resolve("Zipline").unwrap().haptic_events[0].loop_count, -1);
        assert_eq!(cfg.resolve("NestedHaptic").unwrap().haptic_events.len(), 1);
        assert_eq!(cfg.resolve("NestedHaptic").unwrap().haptic_events[0].haptic_effect, "Nested");
    }

    #[test]
    fn play_blocks_live_foreign_pid_but_evicts_crashed_pid() {
        let mut cat = HapticCatalog::new();
        let entry_a = GameCatalogEntry { name: "GameA".into(), ..Default::default() };
        let entry_b = GameCatalogEntry { name: "GameB".into(), ..Default::default() };
        cat.insert_game(entry_a);
        cat.insert_game(entry_b);

        let mut adapter = WyvrnAdapter::new(cat);
        let mut k = Kernel::new();
        let t0 = Instant::now();

        adapter.handle_command(
            &WyvrnWireCommand::Load { game_name: "GameA".into(), pid: Some(100) },
            &mut k,
            t0,
        );
        assert_eq!(adapter.active_game(), Some("GameA"));

        // While PID 100 is alive, Load from another PID or Play switching games with pid=None must fail.
        adapter.set_pid_alive_probe(|pid| pid == 100);
        adapter.handle_command(
            &WyvrnWireCommand::Load { game_name: "GameB".into(), pid: Some(200) },
            &mut k,
            t0,
        );
        assert_eq!(adapter.active_game(), Some("GameA"), "live PID must block foreign Load");
        adapter.handle_command(
            &WyvrnWireCommand::Play {
                event_name: "Idle".into(),
                game_name: Some("GameB".into()),
                pid: None,
                fallback_event: None,
                priority: None,
            },
            &mut k,
            t0,
        );
        assert_eq!(adapter.active_game(), Some("GameA"), "live PID must block pid=None game switch");

        // While PID 100 is alive, foreign PID 200 cannot hijack GameA via Play.
        adapter.handle_command(
            &WyvrnWireCommand::Play {
                event_name: "Idle".into(),
                game_name: Some("GameB".into()),
                pid: Some(200),
                fallback_event: None,
                priority: None,
            },
            &mut k,
            t0,
        );
        assert_eq!(adapter.active_game(), Some("GameA"), "live PID must not be hijacked");

        // Once PID 100 dies without Unload, PID 200 cleanly takes over.
        adapter.set_pid_alive_probe(|pid| pid == 200);
        adapter.handle_command(
            &WyvrnWireCommand::Play {
                event_name: "Idle".into(),
                game_name: Some("GameB".into()),
                pid: Some(200),
                fallback_event: None,
                priority: None,
            },
            &mut k,
            t0,
        );
        assert_eq!(adapter.active_game(), Some("GameB"), "dead PID must be evicted for new game");
    }

    fn build_synthetic_pe64(version: [u16; 4], exports: &[&str]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x1000];
        // DOS header
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        // PE header + COFF (2 sections: .rdata/.edata @ RVA 0x1000 raw 0x200, .rsrc @ RVA 0x2000 raw 0x800)
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[0x86..0x88].copy_from_slice(&2u16.to_le_bytes());
        buf[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes()); // optional header size
        let opt = 0x98;
        buf[opt..opt + 2].copy_from_slice(&0x20Bu16.to_le_bytes()); // PE32+
        buf[opt + 108..opt + 112].copy_from_slice(&3u32.to_le_bytes()); // 3 data directories
        buf[opt + 112..opt + 116].copy_from_slice(&0x1000u32.to_le_bytes()); // Export RVA
        buf[opt + 128..opt + 132].copy_from_slice(&0x2000u32.to_le_bytes()); // Resource RVA
        let sec = opt + 0xF0;
        // Section 0 (.edata)
        buf[sec + 8..sec + 12].copy_from_slice(&0x400u32.to_le_bytes());
        buf[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        buf[sec + 16..sec + 20].copy_from_slice(&0x400u32.to_le_bytes());
        buf[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
        // Section 1 (.rsrc)
        let s1 = sec + 40;
        buf[s1 + 8..s1 + 12].copy_from_slice(&0x400u32.to_le_bytes());
        buf[s1 + 12..s1 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
        buf[s1 + 16..s1 + 20].copy_from_slice(&0x400u32.to_le_bytes());
        buf[s1 + 20..s1 + 24].copy_from_slice(&0x800u32.to_le_bytes());

        // Export directory at raw 0x200 (RVA 0x1000)
        buf[0x200 + 24..0x200 + 28].copy_from_slice(&(exports.len() as u32).to_le_bytes());
        buf[0x200 + 32..0x200 + 36].copy_from_slice(&0x1040u32.to_le_bytes()); // names table RVA
        let mut str_off = 0x280usize;
        for (i, name) in exports.iter().enumerate() {
            let name_rva = 0x1000u32 + (str_off - 0x200) as u32;
            let slot = 0x240 + i * 4;
            buf[slot..slot + 4].copy_from_slice(&name_rva.to_le_bytes());
            buf[str_off..str_off + name.len()].copy_from_slice(name.as_bytes());
            buf[str_off + name.len()] = 0;
            str_off += name.len() + 1;
        }

        // Resource tree at raw 0x800 (RVA 0x2000)
        // L1 dir (offset 0x00): 1 ID entry (RT_VERSION=16 -> subdir 0x18)
        buf[0x800 + 14..0x800 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[0x810..0x814].copy_from_slice(&16u32.to_le_bytes());
        buf[0x814..0x818].copy_from_slice(&(0x8000_0000u32 | 0x18).to_le_bytes());
        // L2 dir (offset 0x18): 1 ID entry (1 -> subdir 0x30)
        buf[0x818 + 14..0x818 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[0x828..0x82C].copy_from_slice(&1u32.to_le_bytes());
        buf[0x82C..0x830].copy_from_slice(&(0x8000_0000u32 | 0x30).to_le_bytes());
        // L3 dir (offset 0x30): 1 ID entry (1033 -> data entry 0x48)
        buf[0x830 + 14..0x830 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[0x840..0x844].copy_from_slice(&1033u32.to_le_bytes());
        buf[0x844..0x848].copy_from_slice(&0x48u32.to_le_bytes());
        // Data entry (offset 0x48): RVA 0x2060, size 92
        buf[0x848..0x84C].copy_from_slice(&0x2060u32.to_le_bytes());
        buf[0x84C..0x850].copy_from_slice(&92u32.to_le_bytes());
        // VS_VERSIONINFO at raw 0x860 (RVA 0x2060)
        buf[0x860..0x862].copy_from_slice(&92u16.to_le_bytes());
        buf[0x862..0x864].copy_from_slice(&52u16.to_le_bytes());
        let key: [u8; 32] = [
            b'V', 0, b'S', 0, b'_', 0, b'V', 0, b'E', 0, b'R', 0, b'S', 0, b'I', 0,
            b'O', 0, b'N', 0, b'_', 0, b'I', 0, b'N', 0, b'F', 0, b'O', 0, 0, 0,
        ];
        buf[0x866..0x886].copy_from_slice(&key);
        buf[0x888..0x88C].copy_from_slice(&0xFEEF_04BDu32.to_le_bytes());
        let ms = (u32::from(version[0]) << 16) | u32::from(version[1]);
        let ls = (u32::from(version[2]) << 16) | u32::from(version[3]);
        buf[0x890..0x894].copy_from_slice(&ms.to_le_bytes());
        buf[0x894..0x898].copy_from_slice(&ls.to_le_bytes());
        buf
    }

    #[test]
    fn rzchromatic_pe_probe_classifies_old_ready_missing_exports_and_corrupt() {
        let ready = build_synthetic_pe64([2, 0, 2, 0], &RZ_CHROMATIC_REQUIRED_EXPORTS);
        assert_eq!(probe_rzchromatic_pe(&ready), RzChromaticStatus::Ready { version: [2, 0, 2, 0] });

        let old = build_synthetic_pe64([1, 0, 0, 30], &["InitSDK", "SetEventName", "UnInit"]);
        assert_eq!(probe_rzchromatic_pe(&old), RzChromaticStatus::TooOld { version: [1, 0, 0, 30] });

        let missing = build_synthetic_pe64([2, 1, 0, 0], &["PluginCoreInitSDK"]);
        assert_eq!(
            probe_rzchromatic_pe(&missing),
            RzChromaticStatus::MissingExports {
                version: Some([2, 1, 0, 0]),
                missing: vec!["PluginCoreSetEventName", "PluginCoreUnInit"],
            }
        );

        assert!(matches!(probe_rzchromatic_pe(b"not-a-pe"), RzChromaticStatus::Unreadable(_)));
        assert!(matches!(probe_rzchromatic_pe(&ready[..10]), RzChromaticStatus::Unreadable(_)));
    }

    #[test]
    fn reload_catalog_reloads_active_game_from_new_catalog() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let mut adapter = WyvrnAdapter::new(HapticCatalog::new());
        adapter.handle_wire_line("v1;load;DemoGame;4242", &mut k, t0);
        assert_eq!(adapter.active_game(), Some("DemoGame"));
        assert!(!adapter.has_lighting_claims(), "empty catalog cannot paint");

        let cfg_json = r#"{
          "ExternalCommands": [
            {
              "External_Command_ID": "Start",
              "Chroma_Events": [{ "Chroma_Effect": "Idle_Keyboard", "Category": "Idle", "Loop": "infinity" }]
            }
          ]
        }"#;
        let mut entry = GameCatalogEntry {
            name: "DemoGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        entry.insert_chroma("Idle_Keyboard", solid_kb(Rgb(255, 0, 0), 1, 0.033));
        let mut loaded_cat = HapticCatalog::new();
        loaded_cat.insert_game(entry);

        adapter.reload_catalog(loaded_cat, &mut k, t0);
        assert_eq!(adapter.active_game(), Some("DemoGame"));
        assert_eq!(adapter.active_pid(), Some(4242));
        assert!(adapter.has_lighting_claims(), "reloaded catalog must activate Start/Idle immediately");
    }

    #[test]
    fn blend_modes_and_strength_compose_over_base_layer() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
        let t0 = Instant::now();
        let base_owner = k.next_source();
        let _ = k.claim(
            "kb",
            base_owner,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(Rgb(100, 150, 200)),
            t0,
        );

        let cfg_json = r#"{
          "ExternalCommands": [
            {
              "External_Command_ID": "Start",
              "Chroma_Events": [{ "Chroma_Effect": "Solid_Kb", "Category": "Idle", "Loop": "infinity" }]
            }
          ]
        }"#;
        let mut entry = GameCatalogEntry {
            name: "BlendGame".to_string(),
            config: WyvrnConfig::parse_json(cfg_json).unwrap(),
            ..Default::default()
        };
        entry.insert_chroma("Solid_Kb", solid_kb(Rgb(120, 60, 40), 1, 0.033));
        let mut cat = HapticCatalog::new();
        cat.insert_game(entry);

        let policy = PaintPolicy::opaque();
        let mut adapter = WyvrnAdapter::with_policy(cat, Arc::clone(&policy));
        adapter.handle_wire_line("v1;load;BlendGame;101", &mut k, t0);

        // Over (replace)
        assert_eq!(k.resolve("kb", t0).unwrap()[0], Some(Rgb(120, 60, 40)));
        // Add (boost)
        policy.update(crate::arbiter::BlendMode::Add, 100, 0, None);
        assert_eq!(k.resolve("kb", t0).unwrap()[0], Some(Rgb(220, 210, 240)));
        // Multiply (tint)
        policy.update(crate::arbiter::BlendMode::Multiply, 100, 0, None);
        assert_eq!(k.resolve("kb", t0).unwrap()[0], Some(Rgb(47, 35, 31)));
        // Screen (merge)
        policy.update(crate::arbiter::BlendMode::Screen, 100, 0, None);
        assert_eq!(k.resolve("kb", t0).unwrap()[0], Some(Rgb(173, 175, 209)));
        // Strength 50% Over
        policy.update(crate::arbiter::BlendMode::Over, 50, 0, None);
        assert_eq!(k.resolve("kb", t0).unwrap()[0], Some(Rgb(110, 105, 120)));
    }

    #[test]
    fn parse_unload_accepts_json_game_id_and_enforces_matching_pid() {
        let cmd = WyvrnWireCommand::parse(r#"v1;unload;{"gameID":{"name":"Marvel Rivals","PID":22856}}"#).unwrap();
        assert_eq!(
            cmd,
            WyvrnWireCommand::Unload {
                game_name: "Marvel Rivals".to_string(),
                pid: Some(22856),
            }
        );
        let load = WyvrnWireCommand::parse(r#"v1;load;{"gameID":{"name":"Marvel Rivals","PID":22856}}"#).unwrap();
        assert_eq!(
            load,
            WyvrnWireCommand::Load {
                game_name: "Marvel Rivals".to_string(),
                pid: Some(22856),
            }
        );
        // Bare unload without PID stays rejected against a live PID-owned session.
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
        let mut entry = GameCatalogEntry { name: "Marvel Rivals".to_string(), ..Default::default() };
        entry.insert_chroma("Idle_Kb", solid_kb(Rgb(10, 20, 30), 1, 1.0));
        let mut cat = HapticCatalog::new();
        cat.insert_game(entry);
        let mut adapter = WyvrnAdapter::new(cat);
        let t0 = Instant::now();
        adapter.handle_wire_line("v1;load;Marvel Rivals;22856", &mut k, t0);
        adapter.handle_wire_line("v1;unload;Marvel Rivals", &mut k, t0);
        assert_eq!(adapter.active_game(), Some("Marvel Rivals"));
        adapter.handle_wire_line(r#"v1;unload;{"gameID":{"name":"Marvel Rivals","PID":99999}}"#, &mut k, t0);
        assert_eq!(adapter.active_game(), Some("Marvel Rivals"));
        adapter.handle_wire_line(r#"v1;unload;{"gameID":{"name":"Marvel Rivals","PID":22856}}"#, &mut k, t0);
        assert_eq!(adapter.active_game(), None);
    }
}
