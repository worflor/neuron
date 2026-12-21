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
//! - Bus telemetry (`wyvrn.active_game`, `wyvrn.last_event`, `wyvrn.event_count`,
//!   `wyvrn.haptic_active`) for Neuron's `Trigger -> Action` spine.
//! - Canonical C ABI `AppInfoType` (`3,592` bytes) and `RZRESULT_*` codes from `WyvrnErrors.h`.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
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

/// Shared-memory mapping GUID written by `RzChromatic64.dll` (`PluginCoreSetEventName`).
pub const WYVRN_EVENT_RING_GUID: &str = "280F4D44-6AC8-4B21-9F33-EFD0548D76B4";

/// Byte offset of slot 0 inside `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}`.
pub const RING_RECORD_BASE: usize = 0x8;

/// Byte stride per ring-buffer slot (`32,776` bytes).
pub const RING_RECORD_STRIDE: usize = 0x8008;

/// Number of ring-buffer slots.
pub const RING_SLOT_COUNT: usize = 100;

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

const _: () = assert!(std::mem::size_of::<AppInfoType>() == 3592);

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
    if N == 0 {
        return buf;
    }
    for (dst, unit) in buf.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *dst = unit;
    }
    buf
}

fn decode_utf16_z(units: &[u16]) -> String {
    let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..len])
}

// ── Shared-memory ring buffer codec ─────────────────────────────────────────────────────────

/// Stateless/stateful reader over the `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}` ring buffer.
#[derive(Clone, Debug, Default)]
pub struct EventRingReader {
    last_counter: Option<u32>,
}

impl EventRingReader {
    /// Create a fresh reader (baselines on first poll without replaying stale records).
    pub fn new() -> Self {
        Self { last_counter: None }
    }

    /// Create a reader starting from counter `0` (replays from record 1; useful for tests/mocks).
    pub fn from_zero() -> Self {
        Self { last_counter: Some(0) }
    }

    /// Current counter value last observed.
    pub fn last_counter(&self) -> Option<u32> {
        self.last_counter
    }

    /// Poll `buf` (must be at least [`RING_TOTAL_SIZE`] bytes) and return any newly written
    /// UTF-16LE record strings in chronological order.
    pub fn poll(&mut self, buf: &[u8]) -> Vec<String> {
        if buf.len() < RING_TOTAL_SIZE {
            return Vec::new();
        }
        let counter = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let Some(prev) = self.last_counter else {
            self.last_counter = Some(counter);
            return Vec::new();
        };
        if counter == prev {
            return Vec::new();
        }
        let delta = counter.wrapping_sub(prev) as usize;
        let count = delta.min(RING_SLOT_COUNT);
        let start = counter.wrapping_sub(count as u32);
        let mut out = Vec::with_capacity(count);
        for i in 1..=count {
            let seq = start.wrapping_add(i as u32);
            if let Some(record) = read_ring_slot(buf, seq) {
                if !record.is_empty() {
                    out.push(record);
                }
            }
        }
        self.last_counter = Some(counter);
        out
    }
}

/// Read the UTF-16LE string stored at 1-indexed sequence number `seq`.
pub fn read_ring_slot(buf: &[u8], seq: u32) -> Option<String> {
    if seq == 0 || buf.len() < RING_TOTAL_SIZE {
        return None;
    }
    let slot = ((seq.wrapping_sub(1)) as usize) % RING_SLOT_COUNT;
    let base = RING_RECORD_BASE + slot * RING_RECORD_STRIDE;
    let max_units = RING_MAX_CHARS.min(RING_RECORD_STRIDE / 2);
    let mut units = Vec::new();
    for i in 0..max_units {
        let off = base + i * 2;
        let unit = u16::from_le_bytes([buf[off], buf[off + 1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    Some(String::from_utf16_lossy(&units))
}

/// Write a record string into the ring buffer (`Global\{280F4D44-...}`) and advance the counter.
/// Returns the new 1-indexed counter value, or `None` if `buf` is too small.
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
    for unit in record.encode_utf16().take(max_units) {
        let off = base + written * 2;
        let bytes = unit.to_le_bytes();
        buf[off] = bytes[0];
        buf[off + 1] = bytes[1];
        written += 1;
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
                let (game_name, pid) = split_game_and_pid(arg_rest);
                if game_name.is_empty() {
                    return None;
                }
                Some(Self::Load { game_name, pid })
            }
            "unload" => {
                let (game_name, pid) = split_game_and_pid(arg_rest);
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
                let (event_part, json_part) = split_trailing_json(arg_rest);
                let mut game_name = None;
                let mut pid = None;
                let mut priority = None;
                let mut fallback_event = None;
                if let Some(js) = json_part {
                    if let Ok(meta) = serde_json::from_str::<PlayMetaOuter>(js) {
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

fn split_game_and_pid(s: &str) -> (String, Option<u32>) {
    if let Some((left, right)) = s.rsplit_once(';') {
        if let Ok(pid) = right.trim().parse::<u32>() {
            return (left.trim().to_string(), Some(pid));
        }
    }
    (s.trim().to_string(), None)
}

fn split_trailing_json(s: &str) -> (&str, Option<&str>) {
    if let Some(idx) = s.rfind(";{") {
        (&s[..idx], Some(&s[idx + 1..]))
    } else {
        (s, None)
    }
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
                            let h = hk.trim();
                            if !h.is_empty() {
                                hotkeys.push(h.to_ascii_uppercase());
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
    if s.len() > suffix.len() && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
        Some(&s[..s.len() - suffix.len()])
    } else {
        None
    }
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
    #[serde(rename = "Haptic_Events", alias = "haptic_events", default)]
    haptic_events: Vec<RawHapticEvent>,
    #[serde(rename = "Interrupts_Commands", alias = "interrupts_commands", default)]
    interrupts_commands: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawChromaEvent {
    #[serde(rename = "Chroma_Effect", alias = "chroma_effect", default)]
    chroma_effect: String,
    #[serde(rename = "Animation", alias = "animation", default)]
    animation: Option<String>,
    #[serde(rename = "Loop", alias = "loop", default)]
    loop_mode: Option<String>,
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
    #[serde(rename = "Loop", alias = "loop", default)]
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

impl WyvrnConfig {
    /// Parse a `WYVRN.config` JSON string (UTF-8, BOM tolerated).
    pub fn parse_json(text: &str) -> Result<Self, serde_json::Error> {
        let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw: RawWyvrnConfig = serde_json::from_str(clean)?;
        let mut cfg = Self::default();

        for a in raw.alias_events {
            if !a.from.is_empty() && !a.to.is_empty() {
                cfg.aliases.insert(a.from.to_ascii_lowercase(), a.to);
            }
        }
        for g in raw.groups {
            if !g.id.is_empty() {
                cfg.groups.insert(g.id.to_ascii_lowercase(), g.members);
            }
        }
        for cmd in raw.external_commands {
            let norm = normalize_command(cmd);
            if norm.id.is_empty() {
                continue;
            }
            let key = norm.id.to_ascii_lowercase();
            // Aggregate duplicate `External_Command_ID` entries (matches `WyvrnConfig.cs`).
            if let Some(existing) = cfg.external_commands.get_mut(&key) {
                existing.chroma_events.extend(norm.chroma_events);
                existing.haptic_events.extend(norm.haptic_events);
                match (&mut existing.interrupts, norm.interrupts) {
                    (_, InterruptSpec::All) => existing.interrupts = InterruptSpec::All,
                    (InterruptSpec::None, InterruptSpec::Ids(ids)) => {
                        existing.interrupts = InterruptSpec::Ids(ids);
                    }
                    (InterruptSpec::Ids(dst), InterruptSpec::Ids(src)) => dst.extend(src),
                    _ => {}
                }
            } else {
                cfg.external_commands.insert(key, norm);
            }
        }
        for cmd in raw.fallback_commands {
            let norm = normalize_command(cmd);
            if !norm.id.is_empty() {
                cfg.fallback_commands.push(norm);
            }
        }
        Ok(cfg)
    }

    /// Resolve an event ID against `AliasEvents` -> `ExternalCommands` -> `FallbackCommands`.
    pub fn resolve<'a>(&'a self, event_id: &str) -> Option<&'a WyvrnCommandSpec> {
        let canonical = self
            .aliases
            .get(&event_id.to_ascii_lowercase())
            .map_or(event_id, String::as_str);
        let lower = canonical.to_ascii_lowercase();
        if let Some(exact) = self.external_commands.get(&lower) {
            return Some(exact);
        }
        self.fallback_commands
            .iter()
            .find(|fb| simple_regex_matches(&fb.id, canonical))
    }

    /// Expand an [`InterruptSpec`] using `Groups`.
    pub fn expand_interrupts(&self, spec: &InterruptSpec) -> (bool, Vec<String>) {
        match spec {
            InterruptSpec::None => (false, Vec::new()),
            InterruptSpec::All => (true, Vec::new()),
            InterruptSpec::Ids(ids) => {
                let mut out = Vec::new();
                for id in ids {
                    if let Some(members) = self.groups.get(&id.to_ascii_lowercase()) {
                        out.extend(members.iter().cloned());
                    } else {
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
                looping: ce
                    .loop_mode
                    .as_deref()
                    .is_some_and(|l| l.trim().eq_ignore_ascii_case("infinity")),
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
                crossfade_frames: ce.crossfade.unwrap_or(0),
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
    }
}

/// Lightweight zero-dependency case-insensitive regex matcher for `WYVRN.config`
/// `FallbackCommands` (supports `^`, `$`, `|`, `.`, `*`, `+`, `?`, and escapes `\x`).
pub fn simple_regex_matches(pattern: &str, text: &str) -> bool {
    let p_lower = pattern.to_ascii_lowercase();
    let t_lower = text.to_ascii_lowercase();
    let t_chars: Vec<char> = t_lower.chars().collect();
    for branch in p_lower.split('|') {
        let anchored_start = branch.starts_with('^');
        let anchored_end = branch.ends_with('$');
        let inner = branch
            .strip_prefix('^')
            .unwrap_or(branch)
            .strip_suffix('$')
            .unwrap_or(branch.strip_prefix('^').unwrap_or(branch));
        let tokens = compile_regex_tokens(inner);
        if anchored_start {
            if regex_match_at(&tokens, &t_chars, 0, anchored_end) {
                return true;
            }
        } else {
            for start in 0..=t_chars.len() {
                if regex_match_at(&tokens, &t_chars, start, anchored_end) {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
enum RegexAtom {
    Any,
    Lit(char),
}

#[derive(Clone, Copy)]
enum RegexQuant {
    One,
    ZeroOrOne,
    ZeroOrMore,
    OneOrMore,
}

fn compile_regex_tokens(pat: &str) -> Vec<(RegexAtom, RegexQuant)> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let atom = if chars[i] == '\\' && i + 1 < chars.len() {
            i += 1;
            RegexAtom::Lit(chars[i])
        } else if chars[i] == '.' {
            RegexAtom::Any
        } else {
            RegexAtom::Lit(chars[i])
        };
        let quant = if i + 1 < chars.len() {
            match chars[i + 1] {
                '*' => {
                    i += 1;
                    RegexQuant::ZeroOrMore
                }
                '+' => {
                    i += 1;
                    RegexQuant::OneOrMore
                }
                '?' => {
                    i += 1;
                    RegexQuant::ZeroOrOne
                }
                _ => RegexQuant::One,
            }
        } else {
            RegexQuant::One
        };
        out.push((atom, quant));
        i += 1;
    }
    out
}

fn atom_matches(atom: RegexAtom, c: char) -> bool {
    match atom {
        RegexAtom::Any => true,
        RegexAtom::Lit(expected) => expected == c,
    }
}

fn regex_match_at(
    tokens: &[(RegexAtom, RegexQuant)],
    text: &[char],
    pos: usize,
    anchored_end: bool,
) -> bool {
    let Some(&(atom, quant)) = tokens.first() else {
        return !anchored_end || pos == text.len();
    };
    let rest = &tokens[1..];
    match quant {
        RegexQuant::One => {
            pos < text.len()
                && atom_matches(atom, text[pos])
                && regex_match_at(rest, text, pos + 1, anchored_end)
        }
        RegexQuant::ZeroOrOne => {
            (pos < text.len()
                && atom_matches(atom, text[pos])
                && regex_match_at(rest, text, pos + 1, anchored_end))
                || regex_match_at(rest, text, pos, anchored_end)
        }
        RegexQuant::ZeroOrMore => {
            let mut end = pos;
            while end < text.len() && atom_matches(atom, text[end]) {
                end += 1;
            }
            for k in (pos..=end).rev() {
                if regex_match_at(rest, text, k, anchored_end) {
                    return true;
                }
            }
            false
        }
        RegexQuant::OneOrMore => {
            let mut end = pos;
            while end < text.len() && atom_matches(atom, text[end]) {
                end += 1;
            }
            if end == pos {
                return false;
            }
            for k in ((pos + 1)..=end).rev() {
                if regex_match_at(rest, text, k, anchored_end) {
                    return true;
                }
            }
            false
        }
    }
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
}

impl GameCatalogEntry {
    pub fn insert_chroma(&mut self, stem: &str, anim: ChromaAnimation) {
        self.chroma_assets.insert(normalize_asset_stem(stem), anim);
    }

    pub fn insert_haps(&mut self, stem: &str, haps: HapsFile) {
        self.haps_assets.insert(normalize_asset_stem(stem), haps);
    }

    pub fn get_chroma(&self, stem: &str) -> Option<&ChromaAnimation> {
        let key = normalize_asset_stem(stem);
        self.chroma_assets.get(&key).or_else(|| {
            // Fallback: match by basename if config omitted a subfolder.
            let base = key.rsplit('/').next().unwrap_or(&key);
            self.chroma_assets
                .iter()
                .find(|(k, _)| k.rsplit('/').next() == Some(base))
                .map(|(_, v)| v)
        })
    }

    pub fn get_haps(&self, stem: &str) -> Option<&HapsFile> {
        let key = normalize_asset_stem(stem);
        self.haps_assets.get(&key).or_else(|| {
            let base = key.rsplit('/').next().unwrap_or(&key);
            self.haps_assets
                .iter()
                .find(|(k, _)| k.rsplit('/').next() == Some(base))
                .map(|(_, v)| v)
        })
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
#[derive(Clone, Debug, Default)]
pub struct HapticCatalog {
    /// Lowercase game name -> entry.
    pub games: HashMap<String, GameCatalogEntry>,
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
            self.games.insert(entry.name.to_ascii_lowercase(), entry);
        }
    }

    /// Lookup a game entry case-insensitively.
    pub fn game(&self, name: &str) -> Option<&GameCatalogEntry> {
        self.games.get(&name.to_ascii_lowercase())
    }

    /// Load all game folders from a `HapticFolders` root directory on disk (case-insensitive
    /// `wyvrn.config` resolution for Linux/Windows parity).
    pub fn load_from_dir(root: &Path) -> std::io::Result<Self> {
        let mut catalog = Self::new();
        for dir_entry in std::fs::read_dir(root)? {
            let dir_entry = dir_entry?;
            let path = dir_entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Ok(Some(entry)) = load_game_folder(&path, name) {
                catalog.insert_game(entry);
            }
        }
        Ok(catalog)
    }

    /// Default Windows `HapticFolders` install directories checked by Synapse/Interhaptics.
    pub fn default_windows_dirs() -> [PathBuf; 2] {
        [
            PathBuf::from(r"C:\Program Files (x86)\Interhaptics\HapticFolders"),
            PathBuf::from(r"C:\Program Files\Interhaptics\HapticFolders"),
        ]
    }
}

fn load_game_folder(dir: &Path, name: &str) -> std::io::Result<Option<GameCatalogEntry>> {
    let mut config_path: Option<PathBuf> = None;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_file() {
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
    }
    let Some(cfg_path) = config_path else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&cfg_path)?;
    let Ok(config) = WyvrnConfig::parse_json(&text) else {
        return Ok(None);
    };
    let mut entry = GameCatalogEntry {
        name: name.to_string(),
        config,
        chroma_assets: HashMap::new(),
        haps_assets: HashMap::new(),
    };
    walk_assets(dir, dir, &mut entry)?;
    Ok(Some(entry))
}

fn walk_assets(root: &Path, dir: &Path, entry: &mut GameCatalogEntry) -> std::io::Result<()> {
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let p = item.path();
        if p.is_dir() {
            walk_assets(root, &p, entry)?;
        } else if p.is_file() {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            let rel = p.strip_prefix(root).unwrap_or(&p);
            let rel_str = rel.to_string_lossy();
            match ext.as_deref() {
                Some("chroma") => {
                    if let Ok(bytes) = std::fs::read(&p) {
                        if let Ok(anim) = ChromaAnimation::decode(&bytes) {
                            entry.insert_chroma(&rel_str, anim);
                        }
                    }
                }
                Some("haps") => {
                    if let Ok(text) = std::fs::read_to_string(&p) {
                        if let Ok(haps) = HapsFile::parse_json(&text) {
                            entry.insert_haps(&rel_str, haps);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

// ── Per-category playback state machine & `WyvrnAdapter` ────────────────────────────────────

#[derive(Clone, Debug)]
struct PlayingAnim {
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
    remaining_frames: u32,
    total_frames: u32,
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

/// Pure WYVRN protocol adapter driving [`HostApi`] lighting surfaces, [`HapticMixer`], and bus
/// telemetry.
pub struct WyvrnAdapter {
    catalog: HapticCatalog,
    active_game: Option<String>,
    active_pid: Option<u32>,
    owner: Option<SourceId>,
    layers: HashMap<String, LayerId>,
    categories: HashMap<ChromaCategory, CategoryState>,
    hotkeys: HashMap<(usize, usize), ActiveHotkey>,
    pub haptics: HapticMixer,
    last_tick: Option<Instant>,
    origin: Option<Instant>,
    event_count: u64,
    last_event: Option<String>,
}

impl WyvrnAdapter {
    /// Construct a new adapter backed by `catalog`.
    pub fn new(catalog: HapticCatalog) -> Self {
        Self {
            catalog,
            active_game: None,
            active_pid: None,
            owner: None,
            layers: HashMap::new(),
            categories: HashMap::new(),
            hotkeys: HashMap::new(),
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

    /// Total number of `play` events processed.
    pub fn event_count(&self) -> u64 {
        self.event_count
    }

    /// Replace or hot-reload the backing [`HapticCatalog`].
    pub fn set_catalog(&mut self, catalog: HapticCatalog) {
        self.catalog = catalog;
    }

    /// Process a raw wire record string from `Global\{280F4D44-...}` or `ChromaFakeClientData.txt`.
    pub fn handle_wire_line(&mut self, line: &str, host: &mut dyn HostApi, now: Instant) -> bool {
        let Some(cmd) = WyvrnWireCommand::parse(line) else {
            return false;
        };
        self.handle_command(&cmd, host, now);
        true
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
                self.load_game(game_name, *pid, host, now, now_secs);
            }
            WyvrnWireCommand::Unload { game_name, .. } => {
                if self
                    .active_game
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(game_name) || game_name.is_empty())
                {
                    self.unload_game(host);
                }
            }
            WyvrnWireCommand::Stop { event_name } => match event_name {
                Some(ev) if !ev.is_empty() => {
                    self.haptics.interrupt_commands(std::slice::from_ref(ev));
                    for st in self.categories.values_mut() {
                        if st
                            .active
                            .as_ref()
                            .is_some_and(|a| a.command_id.eq_ignore_ascii_case(ev))
                        {
                            st.active = None;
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
                if let Some(g) = game_name {
                    if self
                        .active_game
                        .as_deref()
                        .is_none_or(|cur| !cur.eq_ignore_ascii_case(g))
                    {
                        self.load_game(g, *pid, host, now, now_secs);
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
        let owner = host.next_source();
        host.label_source(owner, &format!("wyvrn: {game_name}"));
        self.owner = Some(owner);
        self.active_game = Some(game_name.to_string());
        self.active_pid = pid;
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
        self.haptics.stop_all();
        self.active_game = None;
        self.active_pid = None;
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
        self.last_event = Some(raw_event.to_string());
        host.publish("wyvrn.last_event", Value::Text(raw_event.to_string()));
        host.publish("wyvrn.event_count", Value::Int(self.event_count as i64));

        if parsed.stop_haptics {
            self.haptics.stop_all();
            host.publish("wyvrn.haptic_active", Value::Bool(false));
            return;
        }
        if parsed.clear_hotkeys {
            self.hotkeys.clear();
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
        } else if !interrupt_ids.is_empty() {
            self.haptics.interrupt_commands(&interrupt_ids);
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
                if let Some(haps) = self.lookup_haps(&he.haptic_effect, is_generic).cloned() {
                    self.haptics.trigger(
                        &cmd_spec.id,
                        &he.haptic_effect,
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

    fn lookup_chroma(&self, stem: &str, prefer_generic: bool) -> Option<&ChromaAnimation> {
        if prefer_generic {
            self.catalog
                .generic
                .as_ref()
                .and_then(|g| g.get_chroma(stem))
                .or_else(|| {
                    self.active_game
                        .as_deref()
                        .and_then(|n| self.catalog.game(n))
                        .and_then(|g| g.get_chroma(stem))
                })
        } else {
            self.active_game
                .as_deref()
                .and_then(|n| self.catalog.game(n))
                .and_then(|g| g.get_chroma(stem))
                .or_else(|| self.catalog.generic.as_ref().and_then(|g| g.get_chroma(stem)))
        }
    }

    fn lookup_haps(&self, stem: &str, prefer_generic: bool) -> Option<&HapsFile> {
        if prefer_generic {
            self.catalog
                .generic
                .as_ref()
                .and_then(|g| g.get_haps(stem))
                .or_else(|| {
                    self.active_game
                        .as_deref()
                        .and_then(|n| self.catalog.game(n))
                        .and_then(|g| g.get_haps(stem))
                })
        } else {
            self.active_game
                .as_deref()
                .and_then(|n| self.catalog.game(n))
                .and_then(|g| g.get_haps(stem))
                .or_else(|| self.catalog.generic.as_ref().and_then(|g| g.get_haps(stem)))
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
                .lookup_chroma(&ce.chroma_effect, is_generic)
                .and_then(first_nonzero_color)
                .unwrap_or(Rgb(255, 255, 255));
            for hk in hotkeys_list {
                let Some(coord) = wyvrn_key_to_matrix(hk) else {
                    continue;
                };
                match cooldown {
                    Some(0) => {
                        self.hotkeys.remove(&coord);
                    }
                    Some(n) if n > 0 => {
                        self.hotkeys.insert(
                            coord,
                            ActiveHotkey {
                                color,
                                remaining_frames: Some(n as u32),
                            },
                        );
                    }
                    _ => {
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

        let Some(anim) = self.lookup_chroma(&ce.chroma_effect, is_generic).cloned() else {
            return;
        };
        let cat = anim.device.category();
        let st = self.categories.entry(cat).or_default();

        if ce.stop_animation {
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
            st.idle = Some(PlayingAnim {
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

        // `OnlyWhenIdle`: ignore if a non-idle animation is currently active.
        if ce.only_when_idle && st.active.is_some() {
            return;
        }

        // Priority & self-interrupt checks.
        if let Some(cur) = &st.active {
            if ce.priority < cur.priority {
                return;
            }
            if !ce.interrupt_self && cur.effect_stem.eq_ignore_ascii_case(&ce.chroma_effect) {
                return;
            }
        }

        // Capture current frame for crossfade if requested.
        let prev_frame = if ce.crossfade_frames > 0 {
            st.active.as_ref().or(st.idle.as_ref()).map(|cur| {
                let (r, c) = anim.dimensions();
                cur.anim.sample_resampled(cur.elapsed_secs, cur.looping, r, c)
            })
        } else {
            None
        };

        if ce.push {
            if let Some(prev) = st.active.take() {
                st.pushed.push(prev);
            }
        }

        st.active = Some(PlayingAnim {
            command_id: command_id.to_string(),
            effect_stem: ce.chroma_effect.clone(),
            anim,
            looping: ce.looping,
            priority: ce.priority,
            elapsed_secs: 0.0,
            last_frame_idx: 0,
        });
        st.crossfade = prev_frame.map(|from_frame| CrossfadeState {
            from_frame,
            remaining_frames: ce.crossfade_frames,
            total_frames: ce.crossfade_frames,
        });
    }

    /// Advance animation clocks, decrement hotkey cooldowns on advancing keyboard frames, and
    /// push updated frames into [`HostApi`]. Call at ~30 Hz (or at any injected `Instant`).
    pub fn tick(&mut self, host: &mut dyn HostApi, now: Instant) {
        let dt = match self.last_tick {
            Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
            None => 0.0,
        };
        self.last_tick = Some(now);
        if self.active_game.is_none() || self.owner.is_none() {
            return;
        }

        let mut kb_advanced_frames: u32 = 0;

        for (&cat, st) in &mut self.categories {
            let mut advanced = 0u32;
            if let Some(active) = &mut st.active {
                active.elapsed_secs += dt;
                let new_idx = active.anim.frame_index_at(active.elapsed_secs, active.looping);
                if new_idx != active.last_frame_idx {
                    advanced = ((dt / WYVRN_TICK_SECS).round() as u32).max(1);
                    active.last_frame_idx = new_idx;
                }
                if active.anim.is_finished(active.elapsed_secs, active.looping) {
                    if let Some(resumed) = st.pushed.pop() {
                        st.active = Some(resumed);
                    } else if st.idle.is_some() {
                        // Fall back to idle when finished.
                        st.active = None;
                    }
                    // Without idle, one-shot holds its last frame (matching official docs).
                }
            } else if let Some(idle) = &mut st.idle {
                idle.elapsed_secs += dt;
                let new_idx = idle.anim.frame_index_at(idle.elapsed_secs, true);
                if new_idx != idle.last_frame_idx {
                    advanced = ((dt / WYVRN_TICK_SECS).round() as u32).max(1);
                    idle.last_frame_idx = new_idx;
                }
            }

            if let Some(cf) = &mut st.crossfade {
                let step = ((dt / WYVRN_TICK_SECS).round() as u32).max(u32::from(dt > 0.0));
                if step >= cf.remaining_frames {
                    st.crossfade = None;
                } else {
                    cf.remaining_frames -= step;
                }
            }

            if cat == ChromaCategory::Keyboard {
                kb_advanced_frames = advanced;
            }
        }

        // Spec rule: `hotkey_cooldown` counts animation frames and does NOT decrement while no
        // animation is advancing.
        if kb_advanced_frames > 0 {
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
        }

        self.paint_all_surfaces(host, now);
    }

    /// Evaluate the current wideband haptic frame for `target` at `now`.
    pub fn sample_haptics(&mut self, target: HapticTarget, now: Instant) -> HapticFrame {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        self.haptics.sample_for_target(target, now_secs)
    }

    /// Evaluate the current 4-motor gamepad rumble hint at `now`.
    pub fn sample_gamepad_rumble(&mut self, now: Instant) -> GamepadRumbleHint {
        let origin = *self.origin.get_or_insert(now);
        let now_secs = now.saturating_duration_since(origin).as_secs_f64();
        self.haptics.sample_gamepad_rumble(now_secs)
    }

    fn paint_all_surfaces(&mut self, host: &mut dyn HostApi, now: Instant) {
        let Some(owner) = self.owner else {
            return;
        };
        let surfaces = host.surfaces();
        for surface in &surfaces {
            let cat = surface_kind_to_category(surface.kind);
            let Some(colors) = self.render_surface(cat, surface) else {
                continue;
            };
            let content = Content::Cells(colors.into_iter().map(Some).collect());
            if let Some(&layer_id) = self.layers.get(&surface.key) {
                if host.set_content(layer_id, content.clone(), now) {
                    continue;
                }
            }
            if let Some(layer_id) = host.claim(
                &surface.key,
                owner,
                band::SESSION,
                LeaseSpec::Ttl(WYVRN_SESSION_TTL),
                content,
                now,
            ) {
                self.layers.insert(surface.key.clone(), layer_id);
            }
        }
    }

    fn render_surface(&self, cat: ChromaCategory, surface: &SurfaceInfo) -> Option<Vec<Rgb>> {
        let st = self.categories.get(&cat);
        let has_hotkeys = cat == ChromaCategory::Keyboard && !self.hotkeys.is_empty();
        let current = st.and_then(|s| s.active.as_ref().or(s.idle.as_ref()));
        if current.is_none() && !has_hotkeys {
            return None;
        }

        let (dst_rows, dst_cols) = surface
            .grid
            .map_or((1, surface.leds), |g| (g.rows, g.cols));

        let mut grid = if let Some(playing) = current {
            let mut sampled = playing.anim.sample_resampled(
                playing.elapsed_secs,
                playing.looping,
                dst_rows,
                dst_cols,
            );
            if let Some(cf) = st.and_then(|s| s.crossfade.as_ref()) {
                let (src_r, src_c) = playing.anim.dimensions();
                let from = crate::adapters::wyvrn_chroma::resample_grid(
                    &cf.from_frame,
                    src_r,
                    src_c,
                    dst_rows,
                    dst_cols,
                );
                let progress = if cf.total_frames > 0 {
                    1.0 - (cf.remaining_frames as f32 / cf.total_frames as f32)
                } else {
                    1.0
                };
                sampled = blend_frames(&from, &sampled, progress);
            }
            sampled
        } else {
            vec![Rgb(0, 0, 0); dst_rows * dst_cols]
        };

        // Overlay keyboard hotkeys onto the 6×22 (or resampled) grid.
        if has_hotkeys {
            for (&(r, c), hk) in &self.hotkeys {
                if r < dst_rows && c < dst_cols {
                    let idx = r * dst_cols + c;
                    if let Some(slot) = grid.get_mut(idx) {
                        *slot = hk.color;
                    }
                }
            }
        }

        // Map grid cells to linear surface LEDs (honouring `matrix_map` when present).
        if surface.matrix_map.is_some() {
            let mut leds = vec![Rgb(0, 0, 0); surface.leds];
            for r in 0..dst_rows {
                for c in 0..dst_cols {
                    if let Some(led_idx) = surface.led_at(r, c) {
                        leds[led_idx] = grid[r * dst_cols + c];
                    }
                }
            }
            Some(leds)
        } else {
            grid.resize(surface.leds, Rgb(0, 0, 0));
            Some(grid)
        }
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
    anim.frames
        .first()
        .and_then(|f| f.colors.iter().copied().find(|&c| c != Rgb(0, 0, 0)))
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
}
