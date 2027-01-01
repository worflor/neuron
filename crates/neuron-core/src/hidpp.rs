// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Logitech HID++ 2.0 — dialect #2 (DIALECT-RND wave 3). **EXPERIMENTAL, spec-implemented, ZERO
//! hardware verification.** Every byte layout here is transcribed from the libratbag / Solaar /
//! Logitech `cpg-docs` documentation (URLs in the frame/reshape comments below), NOT observed on a
//! wire — there is no Logitech device on the development desk. The dialect CLAIMS its pipes, is
//! INTERESTED at vendor granularity, and now ADOPTS: [`HidppDialect::probe`] is REAL — it pings
//! `IRoot`, enumerates the battery/DPI features, and synthesizes a [`crate::synth::Synthesis`] via the
//! `pub(crate)` [`crate::synth::Synthesis::from_probe`] mint seam. What is still missing is HARDWARE:
//! the emitted defs land as `devices/auto/hidpp-<pid>.toml` and are honest-but-UNVERIFIED — the wire
//! layouts they encode have never round-tripped against a real Logitech device. Anyone with the
//! hardware runs `neuron adopt` (or the read-only [`probe_report`] diagnostic) to confirm the spec;
//! the READ-only getters risk nothing, and no setters are synthesized (see [`HidppDialect::probe`]).
//!
//! ## Second wire surface
//! HID++ does NOT use feature reports. A request rides an OUTPUT report (`Transport::write_output`
//! → `WriteFile`) and each reply arrives as an INPUT report (`Transport::read_input` → `ReadFile`).
//! That is the whole reason [`crate::transport::Transport`] grew those two methods.
//!
//! ## The claiming contract (what [`HidppDialect::claims`] PROMISES)
//! `claims()` is a PROMISE, not a guess: "adopt me and I can complete my request/reply round-trip on
//! THIS pipe." [`HidppDialect::probe`] and [`HidppDialect::exec`] UNCONDITIONALLY `write_output` a
//! request and THEN `read_input` its reply, addressed at the one endpoint this dialect knows
//! ([`DEVICE_INDEX`] `0xFF`, direct-attached). So a claimable pipe must satisfy BOTH halves of that
//! flow: a coherent BIDIRECTIONAL HID++ report shape (an output report of a HID++ class AND an input
//! report able to carry the reply) on a DIRECT-attached device (not a receiver — receivers answer on
//! HID++ 1.0 registers / pairing slots this wave can't address). Anything the dialect merely
//! RECOGNIZES but cannot yet drive — a one-direction collection, a receiver, a non-HID++ Logitech
//! pipe — belongs to [`HidppDialect::interested`], NEVER to `claims`: `interested` lands it on the
//! unclaimed-ledger footnote as honest inventory ("logitech vendor pipe, no speakable path yet"),
//! whereas a wrongly-claimed pipe that can't answer surfaces to the user as a 3-strike "unresponsive"
//! device row — pinned to a device index the code itself would have sent to the wrong endpoint. Claim
//! only what you can round-trip; recognize the rest.
//!
//! ## Report shapes (confirmed: cpg-docs `hidpp20/README.rst`)
//! Two frames, identical field layout, different lengths:
//! ```text
//!   byte:  0          1             2              3                    4 .. N
//!          report id  device index  feature index  (function<<4)|swId   parameters
//!   short  0x10       ..            ..             ..                   3 bytes  (total 7)
//!   long   0x11       ..            ..             ..                   16 bytes (total 20)
//! ```
//! Function occupies the high nibble of byte 3, softwareId the low nibble; a reply echoes the
//! softwareId so a client can tell its own replies apart. This implementation frames requests as
//! LONG reports and uses a fixed [`SW_ID`] nibble. Pipes that only advertise SHORT output reports
//! are not claimed until short-request framing is implemented. HID++ 2.0 is big-endian for
//! multi-byte values.
//!
//! ## The semantic reply contract (the load-bearing design point)
//! Everything above the dialect line is dialect-BLIND: `capability::battery_percent` reads
//! `args[1]` as a 0..255 raw level and scales it `*100/255`; `capability::dpi` reads `args[1..5]`
//! as big-endian `X_hi,X_lo,Y_hi,Y_lo`. Those decoders must keep working unchanged for a HID++ mouse.
//! So a dialect's `exec` RESHAPES its raw reply into exactly the arg layout those decoders expect —
//! HID++ returns battery as a 0..100 PERCENTAGE, we scale it back up into the 0..255 space and land
//! it at `args[1]`; HID++ returns a single big-endian DPI, we mirror it onto the X and Y pairs at
//! `args[1..5]`. The command NAMES in the def are the contract keys (`battery_level`, `dpi`), the
//! same names the razer defs use, so the capability layer never learns which family answered.
//!
//! ## Dialect-private spec encoding: the reshape TAG (analogous to razer's varstore prefix bytes)
//! `exec` only receives the raw command spec bytes (class/id/size/args) — it can't know that
//! feature 0x1000-function-0 means "battery". So each HID++ command spec reserves `args[0]` as a
//! RESHAPE TAG owned by this dialect: [`RESHAPE_NONE`] (raw payload, left-aligned), [`RESHAPE_BATTERY`]
//! (percentage→0..255 at args[1]), [`RESHAPE_DPI`] (single DPI mirrored to X/Y at args[1..5]). `exec`
//! STRIPS the tag before building the wire parameters and APPLIES it to the reply. Data stays data;
//! the tag is dialect vocabulary, invisible above the wire. [`HidppDialect::probe`] emits these tags
//! into the synthesized command specs (battery ⇒ [`RESHAPE_BATTERY`], DPI ⇒ [`RESHAPE_DPI`]).

use crate::dialect::Dialect;
use crate::transport::{HidDeviceInfo, Transport};
use anyhow::{bail, Result};

/// Logitech's USB vendor id.
pub const HIDPP_VID: u16 = 0x046D;

/// Logitech Logi Dock USB PID (`0x046D:0x0ACC`, HID Telephony + Vendor `0xFFA0`/`0xFFA1`).
pub const LOGI_DOCK_PID: u16 = 0x0ACC;

/// Logi Bolt (`0x046D:0xC548`) HID++ 1.0 receiver registers.
pub const REG_BOLT_UNIQUE_ID: u8 = 0xFB;
pub const REG_PAIRING_INFO: u8 = 0xB5;
pub const SUB_BOLT_PAIRING_INFO_BASE: u8 = 0x50;
pub const SUB_BOLT_DEVICE_NAME_BASE: u8 = 0x60;
pub const REG_BOLT_DISCOVERY: u8 = 0xC0;
pub const REG_BOLT_PAIRING: u8 = 0xC1;
pub const NOTIF_DEVICE_CONNECTION: u8 = 0x41;

/// Logi Bolt `0x41` connection-notification device kind nibble (differs from Unifying on `0x07..=0x09`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoltDeviceKind {
    Unknown,
    Keyboard,
    Mouse,
    Numpad,
    Presenter,
    Remote,
    Trackball,
    Touchpad,
}

impl BoltDeviceKind {
    #[must_use]
    pub const fn from_bolt_nibble(nibble: u8) -> Self {
        match nibble & 0x0F {
            0x01 => Self::Keyboard,
            0x02 => Self::Mouse,
            0x03 => Self::Numpad,
            0x04 => Self::Presenter,
            0x07 => Self::Remote,
            0x08 => Self::Trackball,
            0x09 => Self::Touchpad,
            _ => Self::Unknown,
        }
    }
}

/// Extract little-endian wireless PID (WPID) from a Logi Bolt `0xB5 / 0x5N` long-register reply.
#[must_use]
pub const fn parse_bolt_pairing_wpid_le(params: &[u8]) -> Option<u16> {
    if params.len() < 4 {
        return None;
    }
    Some(u16::from_le_bytes([params[2], params[3]]))
}

/// Returns `true` if `report` is a Logi Dock (`0x0ACC`) 30-second keepalive ping
/// (`04 02 01 02`) rather than a real video-button press (`04 02 01 01` / `00`).
#[must_use]
pub const fn is_logi_dock_keepalive(report: &[u8]) -> bool {
    report.len() >= 4
        && report[0] == 0x04
        && report[1] == 0x02
        && report[2] == 0x01
        && report[3] == 0x02
}

/// Known Logitech USB RECEIVER product ids (Unifying / Bolt / Nano / Lightspeed / EX100 families).
/// The receiver itself at [`DEVICE_INDEX`] `0xFF` speaks HID++ 1.0 registers; the devices paired to it
/// answer the 2.0 feature protocol on pairing slots `1..=6` ([`PAIRING_SLOTS`]), so a receiver is
/// adopted through the first slot whose device answers. List transcribed from Solaar `lib/logitech_receiver/base_usb.py` (the canonical VID-0x046D
/// receiver enumeration; cross-checked against libratbag). `claims()` already gates on the VID, so an
/// OEM-rebranded pid that is not truly a 0x046D device simply never matches — harmless.
const RECEIVER_PIDS: &[u16] = &[
    0xC517, // EX100 27 MHz receiver
    // Nano receivers (incl. the "advanced" 0xC52F and Dell/Lenovo rebrands)
    0xC518, 0xC51A, 0xC51B, 0xC521, 0xC525, 0xC526, 0xC52E, 0xC52F, 0xC531, 0xC534, 0xC535, 0xC537, 0x6042,
    0xC52B, 0xC532, // Unifying receivers
    0xC548, // Bolt receiver
    // Lightspeed receivers
    0xC539, 0xC53A, 0xC53D, 0xC53F, 0xC541, 0xC545, 0xC547, 0xC54D,
];

/// Is `pid` one of the [`RECEIVER_PIDS`]?
pub fn is_receiver_pid(pid: u16) -> bool {
    RECEIVER_PIDS.contains(&pid)
}

const REPORT_ID_SHORT: u8 = 0x10; // 7-byte short report
const REPORT_ID_LONG: u8 = 0x11; // 20-byte long report
const REPORT_ID_VERY_LONG: u8 = 0x12; // 64-byte very-long report
const SHORT_LEN: u16 = 7;
const LONG_LEN: usize = 20;
const VERY_LONG_LEN: usize = 64;
const MAX_HIDPP_RX_LEN: usize = 256;

/// Device index of a direct-attached (corded or Bluetooth) HID++ 2.0 device (cpg-docs).
const DEVICE_INDEX: u8 = 0xFF;

/// The pairing slots a receiver's devices answer on: a receiver holds at most six (Solaar
/// `receiver.py` L178-L187 @e7304c4c). It answers an empty or unreachable slot at once with a HID++
/// 1.0 error.
const PAIRING_SLOTS: std::ops::RangeInclusive<u8> = 1..=6;

/// The device index a def's `transaction_id` names: 0 (no razer meaning here) is the direct device,
/// 1..=6 a receiver's pairing slot.
fn address_of(transaction_id: u8) -> u8 {
    if transaction_id == 0 { DEVICE_INDEX } else { transaction_id }
}

/// Our fixed softwareId nibble (byte 3 low nibble); a reply echoes it so we can match our own.
/// Other clients sharing the device claim fixed ids (Solaar `base.py` @e7304c4c: 0x07 OpenRGB,
/// 0x0A LGSTrayEx, 0x0B Solaar, 0x0D G HUB, 0x0F firmware); 0x0C collides with none and keeps the
/// high bit set so notifications (swId 0) stay distinct.
const SW_ID: u8 = 0x0C;

/// Reply wait, by time: a busy device interleaves notifications ahead of our reply, so frames that
/// aren't ours never shorten the wait (Solaar waits by deadline too). Silence ends it sooner.
const REPLY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
const READ_WINDOW_MS: u32 = 100;
const MAX_SILENT_WINDOWS: u32 = 10;

// IRoot (feature 0x0000) — confirmed: cpg-docs `hidpp20/features/0x0000-IRoot.rst`.
const IROOT_FEATURE: u8 = 0x00;
const IROOT_FN_GET_FEATURE: u8 = 0x00; // getFeature(featureId) → featureIndex
const IROOT_FN_GET_PROTOCOL: u8 = 0x01; // getProtocolVersion(pingData) → major,minor,pingEcho

/// A distinctive ping token echoed by getProtocolVersion — lets [`probe_report`] confirm the reply
/// is genuinely ours and the device is HID++ 2.0 (a 1.0 device would not echo it the same way).
const PING_TOKEN: u8 = 0x5A;

// Error markers in the feature-index slot (byte 2) — confirmed: Linux `hid-logitech-hidpp.c`
// (`HIDPP_ERROR` 0x8f / `HIDPP20_ERROR` 0xff). For BOTH, the error code sits at byte 5.
const ERR_HIDPP10: u8 = 0x8F;
const ERR_HIDPP20: u8 = 0xFF;

/// Reshape tags — the dialect-private `args[0]` vocabulary (see module doc).
pub const RESHAPE_NONE: u8 = 0x00;
pub const RESHAPE_BATTERY: u8 = 0x01;
pub const RESHAPE_DPI: u8 = 0x02;
/// 0x2202 getSensorDpiParameters: X and Y read separately.
pub const RESHAPE_DPI_XY: u8 = 0x03;
pub const RESHAPE_UNIFIED_BATTERY: u8 = 0x04;
pub const RESHAPE_BATTERY_VOLTAGE: u8 = 0x05;

/// Feature ids the probe looks for (documented HID++ 2.0 feature numbers).
pub const FEATURE_BATTERY: u16 = 0x1000; // BatteryLevelStatus
pub const FEATURE_BATTERY_VOLTAGE: u16 = 0x1001; // BatteryVoltage
pub const FEATURE_ADJUSTABLE_DPI: u16 = 0x2201; // AdjustableDPI
/// UnifiedBattery, the battery feature on most Logitech devices since 0x1000; asked when 0x1000 is
/// absent (Solaar `hidpp20.py` L1901-L1904 @e7304c4c).
pub const FEATURE_UNIFIED_BATTERY: u16 = 0x1004;
/// ExtendedAdjustableDPI, the per-axis DPI feature; asked when 0x2201 is absent (Solaar
/// `settings_templates.py` L1088-L1140 @e7304c4c).
pub const FEATURE_EXTENDED_DPI: u16 = 0x2202;
/// DeviceName.
pub const FEATURE_DEVICE_NAME: u16 = 0x0005;
const FN_NAME_COUNT: u8 = 0x00;
const FN_NAME_FRAGMENT: u8 = 0x01;

/// Function ids WITHIN those features, baked into the synthesized command specs as `spec_id` (the
/// razer `id` slot). Function 0 of 0x1000 is getBatteryLevelStatus; getSensorDpi is the read on
/// 0x2201 — matched to the [`reshape`]/`exec` golden tests' `func_swid(0x02)` DPI convention.
const FN_GET_BATTERY_STATUS: u8 = 0x00; // 0x1000 getBatteryLevelStatus → discharge % at payload[0]
const FN_GET_SENSOR_DPI: u8 = 0x02; // 0x2201 getSensorDpi → single big-endian resolution
const FN_VOLTAGE_GET_STATUS: u8 = 0x00; // 0x1001 getBatteryVoltage → [voltage_hi, voltage_lo, flags, ..]
const FN_UNIFIED_GET_STATUS: u8 = 0x01; // 0x1004 getStatus → [state of charge %, level, status, ..]
const FN_EXTENDED_GET_SENSOR_DPI: u8 = 0x05; // 0x2202 getSensorDpiParameters(sensor) → [sensor, X, X default, Y, Y default, ..]

/// Build a 20-byte LONG request. `params` past the 16-byte body is dropped (a long report holds 16).
fn build_long(index: u8, feature_idx: u8, fn_id: u8, params: &[u8]) -> [u8; LONG_LEN] {
    let mut r = [0u8; LONG_LEN];
    r[0] = REPORT_ID_LONG;
    r[1] = index;
    r[2] = feature_idx;
    r[3] = (fn_id << 4) | (SW_ID & 0x0F);
    for (i, b) in params.iter().enumerate() {
        if 4 + i < LONG_LEN {
            r[4 + i] = *b;
        }
    }
    r
}

/// The byte-3 value a reply must echo to be ours: our function in the high nibble, our softwareId low.
fn func_swid(fn_id: u8) -> u8 {
    (fn_id << 4) | (SW_ID & 0x0F)
}

/// Human name for an error code. HID++ 1.0 (marker 0x8F) and 2.0 (0xFF) number their errors
/// differently: 1.0 per Solaar `hidpp10_constants.py` @e7304c4c, 2.0 per cpg-docs.
fn err_name(marker: u8, code: u8) -> &'static str {
    if marker == ERR_HIDPP10 {
        return match code {
            0x01 => "InvalidSubId",
            0x02 => "InvalidAddress",
            0x03 => "InvalidValue",
            0x04 => "ConnectionFailed",
            0x05 => "TooManyDevices",
            0x06 => "AlreadyExists",
            0x07 => "Busy",
            0x08 => "UnknownDevice",
            0x09 => "ResourceError",
            0x0A => "RequestUnavailable",
            0x0B => "UnsupportedParameterValue",
            0x0C => "WrongPinCode",
            _ => "unspecified",
        };
    }
    match code {
        0x00 => "NoError",
        0x01 => "Unknown",
        0x02 => "InvalidArgument",
        0x03 => "OutOfRange",
        0x04 => "HardwareError",
        0x05 => "LogitechInternal",
        0x06 => "InvalidFeatureIndex",
        0x07 => "InvalidFunctionId",
        0x08 => "Busy",
        0x09 => "Unsupported",
        _ => "unspecified",
    }
}

/// Standard HID++ report IDs carry fixed wire lengths; `0x12` very-long may declare its own length.
fn valid_report_shape_for(buf: &[u8], very_long_len: Option<usize>) -> bool {
    match buf.first().copied() {
        Some(REPORT_ID_SHORT) => buf.len() == SHORT_LEN as usize,
        Some(REPORT_ID_LONG) => buf.len() == LONG_LEN,
        Some(REPORT_ID_VERY_LONG) => buf.len() == very_long_len.unwrap_or(VERY_LONG_LEN),
        _ => false,
    }
}

#[cfg(test)]
fn valid_report_shape(buf: &[u8]) -> bool {
    valid_report_shape_for(buf, None)
}

fn logical_report_for<'a>(t: &dyn Transport, buf: &'a [u8], very_long_len: Option<usize>) -> Option<&'a [u8]> {
    if valid_report_shape_for(buf, very_long_len) {
        return Some(buf);
    }
    let max_len = t.input_report_max_len();
    let padded_container = t.padded_input_reports()
        && (matches!(buf.len(), LONG_LEN | VERY_LONG_LEN)
            || ((LONG_LEN..=MAX_HIDPP_RX_LEN).contains(&max_len) && buf.len() == max_len));
    if padded_container {
        match buf.first().copied() {
            Some(REPORT_ID_SHORT) if buf.len() >= SHORT_LEN as usize => Some(&buf[..SHORT_LEN as usize]),
            Some(REPORT_ID_LONG) if buf.len() >= LONG_LEN => Some(&buf[..LONG_LEN]),
            Some(REPORT_ID_VERY_LONG) => very_long_len.filter(|&vl| buf.len() >= vl).map(|vl| &buf[..vl]),
            _ => None,
        }
    } else {
        None
    }
}

/// A Bluetooth-direct device may answer on index 0x00 instead of the 0xFF it was addressed on
/// (Solaar `base.py` @e7304c4c accepts `devnumber ^ 0xFF`).
fn is_our_device(want: u8, got: u8) -> bool {
    got == want || (want == DEVICE_INDEX && got == DEVICE_INDEX ^ 0xFF)
}

/// The `(marker, code)` of an error report for OUR request to `(feature_idx, fn_id)`.
fn error_for_len(buf: &[u8], index: u8, feature_idx: u8, fn_id: u8, very_long_len: Option<usize>) -> Option<(u8, u8)> {
    (valid_report_shape_for(buf, very_long_len)
        && is_our_device(index, buf[1])
        && (buf[2] == ERR_HIDPP10 || buf[2] == ERR_HIDPP20)
        && buf[3] == feature_idx
        && buf[4] == func_swid(fn_id))
    .then(|| (buf[2], buf[5]))
}

#[cfg(test)]
fn error_for(buf: &[u8], index: u8, feature_idx: u8, fn_id: u8) -> Option<(u8, u8)> {
    error_for_len(buf, index, feature_idx, fn_id, None)
}

/// Does `buf` echo a normal reply to `(feature_idx, fn_id)` for us?
fn matches_reply_len(buf: &[u8], index: u8, feature_idx: u8, fn_id: u8, very_long_len: Option<usize>) -> bool {
    valid_report_shape_for(buf, very_long_len)
        && is_our_device(index, buf[1])
        && buf[2] == feature_idx
        && buf[3] == func_swid(fn_id)
}

#[cfg(test)]
fn matches_reply(buf: &[u8], index: u8, feature_idx: u8, fn_id: u8) -> bool {
    matches_reply_len(buf, index, feature_idx, fn_id, None)
}

enum Answer {
    Reply([u8; LONG_LEN]),
    Error { marker: u8, code: u8 },
    Silent,
}

/// Wait for the answer to `(feature_idx, fn_id)`, skipping notifications and other clients'
/// traffic until [`REPLY_DEADLINE`], or until the device has been silent for
/// [`MAX_SILENT_WINDOWS`] read windows.
fn await_reply(t: &dyn Transport, index: u8, feature_idx: u8, fn_id: u8) -> Answer {
    let deadline = std::time::Instant::now() + REPLY_DEADLINE;
    let max_len = t.input_report_max_len();
    let rx_len = max_len.clamp(VERY_LONG_LEN, MAX_HIDPP_RX_LEN);
    let very_long_len = t
        .input_report_len(REPORT_ID_VERY_LONG)
        .filter(|&l| (LONG_LEN..=MAX_HIDPP_RX_LEN).contains(&l))
        .or_else(|| (max_len > LONG_LEN && max_len <= MAX_HIDPP_RX_LEN).then_some(max_len));
    let mut silent = 0;
    let mut raw_buf = [0u8; MAX_HIDPP_RX_LEN];
    let buf = &mut raw_buf[..rx_len];
    while silent < MAX_SILENT_WINDOWS {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let window = (left.as_millis() as u32).clamp(1, READ_WINDOW_MS);
        let n = match t.read_input(buf, window) {
            Ok(n) => n,
            Err(_) => {
                silent += 1;
                continue;
            }
        };
        if n > buf.len() {
            continue;
        }
        let Some(got) = logical_report_for(t, &buf[..n], very_long_len) else { continue; };
        if let Some((marker, code)) = error_for_len(got, index, feature_idx, fn_id, very_long_len) {
            return Answer::Error { marker, code };
        }
        if matches_reply_len(got, index, feature_idx, fn_id, very_long_len) {
            let mut reply = [0u8; LONG_LEN];
            let take = got.len().min(LONG_LEN);
            reply[..take].copy_from_slice(&got[..take]);
            return Answer::Reply(reply);
        }
    }
    Answer::Silent
}

/// The normal reply to `(feature_idx, fn_id)`, or `None` for an error or silence; the diagnostic
/// callers treat both as "feature absent / didn't answer".
fn recv_matching(t: &dyn Transport, index: u8, feature_idx: u8, fn_id: u8) -> Option<[u8; LONG_LEN]> {
    match await_reply(t, index, feature_idx, fn_id) {
        Answer::Reply(r) => Some(r),
        Answer::Error { .. } | Answer::Silent => None,
    }
}

/// Logitech webcams answer the HID++ check badly enough to lock up (Solaar `hidapi_impl.py`
/// @e7304c4c skips this PID range for that reason).
fn is_webcam_pid(pid: u16) -> bool {
    (0x0800..=0x09FF).contains(&pid)
}

/// Reshape a raw 16-byte function payload into the 80-byte arg layout the semantic decoders expect.
/// See the module doc's "semantic reply contract". Pure — unit-tested against the documented offsets.
/// Empirical Solaar / Linux `hid-logitech-hidpp.c` 13-point Li-ion discharge curve (mV → %).
const BATTERY_VOLTAGE_TABLE: [(u16, u8); 13] = [
    (4186, 100),
    (4067, 90),
    (3989, 80),
    (3922, 70),
    (3859, 60),
    (3811, 50),
    (3778, 40),
    (3751, 30),
    (3717, 20),
    (3671, 10),
    (3646, 5),
    (3579, 2),
    (3500, 0),
];

fn voltage_percent(mv: u16, flags: u8) -> u32 {
    let full = (flags & 0x80) != 0 && (flags & 0x07) == 1;
    if full || mv >= BATTERY_VOLTAGE_TABLE[0].0 {
        return 100;
    }
    let last = BATTERY_VOLTAGE_TABLE[BATTERY_VOLTAGE_TABLE.len() - 1];
    if mv <= last.0 {
        return u32::from(last.1);
    }
    for win in BATTERY_VOLTAGE_TABLE.windows(2) {
        let (v_hi, p_hi) = (u32::from(win[0].0), u32::from(win[0].1));
        let (v_lo, p_lo) = (u32::from(win[1].0), u32::from(win[1].1));
        let v = u32::from(mv);
        if (v_lo..=v_hi).contains(&v) {
            let span = (v_hi - v_lo).max(1);
            return p_lo + ((v - v_lo) * (p_hi - p_lo) + span / 2) / span;
        }
    }
    0
}

fn reshape(tag: u8, payload: &[u8]) -> [u8; 80] {
    let mut out = [0u8; 80];
    match tag {
        RESHAPE_BATTERY => {
            // 0x1000 getBatteryLevelStatus payload[0] = batteryDischargeLevel, a 0..100 PERCENTAGE
            // (cpg-docs / lekensteyn x1000; 0 = unknown). `capability::battery_percent` reads
            // args[1] as a 0..255 raw level and computes (raw*100+127)/255.
            let pct = u32::from(payload.first().copied().unwrap_or(0));
            out[1] = ((pct * 255 + 50) / 100).min(255) as u8;
        }
        RESHAPE_UNIFIED_BATTERY => {
            // 0x1004 UnifiedBattery getStatus: payload[0] = state_of_charge (1..=100, 0 = use coarse),
            // payload[1] = one-hot coarse level flag (0x08=Full ~90%, 0x04=Good ~50%, 0x02=Low ~20%, 0x01=Crit ~5%).
            let exact = payload.first().copied().unwrap_or(0);
            let pct = if (1..=100).contains(&exact) {
                u32::from(exact)
            } else {
                match payload.get(1).copied().unwrap_or(0) {
                    0x08 => 90,
                    0x04 => 50,
                    0x02 => 20,
                    0x01 => 5,
                    _ => 0,
                }
            };
            out[1] = ((pct * 255 + 50) / 100).min(255) as u8;
        }
        RESHAPE_BATTERY_VOLTAGE => {
            // 0x1001 BatteryVoltage getBatteryVoltage: payload[0..2] = big-endian mV, payload[2] = flags.
            let hi = payload.first().copied().unwrap_or(0);
            let lo = payload.get(1).copied().unwrap_or(0);
            let flags = payload.get(2).copied().unwrap_or(0);
            let mv = u16::from_be_bytes([hi, lo]);
            let pct = if (2500..=5000).contains(&mv) { voltage_percent(mv, flags) } else { 0 };
            out[1] = ((pct * 255 + 50) / 100).min(255) as u8;
        }
        RESHAPE_DPI => {
            // 0x2201 getSensorDpi payload = [sensorId, dpiHi, dpiLo, ...] (16-bit big-endian, MSB
            // first — lekensteyn x2201). `capability::dpi` reads args[1..5] as X_hi,X_lo,Y_hi,Y_lo.
            // HID++ reports ONE resolution (not per-axis), so mirror the single DPI onto X and Y.
            let hi = payload.get(1).copied().unwrap_or(0);
            let lo = payload.get(2).copied().unwrap_or(0);
            out[1] = hi;
            out[2] = lo;
            out[3] = hi;
            out[4] = lo;
        }
        RESHAPE_DPI_XY => {
            // [sensor, X hi, X lo, X default hi, lo, Y hi, Y lo, ...]; a single-axis sensor reports
            // no Y, which reads as X.
            let at = |i: usize| payload.get(i).copied().unwrap_or(0);
            let (x, y) = ([at(1), at(2)], [at(5), at(6)]);
            let y = if y == [0, 0] { x } else { y };
            out[1..5].copy_from_slice(&[x[0], x[1], y[0], y[1]]);
        }
        _ => {
            // RESHAPE_NONE: the raw function payload, left-aligned (args[0..]).
            let n = payload.len().min(80);
            out[..n].copy_from_slice(&payload[..n]);
        }
    }
    out
}

/// Both axes of a reshaped DPI reply (`out[1..5]`) are real readings.
fn dpi_plausible(out: &[u8; 80]) -> bool {
    let axis = |hi: u8, lo: u8| u16::from_be_bytes([hi, lo]);
    // the X axis alone: a device without a separate Y may leave it blank
    !matches!(axis(out[1], out[2]), 0 | 0xFFFF)
}

/// The Logitech HID++ 2.0 family. A ZST, like [`crate::dialect::RazerDialect`].
pub struct HidppDialect;

impl Dialect for HidppDialect {
    fn id(&self) -> &'static str {
        "hidpp"
    }

    /// Claims a Logitech pipe that can actually COMPLETE a HID++ round-trip on this handle: a
    /// COHERENT bidirectional HID++ shape on a DIRECT-attached device. Both halves are required
    /// because [`HidppDialect::probe`]/[`HidppDialect::exec`] always `write_output` a request THEN
    /// `read_input` the reply (see the claiming-contract module doc) — a pipe advertising only ONE
    /// direction can never complete that flow, so it is NOT claimed (it lands on the `interested()`
    /// ledger instead):
    ///   * output side — a LONG HID++ request report of [`LONG_LEN`] (20) bytes. This dialect only
    ///     emits LONG reports; a SHORT-only output pipe is recognized but stays unclaimed.
    ///   * input side — a standard SHORT or LONG maximum. Larger collections require a larger
    ///     read buffer and extended-report handling before they can be claimed.
    ///
    /// Byte-length convention (stated so the next reader doesn't re-derive it): `output_len`/
    /// `input_len` are `HIDP_CAPS` `OutputReportByteLength`/`InputReportByteLength`, which INCLUDE the
    /// leading report-id byte. So `SHORT_LEN` 7 / `LONG_LEN` 20 here are the FULL on-wire lengths
    /// (report id + payload: 7 = id+6, 20 = id+19), directly comparable to HID++'s SHORT/LONG message
    /// lengths — no ±1 report-id adjustment is needed on either side.
    ///
    /// Receivers are excluded ([`RECEIVER_PIDS`]): they answer on HID++ 1.0 registers / pairing slots
    /// `1..=6`, not the corded [`DEVICE_INDEX`] `0xFF` this dialect addresses — see the `DEVICE_INDEX` note.
    fn claims(&self, info: &HidDeviceInfo) -> bool {
        let output_supports_long_requests = info.output_len == LONG_LEN as u16
            || (VERY_LONG_LEN as u16..=MAX_HIDPP_RX_LEN as u16).contains(&info.output_len);
        let output_reports_ok = info.output_reports.is_empty()
            || info.output_reports.get(&REPORT_ID_LONG).copied().is_some_and(|len| {
                len >= LONG_LEN as u16 && (len == LONG_LEN as u16 || len == info.output_len)
            });
        let input_carries_reply = if !info.input_reports.is_empty() {
            let short_ok = info.input_reports.get(&REPORT_ID_SHORT).copied().is_some_and(|l| l >= SHORT_LEN);
            let long_ok = info.input_reports.get(&REPORT_ID_LONG).copied().is_some_and(|l| l >= LONG_LEN as u16);
            let vl_ok = info.input_reports.get(&REPORT_ID_VERY_LONG).copied().is_some_and(|l| {
                (LONG_LEN as u16..=MAX_HIDPP_RX_LEN as u16).contains(&l)
            });
            short_ok || long_ok || vl_ok
        } else {
            info.input_len == SHORT_LEN
                || info.input_len == LONG_LEN as u16
                || (VERY_LONG_LEN as u16..=MAX_HIDPP_RX_LEN as u16).contains(&info.input_len)
        };
        info.vid == HIDPP_VID
            && !is_webcam_pid(info.pid)
            && output_supports_long_requests
            && output_reports_ok
            && input_carries_reply
    }

    /// HID++ control matching is the report-SHAPE claim, NOT the feature-report triple. `claims`
    /// carries the VID + 7/20-byte output/input test (the def's `feature_report_len` is meaningless
    /// here — HID++ never uses feature reports); the stored `usage_page`/`usage` pair then
    /// disambiguates WHICH claimable collection is the control pipe. A Logitech UNIFYING/BOLT
    /// receiver enumerates several HID++-shaped collections under one VID (the HID++ control
    /// collection plus keyboard/mouse consumer collections) — exactly why usage still participates:
    /// without it every one of those pipes would match the def.
    fn matches_control(&self, def: &crate::registry::DeviceDef, info: &HidDeviceInfo) -> bool {
        self.claims(info)
            && info.usage_page == def.control_interface.usage_page
            && info.usage == def.control_interface.usage
    }

    /// Widen to the whole Logitech VENDOR (like razer does for its audio sidecars): any 0x046D pipe
    /// is Logitech hardware even when its report shape isn't HID++, so a non-HID++ Logitech pipe
    /// lands on the unclaimed ledger instead of vanishing.
    fn interested(&self, info: &HidDeviceInfo) -> bool {
        info.vid == HIDPP_VID
    }

    /// Probe a live HID++ 2.0 pipe → a synthesized [`crate::synth::Synthesis`]. Read-only: ping
    /// IRoot.getProtocolVersion (require >= 2.0, same gate as [`probe_report`]), then enumerate the
    /// two features we know how to reshape (battery 0x1000, DPI 0x2201) and emit ONE getter command
    /// per feature that answered — with its reshape tag baked into `args[0]`. `None` when the pipe
    /// never returns a valid 2.0 ping (not a HID++ 2.0 pipe of ours).
    ///
    /// **Read-only by design — no setters.** A HID++ *set* (setSensorDpi, etc.) is a spec-implemented
    /// WRITE with no board to verify against; emitting one would put unproven bytes on the wire, the
    /// exact "no unproven bytes" rule this codebase graduated into types. Getters risk nothing (a read
    /// of a feature the device advertised), so adoption ships the reads and leaves writes for the
    /// wave that has hardware. The synthesized def is honest-but-UNVERIFIED and lands as
    /// `devices/auto/hidpp-<pid>.toml` (the dialect-keyed auto path); once a round-trip is confirmed
    /// the experimental marking lifts.
    fn probe(
        &self,
        t: &dyn Transport,
        ctx: &crate::synth::SynthCtx,
    ) -> Option<crate::synth::Synthesis> {
        use crate::registry::{CommandSpec, ControlInterface, DefOrigin, DeviceDef, Mode};
        use crate::synth::{Heuristic, Synthesis};
        use std::collections::BTreeMap;
        use std::time::Instant;

        // Ping IRoot.getProtocolVersion and TIME the round-trip. The ping is the one latency figure a
        // HID++ probe can honestly measure; unlike razer it does NOT feed `stream_wait_us` (there is
        // no streamed-lighting write to pace here — see `exec_fast`), so it only rides the emitted
        // file's provenance header. Require a valid 2.0 echo: a non-answering / 1.0 pipe is not ours.
        let start = Instant::now();
        let (index, _major, _minor) = find_device(t, is_receiver_pid(ctx.pid))?;
        let roundtrip_ms = start.elapsed().as_millis() as u64;

        // Enumerate features via the shared probe/diagnostic selection order (0x1004 -> 0x1000 ->
        // 0x1001 for battery, 0x2202 -> 0x2201 for DPI).
        let battery = select_battery_feature(t, index);
        let dpi = select_dpi_feature(t, index);
        // A receiver's USB product string names the receiver; the device names itself.
        let name = device_name(t, index).unwrap_or_else(|| hidpp_name(&ctx.product, ctx.pid));

        // One getter command per answered feature. `class` = the resolved feature INDEX (razer's
        // class slot), `id` = the function id, `size` = 0 (INERT: HID++ framing is fixed-shape, exec
        // ignores it), `args[0]` = the dialect-private reshape TAG (stripped before the wire, applied
        // to the reply). NO setters — writes without hardware to verify would break the no-unproven-
        // bytes rule (see the method doc); the reads are all this wave synthesizes.
        let mut commands: BTreeMap<String, CommandSpec> = BTreeMap::new();
        if let Some((idx, func, tag)) = battery {
            commands.insert(
                "battery_level".into(),
                CommandSpec { class: idx, id: func, size: 0, args: vec![tag], transaction_id: None },
            );
        }
        if let Some((idx, func, args)) = dpi {
            commands.insert("dpi".into(), CommandSpec { class: idx, id: func, size: 0, args, transaction_id: None });
        }
        // The evidence set the mint seam records: exactly the getters that answered (== the command
        // map keys, since we only inserted answered features). `from_probe` debug-asserts the subset.
        let answered: Vec<String> = commands.keys().cloned().collect();

        let def = DeviceDef {
            name,
            codename: format!("auto-{:04x}", ctx.pid),
            dialect: "hidpp".into(),
            // Synthesized ⇒ Auto by construction (lands in devices/auto/, a reload re-stamps Auto).
            origin: DefOrigin::Auto,
            vendor_id: HIDPP_VID,
            // HID++ has no transaction ids; this slot carries the device index ([`address_of`]).
            transaction_id: if index == DEVICE_INDEX { 0 } else { index },
            // No streamed-lighting path in this dialect ⇒ nothing to pace.
            stream_wait_us: 0,
            modes: vec![Mode { name: "default".into(), product_id: ctx.pid }],
            event_alias_pids: Vec::new(),
            control_interface: ControlInterface {
                usage_page: ctx.usage_page,
                usage: ctx.usage,
                // Stored from the enumerated pipe for completeness, but HID++ MATCHING rides
                // `claims()` (VID + 20-byte LONG output shape), NOT the feature-report length —
                // HID++ uses output/input reports, so this length is informational here.
                feature_report_len: ctx.feature_len,
                interface: None,
            },
            commands,
            // Colour lighting, read from its features: per-key (0x8081) or zones (0x8070).
            lighting: probe_lighting(t, index),
            side_plates: None,
            side_plate_binds: std::collections::BTreeMap::new(),
            fn_binds: std::collections::BTreeMap::new(),
            // No push-report vocabulary probed this wave — an auto HID++ def carries none.
            events: None,
            buttons: Vec::new(),
            custody: None,
            lit_by_lamparray: false,
        };

        // Mint through the cross-dialect seam: tx/dims/stream_wait are all Heuristic/None (HID++ has
        // no era inference and no lighting), serial is empty (no serial getter probed), and the ping
        // round-trip is the measured figure. `from_probe` mints the Proven from `answered`.
        Some(Synthesis::from_probe(
            def,
            answered,
            Heuristic(0),
            None,
            Heuristic(0),
            String::new(),
            Some(roundtrip_ms),
        ))
    }

    /// One framed request → 80-byte reshaped reply. Spec interpretation: `spec_class` = feature
    /// INDEX, `spec_id` = function id, `args[0]` = reshape tag, `args[1..]` = wire fn params. The
    /// razer `transaction_id`/`size` fields are INERT here (HID++ framing is fixed-shape) — ignored.
    fn exec(
        &self,
        t: &dyn Transport,
        transaction_id: u8,
        spec_class: u8,
        spec_id: u8,
        size: u8,
        args: &[u8],
    ) -> Result<[u8; 80]> {
        let _ = size; // razer vocabulary; no meaning in HID++
        let index = address_of(transaction_id);

        // Hold the pipe's wire lock for the WHOLE conversation (write → read/drain): pair-atomicity
        // is the unit; between conversations other actors may interleave freely.
        let wire = t.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());

        let feature_idx = spec_class;
        let fn_id = spec_id;
        let reshape_tag = args.first().copied().unwrap_or(RESHAPE_NONE);
        let params = args.get(1..).unwrap_or(&[]); // strip the dialect-private tag byte

        let req = build_long(index, feature_idx, fn_id, params);
        t.write_output(&req)?;

        match await_reply(t, index, feature_idx, fn_id) {
            Answer::Reply(got) => {
                // 0x1000 reports level 0 for "unknown" (cpg-docs x1000), which is not an empty battery.
                // A level above 100 is not a percentage; clamping it would invent a reading.
                if reshape_tag == RESHAPE_BATTERY && (got[4] == 0 || got[4] > 100 || got[6] > 4) {
                    bail!("HID++ battery level unknown for feature {feature_idx:#06x}");
                }
                if reshape_tag == RESHAPE_UNIFIED_BATTERY {
                    let valid_coarse = matches!(got[5], 0x01 | 0x02 | 0x04 | 0x08);
                    if got[6] > 3 || got[4] > 100 || (got[4] == 0 && !valid_coarse) {
                        bail!("HID++ unified battery status unknown for feature {feature_idx:#06x}");
                    }
                }
                if reshape_tag == RESHAPE_BATTERY_VOLTAGE {
                    let mv = u16::from_be_bytes([got[4], got[5]]);
                    let flags = got[6];
                    let full = (flags & 0x80) != 0 && (flags & 0x07) == 1;
                    let charging_error = (flags & 0x80) != 0 && (flags & 0x07) == 7;
                    let critical = (flags & 0x08) != 0;
                    if charging_error {
                        bail!("HID++ battery charging error flags {flags:#04x} for feature {feature_idx:#06x}");
                    }
                    if !((2500..=4500).contains(&mv)
                        || (mv > 0 && ((full && mv >= 3000) || (critical && mv >= 2500))))
                    {
                        bail!("HID++ battery voltage {mv} mV out of range for feature {feature_idx:#06x}");
                    }
                }
                let out = reshape(reshape_tag, &got[4..]);
                // 0 is an echoing or empty reply and 0xFFFF the "no value" sentinel; neither is a DPI.
                if matches!(reshape_tag, RESHAPE_DPI | RESHAPE_DPI_XY) && !dpi_plausible(&out) {
                    bail!("HID++ DPI unknown for feature {feature_idx:#06x}");
                }
                Ok(out)
            }
            Answer::Error { marker, code } => bail!(
                "HID++ error {code:#04x} ({}) for feature {feature_idx:#06x} fn {fn_id:#x}",
                err_name(marker, code)
            ),
            // Typed, as the other families' silence is, so "asleep" handling (kept DPI intent,
            // synthesis retry, row notes) applies to a Logitech device too.
            Answer::Silent => Err(crate::dialect::NoReply { class: feature_idx, id: fn_id }.into()),
        }
    }

    /// Fire-and-forget streamed write. HID++ has no streamed-lighting path in wave 3 (probe
    /// synthesizes none), so this is minimal-but-honest: build the same long report `exec` would and
    /// write it once, no reply drain. `args[0]` is the reshape tag (setters use `RESHAPE_NONE`),
    /// stripped for wire-parameter parity with `exec`. `transaction_id`/`size` inert.
    fn exec_fast(
        &self,
        t: &dyn Transport,
        transaction_id: u8,
        class: u8,
        id: u8,
        size: u8,
        args: &[u8],
        stream_wait_us: u64,
    ) -> crate::dialect::Sent {
        let _ = size;
        let params = args.get(1..).unwrap_or(&[]);
        let req = build_long(address_of(transaction_id), class, id, params);
        let sent = t.write_output(&req).is_ok();
        if stream_wait_us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(stream_wait_us));
        }
        if sent { crate::dialect::Sent::Unconfirmed } else { crate::dialect::Sent::Lost }
    }

    // NB: `release_custody` is INTENTIONALLY NOT overridden — the trait's default no-op is the
    // correct release for HID++. Custody ("driver mode is a lease; firmware owns the rest state") is
    // a RAZER-FAMILY contract; a HID++ device is never in our custody (no device-mode concept), so
    // there is nothing to hand back. Framing razer's 0x00/0x04 mode write here would put a validly-
    // shaped HID++ message with garbage meaning on the wire — exactly what the per-family hook exists
    // to prevent.
}

/// What [`probe_report`] learned about a live HID++ pipe — the read-only diagnostic that stands in
/// for full adoption this wave. Describes what WOULD be synthesized (protocol version + the feature
/// indices found) without minting a `Synthesis`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidppProbe {
    pub protocol_major: u8,
    pub protocol_minor: u8,
    /// Resolved feature INDEX for 0x1000 `BatteryLevelStatus`, when the device reports it.
    pub battery_feature: Option<u8>,
    /// Resolved feature INDEX for 0x2201 `AdjustableDPI`, when the device reports it.
    pub dpi_feature: Option<u8>,
}

/// Diagnostic probe of a live HID++ pipe: ping IRoot.getProtocolVersion (require >= 2.0), then
/// `IRoot.getFeature()` for battery (0x1000) and DPI (0x2201). Read-only — getters only, never a
/// blind write into an unknown framing. `None` if the pipe never answered a valid 2.0 ping (so it
/// is not a HID++ 2.0 pipe of ours). [`HidppDialect::probe`] now builds on this exact wire path to
/// synthesize a real def; this stays as the standalone READ-ONLY diagnostic (protocol + feature
/// indices, no def minted) that someone-with-hardware runs to confirm the spec against their device.
fn select_battery_feature(t: &dyn Transport, index: u8) -> Option<(u8, u8, u8)> {
    get_feature_index(t, index, FEATURE_UNIFIED_BATTERY)
        .map(|idx| (idx, FN_UNIFIED_GET_STATUS, RESHAPE_UNIFIED_BATTERY))
        .or_else(|| {
            get_feature_index(t, index, FEATURE_BATTERY)
                .map(|idx| (idx, FN_GET_BATTERY_STATUS, RESHAPE_BATTERY))
        })
        .or_else(|| {
            get_feature_index(t, index, FEATURE_BATTERY_VOLTAGE)
                .map(|idx| (idx, FN_VOLTAGE_GET_STATUS, RESHAPE_BATTERY_VOLTAGE))
        })
}

fn select_dpi_feature(t: &dyn Transport, index: u8) -> Option<(u8, u8, Vec<u8>)> {
    get_feature_index(t, index, FEATURE_EXTENDED_DPI)
        .map(|idx| (idx, FN_EXTENDED_GET_SENSOR_DPI, vec![RESHAPE_DPI_XY, 0x00]))
        .or_else(|| {
            get_feature_index(t, index, FEATURE_ADJUSTABLE_DPI)
                .map(|idx| (idx, FN_GET_SENSOR_DPI, vec![RESHAPE_DPI]))
        })
}

pub fn probe_report(t: &dyn Transport) -> Option<HidppProbe> {
    let (index, major, minor) = find_device(t, false).or_else(|| find_device(t, true))?;
    Some(HidppProbe {
        protocol_major: major,
        protocol_minor: minor,
        battery_feature: select_battery_feature(t, index).map(|(idx, _, _)| idx),
        dpi_feature: select_dpi_feature(t, index).map(|(idx, _, _)| idx),
    })
}

/// getProtocolVersion at `index`: params [0x00, 0x00, pingData], the documented HID++ 1.0/2.0
/// disambiguation. `Some((major, minor))` for a 2.0 device that echoed the ping.
fn ping(t: &dyn Transport, index: u8) -> Option<(u8, u8)> {
    let req = build_long(index, IROOT_FEATURE, IROOT_FN_GET_PROTOCOL, &[0x00, 0x00, PING_TOKEN]);
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());
    t.write_output(&req).ok()?;
    let reply = recv_matching(t, index, IROOT_FEATURE, IROOT_FN_GET_PROTOCOL)?;
    let (major, minor, echo) = (reply[4], reply[5], reply[6]);
    (echo == PING_TOKEN && major >= 0x02).then_some((major, minor))
}

/// The device a pipe reaches: the direct device at 0xFF, or a receiver's first pairing slot whose
/// device answers. `(index, major, minor)`.
fn find_device(t: &dyn Transport, receiver: bool) -> Option<(u8, u8, u8)> {
    if receiver {
        PAIRING_SLOTS.into_iter().find_map(|slot| ping(t, slot).map(|(a, b)| (slot, a, b)))
    } else {
        ping(t, DEVICE_INDEX).map(|(a, b)| (DEVICE_INDEX, a, b))
    }
}

/// The device's own name through DeviceName (0x0005): fn0 gives its length, fn1 a fragment from an
/// offset (Solaar `hidpp20.py` L1851-L1870 @e7304c4c). Control bytes are dropped, as for USB names.
fn device_name(t: &dyn Transport, index: u8) -> Option<String> {
    let feature = get_feature_index(t, index, FEATURE_DEVICE_NAME)?;
    let ask = |fn_id: u8, params: &[u8]| {
        let wire = t.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        t.write_output(&build_long(index, feature, fn_id, params)).ok()?;
        recv_matching(t, index, feature, fn_id)
    };
    let len = usize::from(ask(FN_NAME_COUNT, &[])?[4]).min(64);
    let mut name = Vec::with_capacity(len);
    while name.len() < len {
        let part = ask(FN_NAME_FRAGMENT, &[name.len() as u8])?;
        let take = (len - name.len()).min(LONG_LEN - 4);
        name.extend_from_slice(&part[4..4 + take]);
    }
    let name: String = String::from_utf8_lossy(&name).chars().filter(|c| !c.is_control()).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// IRoot.getFeature(featureId) → feature INDEX, or `None` when the device lacks it (index 0 is
/// reserved for `IRoot` itself, so 0 means "not present"). featureId is sent big-endian (MSB first).
fn get_feature_index(t: &dyn Transport, index: u8, feature_id: u16) -> Option<u8> {
    let params = [(feature_id >> 8) as u8, feature_id as u8];
    let req = build_long(index, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &params);

    // ONE request/reply conversation under the pipe's wire lock (per-pair, like every probe site).
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());

    t.write_output(&req).ok()?;
    let reply = recv_matching(t, index, IROOT_FEATURE, IROOT_FN_GET_FEATURE)?;
    let idx = reply[4]; // payload[0] = featureIndex
    if idx == 0 {
        None
    } else {
        Some(idx)
    }
}

/// The synthesized def's honest name, from the USB product string with a pid fallback. synth's
/// `comment_safe`/`toml_escape` are private to that module, so replicate the ONE rule the emitted-
/// file round-trip needs: collapse ASCII control bytes to spaces (a USB product string is
/// attacker-adjacent junk; a raw control byte in `name = "…"` would corrupt the TOML). Quotes and
/// backslashes are left for synth's `toml_escape` to escape at emit time (they round-trip losslessly),
/// so the in-memory name here equals what a reload of the emitted file yields.
fn hidpp_name(product: &str, pid: u16) -> String {
    let trimmed = product.trim();
    if trimmed.is_empty() {
        format!("Logitech device {pid:04x}")
    } else {
        trimmed
            .chars()
            .map(|c| if (c as u32) < 0x20 || c == '\u{7F}' { ' ' } else { c })
            .collect()
    }
}

// ── lighting ─────────────────────────────────────────────────────────────────────────────────────
// Layouts from libratbag `src/hidpp20.c` @8235b5bb, Solaar `lib/logitech_receiver/hidpp20.py`,
// `settings_templates.py` and `rgb_power.py` @e7304c4c, and OpenRGB's `LogitechHIDPP20Controller`
// @5bcfa9ae. Only the writes those sources agree on are sent: per-key frames (0x8081) under 0x8071
// software control, and a zone's fixed colour (0x8070) with the persist byte 0, which keeps it out
// of flash. 0x8071's own effect write is never sent: the sources disagree on its persist byte.

pub const FEATURE_COLOR_LED_EFFECTS: u16 = 0x8070;
pub const FEATURE_RGB_EFFECTS: u16 = 0x8071;
pub const FEATURE_PER_KEY_LIGHTING_V2: u16 = 0x8081;
pub const FEATURE_ONBOARD_PROFILES: u16 = 0x8100;

const FN_8070_GET_INFO: u8 = 0x0;
const FN_8070_GET_ZONE_INFO: u8 = 0x1;
const FN_8070_GET_EFFECT_INFO: u8 = 0x2;
const FN_8070_SET_ZONE_EFFECT: u8 = 0x3;
const FN_8070_SET_SW_CONTROL: u8 = 0x8;
const FN_8070_GET_ZONE_EFFECT: u8 = 0xE;
const FN_8071_SW_CONTROL: u8 = 0x5;
const FN_8081_GET_INFO: u8 = 0x0;
const FN_8081_SET_INDIVIDUAL: u8 = 0x1;
const FN_8081_FRAME_END: u8 = 0x7;
const FN_8100_SET_MODE: u8 = 0x1;
const FN_8100_GET_MODE: u8 = 0x2;

/// 0x8070 extended capabilities: getZoneEffect reads back; the device ignores hue.
const EXT_HAS_ZONE_EFFECT: u16 = 0x0001;
const EXT_MONOCHROME_ONLY: u16 = 0x0008;
const EFFECT_FIXED: u16 = 0x0001;
/// Fixed colour's ramp byte: 2 = change at once, with no fade between frames.
const FIXED_NO_RAMP: u8 = 0x02;
const ONBOARD_MODE: u8 = 0x01;
const HOST_MODE: u8 = 0x02;
/// 0x8071 software control: set, mode 3 (the host owns the LEDs), flags effect (bit 0) and NV
/// config (bit 2); Solaar's documented call and OpenRGB's steady state. Released as mode 0.
const SW_CONTROL_TAKE: [u8; 3] = [0x01, 0x03, 0x05];
const SW_CONTROL_GIVE: [u8; 3] = [0x01, 0x00, 0x00];
/// 0x8081 key ids: the bitmap's three pages of 14 bytes, ids above 254 unaddressable.
const PERKEY_PAGES: u8 = 3;
const PERKEY_PAGE_BYTES: usize = 14;
const KEYS_PER_REPORT: usize = 4;
/// A key id is its HID Keyboard usage minus 3; G1-G5 and the logo sit outside that range.
const KEY_ID_USAGE_OFFSET: u16 = 3;
const KEY_ID_G1: u16 = 180;
/// Left Control to Right GUI (usages 0xE0-0xE7) take ids 104-111 (Solaar `special_keys.py`
/// L1425-L1545).
const KEY_ID_MODIFIERS: std::ops::RangeInclusive<u16> = 104..=111;
const USAGE_LEFT_CONTROL: u16 = 0xE0;
const KEY_ID_LOGO: u16 = 210;
/// frameEnd answers Busy while the firmware is still taking keys; it is retried, not failed.
const BUSY: u8 = 0x08;
const FRAME_END_TRIES: u32 = 8;
const FRAME_END_BACKOFF: std::time::Duration = std::time::Duration::from_millis(10);
/// The row a per-key id with no keyboard cell takes in the LED map: it shows the frame's mean.
pub const NO_CELL: u16 = 255;

/// One request and its answer: `Ok(reply)`, `Err(Some(code))` for a HID++ error, `Err(None)` silent.
fn call(t: &dyn Transport, index: u8, feature: u8, fn_id: u8, params: &[u8]) -> std::result::Result<[u8; LONG_LEN], Option<u8>> {
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());
    t.write_output(&build_long(index, feature, fn_id, params)).map_err(|_| None)?;
    match await_reply(t, index, feature, fn_id) {
        Answer::Reply(r) => Ok(r),
        Answer::Error { code, .. } => Err(Some(code)),
        Answer::Silent => Err(None),
    }
}

fn be16(hi: u8, lo: u8) -> u16 {
    u16::from_be_bytes([hi, lo])
}

/// The per-key ids a 0x8081 device lights, from its getInfo bitmap.
fn perkey_ids(t: &dyn Transport, index: u8, feature: u8) -> Vec<u16> {
    let mut ids = Vec::new();
    for page in 0..PERKEY_PAGES {
        let Ok(r) = call(t, index, feature, FN_8081_GET_INFO, &[0x00, page, 0x00]) else { break };
        for (byte, bits) in r[6..6 + PERKEY_PAGE_BYTES].iter().enumerate() {
            for bit in 0..8 {
                let id = u16::from(page) * 112 + (byte * 8 + bit) as u16;
                if bits & (1 << bit) != 0 && (1..=254).contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// The keyboard cell a 0x8081 key id lights.
fn key_id_cell(id: u16) -> Option<(u8, u8)> {
    let name = match id {
        KEY_ID_LOGO => "LOGO",
        g if (KEY_ID_G1..KEY_ID_G1 + 5).contains(&g) => ["M1", "M2", "M3", "M4", "M5"][usize::from(g - KEY_ID_G1)],
        m if KEY_ID_MODIFIERS.contains(&m) => crate::lighting::hid_usage_key(USAGE_LEFT_CONTROL + m - KEY_ID_MODIFIERS.start())?,
        _ => crate::lighting::hid_usage_key(id + KEY_ID_USAGE_OFFSET)?,
    };
    crate::lighting::razer_key_cell(name)
}

/// Each 0x8070 zone's index of the fixed-colour effect, or `None` for a zone without one.
/// Each 0x8070 zone's effect ids, by index, and the device's extended capabilities.
fn zone_effects(t: &dyn Transport, index: u8, feature: u8) -> Option<(Vec<Vec<u16>>, u16)> {
    const MAX_8070_ZONES: u8 = 64;
    const MAX_8070_EFFECTS_PER_ZONE: u8 = 64;
    let info = call(t, index, feature, FN_8070_GET_INFO, &[]).ok()?;
    let zones = info[4].min(MAX_8070_ZONES);
    let ext = be16(info[7], info[8]);
    let mut effects = Vec::with_capacity(usize::from(zones));
    for zone in 0..zones {
        let count = call(t, index, feature, FN_8070_GET_ZONE_INFO, &[zone])
            .map_or(0, |r| r[7])
            .min(MAX_8070_EFFECTS_PER_ZONE);
        let ids = (0..count)
            .map_while(|i| call(t, index, feature, FN_8070_GET_EFFECT_INFO, &[zone, i]).ok().map(|r| be16(r[6], r[7])))
            .collect();
        effects.push(ids);
    }
    Some((effects, ext))
}

/// The index of the fixed-colour effect in a zone's effect list.
fn fixed_index(ids: &[u16]) -> Option<u8> {
    ids.iter().position(|&id| id == EFFECT_FIXED).map(|i| i as u8)
}

/// What a HID++ device's lighting is, read-only: per-key on the keyboard grid (or one cell per key
/// for a device whose keys aren't keyboard keys), or one cell per colour zone. `None` without a
/// colour lighting feature neuron drives.
pub(crate) fn probe_lighting(t: &dyn Transport, index: u8) -> Option<crate::lighting::LightingDef> {
    use crate::lighting::{LightingDef, Protocol};
    let blank = |rows: u8, cols: u8, leds: Vec<[u16; 3]>| LightingDef {
        protocol: Protocol::Hidpp,
        rows,
        cols,
        varstore: 0,
        led_id: 0,
        effects: std::collections::BTreeMap::new(),
        custom_id: 0,
        effect: crate::registry::CommandSpec::default(),
        custom_frame: None,
        brightness: None,
        framing: crate::lighting::Framing::default(),
        display_args: None,
        channel: None,
        leds,
    };
    if let (Some(keys), Some(_)) = (
        get_feature_index(t, index, FEATURE_PER_KEY_LIGHTING_V2),
        get_feature_index(t, index, FEATURE_RGB_EFFECTS),
    ) {
        let ids = perkey_ids(t, index, keys);
        if !ids.is_empty() {
            let cells: Vec<Option<(u8, u8)>> = ids.iter().map(|&id| key_id_cell(id)).collect();
            if cells.iter().any(Option::is_some) {
                let leds = ids
                    .iter()
                    .zip(&cells)
                    .map(|(&id, c)| c.map_or([id, NO_CELL, 0], |(r, col)| [id, u16::from(r), u16::from(col)]))
                    .collect();
                return Some(blank(6, 22, leds));
            }
            let cols = ids.len().min(255) as u8;
            let leds = ids.iter().take(255).enumerate().map(|(i, &id)| [id, 0, i as u16]).collect();
            return Some(blank(1, cols, leds));
        }
    }
    let zones = get_feature_index(t, index, FEATURE_COLOR_LED_EFFECTS)?;
    let (effects, ext) = zone_effects(t, index, zones)?;
    if ext & EXT_MONOCHROME_ONLY != 0 {
        return None;
    }
    let lit: Vec<u8> = (0..effects.len() as u8).filter(|&z| fixed_index(&effects[usize::from(z)]).is_some()).collect();
    if lit.is_empty() {
        return None;
    }
    let leds = lit.iter().enumerate().map(|(i, &z)| [u16::from(z), 0, i as u16]).collect();
    Some(blank(1, lit.len() as u8, leds))
}

/// How neuron holds a HID++ device's lighting.
enum Held {
    PerKey { keys: u8, rgb: u8 },
    /// Each zone's effect ids by index, and the effect each zone showed at take (`[index, 10
    /// parameter bytes]`), where reading it back names the effect without doubt.
    Zones { feature: u8, effects: Vec<Vec<u16>>, readback: bool, before: Vec<Option<[u8; 11]>> },
}

/// Neuron's hold on a HID++ device's lighting: the features it paints through, the colours it last
/// sent, and the onboard mode to put back.
pub(crate) struct ColourLink {
    index: u8,
    held: Held,
    /// Direct 1-cycle cache for key/zone IDs `0..=255` (eliminates SipHash per LED per frame).
    sent: [Option<crate::lighting::Rgb>; 256],
    /// Reusable per-frame delta scratch buffer (zero heap allocation after first frame).
    changed_scratch: Vec<(u16, crate::lighting::Rgb)>,
    onboard: Option<(u8, u8)>,
    verified: bool,
    /// The first frame after a claim goes out twice: a device may drop it while it leaves onboard
    /// mode (Solaar `settings_templates.py` L4092-L4096).
    replayed: bool,
}

/// The effect a zone shows now, as `[index, 10 parameter bytes]`, when the device reads it back and
/// the byte it answers is the same whether it means an index or an id.
fn zone_now(t: &dyn Transport, index: u8, feature: u8, zone: u8, ids: &[u16]) -> Option<[u8; 11]> {
    let r = call(t, index, feature, FN_8070_GET_ZONE_EFFECT, &[zone]).ok()?;
    if r[4] != zone || ids.get(usize::from(r[5])) != Some(&u16::from(r[5])) {
        return None;
    }
    let mut out = [0u8; 11];
    out.copy_from_slice(&r[5..16]);
    Some(out)
}

fn refused(what: &str, e: Option<u8>) -> anyhow::Error {
    anyhow::anyhow!("{what} refused ({})", e.map_or("silent", |c| err_name(ERR_HIDPP20, c)))
}

/// Take the device's lighting: leave onboard mode when it is in it (the mode read first is kept to
/// put back), then take software control. No write here reaches the device's memory.
pub(crate) fn take_lighting(t: &dyn Transport, def: &crate::registry::DeviceDef) -> Result<ColourLink> {
    let index = address_of(def.transaction_id);
    // Everything that can fail before a write is asked first.
    let held = match (
        get_feature_index(t, index, FEATURE_PER_KEY_LIGHTING_V2),
        get_feature_index(t, index, FEATURE_RGB_EFFECTS),
    ) {
        (Some(keys), Some(rgb)) => Held::PerKey { keys, rgb },
        _ => {
            let feature = get_feature_index(t, index, FEATURE_COLOR_LED_EFFECTS)
                .ok_or_else(|| anyhow::anyhow!("no colour lighting feature answered"))?;
            let (effects, ext) = zone_effects(t, index, feature).ok_or_else(|| anyhow::anyhow!("zone info unanswered"))?;
            let readback = ext & EXT_HAS_ZONE_EFFECT != 0;
            let before = (0..effects.len() as u8)
                .map(|z| if readback { zone_now(t, index, feature, z, &effects[usize::from(z)]) } else { None })
                .collect();
            Held::Zones { feature, effects, readback, before }
        }
    };
    // Onboard mode gives way to the host, read back; a failure after it puts the mode back.
    let mut onboard = None;
    if let Some(f) = get_feature_index(t, index, FEATURE_ONBOARD_PROFILES) {
        let mode = call(t, index, f, FN_8100_GET_MODE, &[]).map_err(|e| refused("onboard mode read", e))?[4];
        if mode == ONBOARD_MODE {
            call(t, index, f, FN_8100_SET_MODE, &[HOST_MODE]).map_err(|e| refused("host mode", e))?;
            onboard = Some((f, mode));
            let now = call(t, index, f, FN_8100_GET_MODE, &[]).map(|r| r[4]);
            if now != Ok(HOST_MODE) {
                let _ = call(t, index, f, FN_8100_SET_MODE, &[mode]);
                anyhow::bail!("the device stayed in onboard mode");
            }
        }
    }
    let claimed = match &held {
        Held::PerKey { rgb, .. } => call(t, index, *rgb, FN_8071_SW_CONTROL, &SW_CONTROL_TAKE),
        Held::Zones { feature, .. } => call(t, index, *feature, FN_8070_SET_SW_CONTROL, &[0x01]),
    };
    if let Err(e) = claimed {
        if let Some((f, mode)) = onboard {
            let _ = call(t, index, f, FN_8100_SET_MODE, &[mode]);
        }
        return Err(refused("software control", e));
    }
    // only per-key frames are reported dropped after a claim
    let replayed = matches!(held, Held::Zones { .. });
    Ok(ColourLink { index, held, sent: [None; 256], changed_scratch: Vec::new(), onboard, verified: false, replayed })
}

impl ColourLink {
    /// Paint `(id, colour)` pairs: only those that changed since the last paint go out. Per-key
    /// frames commit with frameEnd; a zone's first colour is read back where the device can.
    pub(crate) fn paint(&mut self, t: &dyn Transport, colours: &[(u16, crate::lighting::Rgb)]) -> crate::dialect::Sent {
        use crate::dialect::Sent;
        self.changed_scratch.clear();
        for &(id, c) in colours {
            let cached = self.sent.get(usize::from(id)).copied().flatten();
            if cached != Some(c) {
                self.changed_scratch.push((id, c));
            }
        }
        if self.changed_scratch.is_empty() {
            return Sent::Taken;
        }
        let verdict = match &self.held {
            Held::PerKey { keys, .. } => {
                let keys = *keys;
                let mut verdict = Sent::Taken;
                for chunk in self.changed_scratch.chunks(KEYS_PER_REPORT) {
                    // a short report repeats its last key, so no slot reads as key 0
                    let last = chunk[chunk.len() - 1];
                    let mut params = [0u8; KEYS_PER_REPORT * 4];
                    for i in 0..KEYS_PER_REPORT {
                        let (id, c) = chunk.get(i).copied().unwrap_or(last);
                        let off = i * 4;
                        params[off] = id as u8;
                        params[off + 1] = c.r;
                        params[off + 2] = c.g;
                        params[off + 3] = c.b;
                    }
                    verdict = worst(verdict, sent_of(call(t, self.index, keys, FN_8081_SET_INDIVIDUAL, &params)));
                    if verdict == Sent::Lost {
                        break;
                    }
                }
                if verdict != Sent::Lost {
                    verdict = worst(verdict, self.frame_end(t, keys));
                }
                verdict
            }
            Held::Zones { feature, effects, readback, .. } => {
                let (feature, readback) = (*feature, *readback);
                let mut verdict = Sent::Taken;
                for &(zone, c) in &self.changed_scratch {
                    let Some(effect) = effects.get(usize::from(zone)).and_then(|ids| fixed_index(ids)) else { continue };
                    let mut params = [0u8; 13];
                    params[0] = zone as u8;
                    params[1] = effect;
                    params[2..5].copy_from_slice(&[c.r, c.g, c.b]);
                    params[5] = FIXED_NO_RAMP;
                    verdict = worst(verdict, sent_of(call(t, self.index, feature, FN_8070_SET_ZONE_EFFECT, &params)));
                    if readback && !self.verified && verdict == Sent::Taken {
                        match call(t, self.index, feature, FN_8070_GET_ZONE_EFFECT, &[zone as u8]) {
                            Ok(r) if r[4] == zone as u8 && r[6..9] == [c.r, c.g, c.b] => self.verified = true,
                            Ok(_) => verdict = Sent::Lost,
                            Err(_) => verdict = Sent::Unconfirmed,
                        }
                    }
                }
                verdict
            }
        };
        if verdict != Sent::Taken {
            self.sent.fill(None);
            return verdict;
        }
        if !self.replayed {
            self.replayed = true;
            return self.paint(t, colours);
        }
        for &(id, c) in &self.changed_scratch {
            if let Some(slot) = self.sent.get_mut(usize::from(id)) {
                *slot = Some(c);
            }
        }
        verdict
    }

    fn frame_end(&self, t: &dyn Transport, keys: u8) -> crate::dialect::Sent {
        use crate::dialect::Sent;
        for _ in 0..FRAME_END_TRIES {
            match call(t, self.index, keys, FN_8081_FRAME_END, &[0u8; 16]) {
                Ok(_) => return Sent::Taken,
                Err(Some(BUSY)) => std::thread::sleep(FRAME_END_BACKOFF),
                Err(Some(_)) => return Sent::Lost,
                Err(None) => return Sent::Unconfirmed,
            }
        }
        Sent::Unconfirmed
    }

    /// Give the lighting back: each zone's effect read at take, where it could be read without
    /// doubt; then software control and the onboard mode read at take.
    pub(crate) fn release(&self, t: &dyn Transport) {
        match &self.held {
            Held::PerKey { rgb, .. } => {
                let _ = call(t, self.index, *rgb, FN_8071_SW_CONTROL, &SW_CONTROL_GIVE);
            }
            Held::Zones { feature, before, .. } => {
                for (zone, was) in before.iter().enumerate() {
                    if let Some(was) = was {
                        let mut params = [0u8; 13];
                        params[0] = zone as u8;
                        params[1..12].copy_from_slice(was);
                        let _ = call(t, self.index, *feature, FN_8070_SET_ZONE_EFFECT, &params);
                    }
                }
                let _ = call(t, self.index, *feature, FN_8070_SET_SW_CONTROL, &[0x00]);
            }
        }
        if let Some((feature, mode)) = self.onboard {
            let _ = call(t, self.index, feature, FN_8100_SET_MODE, &[mode]);
        }
    }
}

fn sent_of(r: std::result::Result<[u8; LONG_LEN], Option<u8>>) -> crate::dialect::Sent {
    use crate::dialect::Sent;
    match r {
        Ok(_) => Sent::Taken,
        Err(Some(BUSY)) | Err(None) => Sent::Unconfirmed,
        Err(Some(_)) => Sent::Lost,
    }
}

fn worst(a: crate::dialect::Sent, b: crate::dialect::Sent) -> crate::dialect::Sent {
    use crate::dialect::Sent;
    match (a, b) {
        (Sent::Lost, _) | (_, Sent::Lost) => Sent::Lost,
        (Sent::Unconfirmed, _) | (_, Sent::Unconfirmed) => Sent::Unconfirmed,
        _ => Sent::Taken,
    }
}


// ── Universal HID++ 2.0 Dynamic Feature Discovery & Typed Capability Facets ───────────────────

/// IFeatureSet (0x0001): enumerates every HID++ 2.0 feature on a device dynamically with zero
/// hardcoded PID tables (Solaar `hidpp20.py` / Logitech cpg-docs `0x0001-IFeatureSet.rst`).
pub const FEATURE_SET: u16 = 0x0001;
pub const FEATURE_REPORT_RATE: u16 = 0x8060;
pub const FEATURE_SMARTSHIFT: u16 = 0x2110;
pub const FEATURE_SMARTSHIFT_ENHANCED: u16 = 0x2111;
pub const FEATURE_REPROG_CONTROLS_V4: u16 = 0x1B04;
pub const FEATURE_PERSISTENT_REMAP: u16 = 0x1C00;
pub const FEATURE_SUPERSTRIKE_TUNING: u16 = 0x1B0C;
pub const FEATURE_WIRELESS_STATUS: u16 = 0x1D4B;
pub const FEATURE_CHANGE_HOST: u16 = 0x1814;
pub const FEATURE_HOSTS_INFO: u16 = 0x1815;
pub const FEATURE_HIRES_WHEEL: u16 = 0x2121;

const FN_FEATURE_SET_COUNT: u8 = 0x00;
const FN_FEATURE_SET_ID: u8 = 0x01;
const FN_SET_SENSOR_DPI: u8 = 0x03; // 0x2201 setSensorDpi(sensor, dpi_hi, dpi_lo)
const FN_EXTENDED_SET_SENSOR_DPI: u8 = 0x06; // 0x2202 setSensorDpi(sensor, x_hi, x_lo, y_hi, y_lo)
const FN_REPORT_RATE_GET: u8 = 0x01; // 0x8060 getReportRate → [ms, ..]
const FN_REPORT_RATE_SET: u8 = 0x02; // 0x8060 setReportRate(ms)

/// One discovered entry in a device's dynamic HID++ 2.0 feature table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureEntry {
    pub id: u16,
    pub index: u8,
    pub flags: u8,
    pub version: u8,
}

/// Complete runtime feature table discovered via `IRoot` (0x0000) → `IFeatureSet` (0x0001).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureTable {
    pub entries: Vec<FeatureEntry>,
}

impl FeatureTable {
    #[must_use]
    pub fn entry(&self, id: u16) -> Option<&FeatureEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    #[must_use]
    pub fn index_of(&self, id: u16) -> Option<u8> {
        self.entry(id).map(|e| e.index)
    }

    #[must_use]
    pub fn supports(&self, id: u16) -> bool {
        self.index_of(id).is_some()
    }

    /// Human-readable capability summary for diagnostics and UI capability badges.
    #[must_use]
    pub fn known_summary(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        for &(id, label) in &[
            (FEATURE_UNIFIED_BATTERY, "unified-battery"),
            (FEATURE_BATTERY, "battery-level"),
            (FEATURE_BATTERY_VOLTAGE, "battery-voltage"),
            (FEATURE_EXTENDED_DPI, "extended-dpi-xy"),
            (FEATURE_ADJUSTABLE_DPI, "adjustable-dpi"),
            (FEATURE_REPORT_RATE, "report-rate"),
            (FEATURE_ONBOARD_PROFILES, "onboard-profiles"),
            (FEATURE_SMARTSHIFT_ENHANCED, "smartshift-enhanced"),
            (FEATURE_SMARTSHIFT, "smartshift"),
            (FEATURE_REPROG_CONTROLS_V4, "reprog-controls-v4"),
            (FEATURE_PERSISTENT_REMAP, "persistent-remap"),
            (FEATURE_SUPERSTRIKE_TUNING, "superstrike-actuation"),
            (FEATURE_WIRELESS_STATUS, "wireless-status"),
            (FEATURE_CHANGE_HOST, "multi-host"),
            (FEATURE_HOSTS_INFO, "hosts-info"),
            (FEATURE_HIRES_WHEEL, "hires-wheel"),
        ] {
            if self.supports(id) {
                out.push(label);
            }
        }
        out
    }
}

/// Enumerate every HID++ 2.0 feature exposed by the device at `index` using `IFeatureSet` (0x0001).
pub fn enumerate_features(t: &dyn Transport, index: u8) -> Option<FeatureTable> {
    let set_idx = get_feature_index(t, index, FEATURE_SET)?;
    let count_reply = call(t, index, set_idx, FN_FEATURE_SET_COUNT, &[]).ok()?;
    let count = count_reply[4];
    let mut entries = Vec::with_capacity(usize::from(count) + 1);
    entries.push(FeatureEntry {
        id: 0x0000,
        index: 0,
        flags: 0,
        version: 0,
    });
    let capped = count.min(0xFE); // 0xFF is reserved for HID++ 2.0 error sentinel
    let mut consecutive_timeouts = 0u8;
    for slot in 1..=capped {
        let rep = match call(t, index, set_idx, FN_FEATURE_SET_ID, &[slot]) {
            Ok(r) => {
                consecutive_timeouts = 0;
                r
            }
            Err(None) => {
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 4 {
                    break;
                }
                continue;
            }
            Err(Some(_)) => {
                consecutive_timeouts = 0;
                continue;
            }
        };
        let id = be16(rep[4], rep[5]);
        if id == 0 || entries.iter().any(|e| e.id == id) {
            continue;
        }
        entries.push(FeatureEntry {
            id,
            index: slot,
            flags: rep[6],
            version: rep[7],
        });
    }
    Some(FeatureTable { entries })
}

/// One live paired device discovered on a Logitech Unifying / Bolt / Lightspeed receiver.
#[derive(Debug, Clone)]
pub struct PairedSlot {
    pub slot: u8,
    pub major: u8,
    pub minor: u8,
    pub name: Option<String>,
    pub features: Option<FeatureTable>,
}

/// Probe all 6 pairing slots (`1..=6`) on a Logitech receiver and return every responding HID++ 2.0
/// device along with its name and dynamically enumerated feature table.
pub fn enumerate_receiver_slots(t: &dyn Transport) -> Vec<PairedSlot> {
    let mut out = Vec::new();
    for slot in PAIRING_SLOTS {
        let Some((major, minor)) = ping(t, slot) else {
            continue;
        };
        let name = device_name(t, slot);
        let features = enumerate_features(t, slot);
        out.push(PairedSlot {
            slot,
            major,
            minor,
            name,
            features,
        });
    }
    out
}

/// Typed battery reading decoupled from Razer's 0..255 reply reshaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    pub percent: u8,
    pub charging: bool,
    pub voltage_mv: Option<u16>,
}

/// Read battery natively using the highest-fidelity battery feature in `table`
/// (`UnifiedBattery` 0x1004 → `BatteryLevelStatus` 0x1000 → `BatteryVoltage` 0x1001).
pub fn read_battery(t: &dyn Transport, index: u8, table: &FeatureTable) -> Option<BatteryReading> {
    if let Some(fidx) = table.index_of(FEATURE_UNIFIED_BATTERY) {
        let rep = call(t, index, fidx, FN_UNIFIED_GET_STATUS, &[]).ok()?;
        // UnifiedBattery status (byte 6): 0=discharging, 1..=3=charging/slow/full, >=4=error
        if rep[6] > 3 {
            return None;
        }
        let pct = if (1..=100).contains(&rep[4]) {
            rep[4]
        } else if rep[4] == 0 {
            // Coarse-level fallback (Solaar UnifiedBattery: bit 3=full 90%, 2=good 50%, 1=low 20%, 0=critical 5%)
            match rep[5] {
                f if f & 0x08 != 0 => 90,
                f if f & 0x04 != 0 => 50,
                f if f & 0x02 != 0 => 20,
                f if f & 0x01 != 0 => 5,
                _ => return None,
            }
        } else {
            return None;
        };
        let charging = matches!(rep[6], 1..=3);
        return Some(BatteryReading {
            percent: pct,
            charging,
            voltage_mv: None,
        });
    }
    if let Some(fidx) = table.index_of(FEATURE_BATTERY) {
        let rep = call(t, index, fidx, FN_GET_BATTERY_STATUS, &[]).ok()?;
        if !(1..=100).contains(&rep[4]) || rep[6] >= 5 {
            return None;
        }
        let pct = rep[4];
        let charging = matches!(rep[6], 1..=4);
        return Some(BatteryReading {
            percent: pct,
            charging,
            voltage_mv: None,
        });
    }
    if let Some(fidx) = table.index_of(FEATURE_BATTERY_VOLTAGE) {
        let rep = call(t, index, fidx, FN_VOLTAGE_GET_STATUS, &[]).ok()?;
        let mv = be16(rep[4], rep[5]);
        let flags = rep[6];
        let charging_error = (flags & 0x80) != 0 && (flags & 0x07) == 7;
        if charging_error || !(2500..=4500).contains(&mv) {
            return None;
        }
        // voltage_percent already returns 0..=100 (never double-scale by 100/255).
        let pct = voltage_percent(mv, flags).min(100) as u8;
        let charging = (flags & 0x80) != 0;
        return Some(BatteryReading {
            percent: pct,
            charging,
            voltage_mv: Some(mv),
        });
    }
    None
}

/// Typed DPI reading decoupled from Razer's reply reshaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpiReading {
    pub x: u16,
    pub y: u16,
    pub default_x: Option<u16>,
    pub default_y: Option<u16>,
}

/// Read sensor DPI natively using `ExtendedAdjustableDPI` (0x2202) or `AdjustableDPI` (0x2201).
pub fn read_dpi(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    sensor: u8,
) -> Option<DpiReading> {
    if let Some(fidx) = table.index_of(FEATURE_EXTENDED_DPI) {
        let rep = call(t, index, fidx, FN_EXTENDED_GET_SENSOR_DPI, &[sensor]).ok()?;
        let x = be16(rep[5], rep[6]);
        let def_x = be16(rep[7], rep[8]);
        let y = be16(rep[9], rep[10]);
        let def_y = be16(rep[11], rep[12]);
        if matches!(x, 0 | u16::MAX) || y == u16::MAX {
            return None;
        }
        let y = if y == 0 { x } else { y };
        return Some(DpiReading {
            x,
            y,
            default_x: (def_x > 0).then_some(def_x),
            default_y: (def_y > 0).then_some(def_y),
        });
    }
    if let Some(fidx) = table.index_of(FEATURE_ADJUSTABLE_DPI) {
        let rep = call(t, index, fidx, FN_GET_SENSOR_DPI, &[sensor]).ok()?;
        let dpi = be16(rep[5], rep[6]);
        let def = be16(rep[7], rep[8]);
        if matches!(dpi, 0 | u16::MAX) {
            return None;
        }
        return Some(DpiReading {
            x: dpi,
            y: dpi,
            default_x: (def > 0).then_some(def),
            default_y: (def > 0).then_some(def),
        });
    }
    None
}

/// Write sensor DPI natively (`0x2202` or `0x2201`) and read back to verify hardware acceptance.
pub fn write_dpi(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    sensor: u8,
    dpi_x: u16,
    dpi_y: u16,
) -> Result<DpiReading> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    if dpi_x == 0 || dpi_y == 0 || dpi_x == u16::MAX || dpi_y == u16::MAX {
        bail!("DPI must be in 1..=65534 (got ({dpi_x}, {dpi_y}))");
    }
    if let Some(fidx) = table.index_of(FEATURE_EXTENDED_DPI) {
        let [xh, xl] = dpi_x.to_be_bytes();
        let [yh, yl] = dpi_y.to_be_bytes();
        call(t, index, fidx, FN_EXTENDED_SET_SENSOR_DPI, &[sensor, xh, xl, yh, yl])
            .map_err(|e| refused("setSensorDpi(0x2202)", e))?;
    } else if let Some(fidx) = table.index_of(FEATURE_ADJUSTABLE_DPI) {
        if dpi_x != dpi_y {
            bail!("AdjustableDPI (0x2201) does not support independent X/Y DPI ({dpi_x} != {dpi_y})");
        }
        let [xh, xl] = dpi_x.to_be_bytes();
        call(t, index, fidx, FN_SET_SENSOR_DPI, &[sensor, xh, xl])
            .map_err(|e| refused("setSensorDpi(0x2201)", e))?;
    } else {
        bail!("device exposes neither 0x2201 nor 0x2202 DPI feature");
    }
    let readback = read_dpi(t, index, table, sensor)
        .ok_or_else(|| anyhow::anyhow!("DPI write succeeded but read-back returned no valid value"))?;
    if readback.x != dpi_x || readback.y != dpi_y {
        bail!(
            "HID++ DPI read-back mismatch: requested ({dpi_x}, {dpi_y}), hardware reported ({}, {})",
            readback.x,
            readback.y
        );
    }
    Ok(readback)
}

/// Read USB/wireless report rate in Hz via `ReportRate` (0x8060).
pub fn read_report_rate_hz(t: &dyn Transport, index: u8, table: &FeatureTable) -> Option<u16> {
    let fidx = table.index_of(FEATURE_REPORT_RATE)?;
    let rep = call(t, index, fidx, FN_REPORT_RATE_GET, &[]).ok()?;
    let ms = rep[4];
    (ms > 0 && 1000u16.is_multiple_of(u16::from(ms))).then(|| 1000u16 / u16::from(ms))
}

/// Write report rate in Hz (`125`, `250`, `500`, `1000`) via `ReportRate` (0x8060) and verify by
/// reading back the active interval.
pub fn write_report_rate_hz(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    hz: u16,
) -> Result<u16> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    let ms: u8 = match hz {
        1000 => 1,
        500 => 2,
        250 => 4,
        125 => 8,
        _ => bail!("HID++ 0x8060 report rate must be 125, 250, 500, or 1000 Hz (got {hz})"),
    };
    let fidx = table
        .index_of(FEATURE_REPORT_RATE)
        .ok_or_else(|| anyhow::anyhow!("device does not expose ReportRate (0x8060)"))?;
    call(t, index, fidx, FN_REPORT_RATE_SET, &[ms])
        .map_err(|e| refused("setReportRate(0x8060)", e))?;
    let verified = read_report_rate_hz(t, index, table)
        .ok_or_else(|| anyhow::anyhow!("report rate write succeeded but read-back failed"))?;
    if verified != hz {
        bail!("report rate read-back mismatch: requested {hz} Hz, device reported {verified} Hz");
    }
    Ok(verified)
}


/// Protocol-agnostic [`crate::facet::CapabilityBackend`] adapter over a live HID++ 2.0 transport
/// and its dynamically discovered [`FeatureTable`] — zero `RESHAPE_*` tags, automatic read-back
/// verification via the trait contract.
pub struct HidppBackend<'a> {
    pub transport: &'a dyn Transport,
    pub index: u8,
    pub name: Option<String>,
    pub features: FeatureTable,
    pub sensor: u8,
}

impl crate::facet::CapabilityBackend for HidppBackend<'_> {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "hidpp",
            name: self.name.clone(),
            capabilities: self.features.known_summary(),
            zones: Vec::new(),
        }
    }

    fn read_battery(&self) -> Option<crate::facet::BatteryInfo> {
        let r = read_battery(self.transport, self.index, &self.features)?;
        Some(crate::facet::BatteryInfo {
            percent: r.percent,
            charging: r.charging,
            voltage_mv: r.voltage_mv,
            source: "hidpp20",
        })
    }

    fn read_dpi(&self) -> Option<crate::facet::DpiInfo> {
        let r = read_dpi(self.transport, self.index, &self.features, self.sensor)?;
        Some(crate::facet::DpiInfo {
            x: r.x,
            y: r.y,
            default_x: r.default_x,
            default_y: r.default_y,
            stages: Vec::new(),
        })
    }

    fn write_dpi(&self, x: u16, y: u16) -> Result<crate::facet::DpiInfo> {
        let r = write_dpi(self.transport, self.index, &self.features, self.sensor, x, y)?;
        Ok(crate::facet::DpiInfo {
            x: r.x,
            y: r.y,
            default_x: r.default_x,
            default_y: r.default_y,
            stages: Vec::new(),
        })
    }

    fn read_polling_hz(&self) -> Option<u16> {
        read_report_rate_hz(self.transport, self.index, &self.features)
    }

    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        write_report_rate_hz(self.transport, self.index, &self.features, hz)
    }
}



// ── Next-tier HID++ 2.0 Features (0x1B04, 0x2110/0x2111, 0x2121, 0x1814/0x1815) ─────────────

/// `0x1B04` (`ReprogControlsV4`) Control ID descriptor returned by `getCidInfo` (`fn 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CidInfo {
    pub cid: u16,
    pub tid: u16,
    pub flags1: u8,
    pub pos: u8,
    pub group: u8,
    pub gmask: u8,
    pub flags2: u8,
}

impl CidInfo {
    pub fn can_reprogram(&self) -> bool { (self.flags1 & 0x10) != 0 }
    pub fn can_divert(&self) -> bool { (self.flags1 & 0x20) != 0 }
    pub fn can_persist(&self) -> bool { (self.flags1 & 0x40) != 0 }
    pub fn is_virtual(&self) -> bool { (self.flags1 & 0x80) != 0 }
    pub fn can_raw_xy(&self) -> bool { (self.flags2 & 0x01) != 0 }
}

/// Current reporting state for one CID from `0x1B04` `getCidReporting` (`fn 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CidReporting {
    pub cid: u16,
    pub divert: bool,
    pub persist: bool,
    pub raw_xy: bool,
    pub force_raw_xy: bool,
    pub remap: u16,
}

/// Partial update for `0x1B04` `setCidReporting` (`fn 3`). Only `Some(..)` fields set their
/// corresponding `*valid` mask bit (`dvalid`/`pvalid`/`rvalid`); byte `[5]` is intentionally
/// omitted for firmware compatibility with older Logitech receivers/mice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CidReportingPatch {
    pub divert: Option<bool>,
    pub persist: Option<bool>,
    pub raw_xy: Option<bool>,
    pub remap: Option<u16>,
}

pub fn read_cid_count(t: &dyn Transport, index: u8, table: &FeatureTable) -> Option<u8> {
    let fidx = table.index_of(FEATURE_REPROG_CONTROLS_V4)?;
    let r = call(t, index, fidx, 0x00, &[]).ok()?;
    Some(r[4])
}

pub fn read_cid_info(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    slot: u8,
) -> Option<CidInfo> {
    let fidx = table.index_of(FEATURE_REPROG_CONTROLS_V4)?;
    let r = call(t, index, fidx, 0x01, &[slot]).ok()?;
    let p = &r[4..];
    Some(CidInfo {
        cid: u16::from_be_bytes([p[0], p[1]]),
        tid: u16::from_be_bytes([p[2], p[3]]),
        flags1: p[4],
        pos: p[5],
        group: p[6],
        gmask: p[7],
        flags2: p[8],
    })
}

pub fn read_cid_reporting(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    cid: u16,
) -> Option<CidReporting> {
    let fidx = table.index_of(FEATURE_REPROG_CONTROLS_V4)?;
    let [hi, lo] = cid.to_be_bytes();
    let r = call(t, index, fidx, 0x02, &[hi, lo]).ok()?;
    let p = &r[4..];
    Some(CidReporting {
        cid: u16::from_be_bytes([p[0], p[1]]),
        divert: (p[2] & 0x01) != 0,
        persist: (p[2] & 0x04) != 0,
        raw_xy: (p[2] & 0x10) != 0,
        force_raw_xy: (p[2] & 0x40) != 0,
        remap: u16::from_be_bytes([p[3], p[4]]),
    })
}

pub fn write_cid_reporting(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    cid: u16,
    patch: CidReportingPatch,
) -> Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    let fidx = table
        .index_of(FEATURE_REPROG_CONTROLS_V4)
        .ok_or_else(|| anyhow::anyhow!("device does not expose ReprogControlsV4 (0x1B04)"))?;
    let mut flags: u8 = 0;
    if let Some(d) = patch.divert {
        flags |= 0x02 | u8::from(d); // bit 1 = dvalid, bit 0 = divert
    }
    if let Some(p) = patch.persist {
        flags |= 0x08 | (u8::from(p) << 2); // bit 3 = pvalid, bit 2 = persist
    }
    if let Some(rxy) = patch.raw_xy {
        flags |= 0x20 | (u8::from(rxy) << 4); // bit 5 = rvalid, bit 4 = rawXY
    }
    let [cid_hi, cid_lo] = cid.to_be_bytes();
    let [rm_hi, rm_lo] = patch.remap.unwrap_or(0).to_be_bytes();
    call(t, index, fidx, 0x03, &[cid_hi, cid_lo, flags, rm_hi, rm_lo])
        .map_err(|e| refused("setCidReporting(0x1B04)", e))?;
    Ok(())
}

/// Parse `0x1B04` `ev 0` (`divertedButtonsEvent`): up to 4 pressed BE `u16` CIDs, zero-terminated.
#[must_use]
pub fn parse_diverted_buttons_event(payload: &[u8]) -> Vec<u16> {
    let mut out = Vec::new();
    for chunk in payload.chunks_exact(2).take(4) {
        let cid = u16::from_be_bytes([chunk[0], chunk[1]]);
        if cid == 0 {
            break;
        }
        out.push(cid);
    }
    out
}

/// Parse `0x1B04` `ev 1` (`divertedRawMouseXYEvent`): signed BE `i16` `(dx, dy)`.
#[must_use]
pub fn parse_diverted_raw_xy_event(payload: &[u8]) -> Option<(i16, i16)> {
    if payload.len() < 4 {
        return None;
    }
    Some((
        i16::from_be_bytes([payload[0], payload[1]]),
        i16::from_be_bytes([payload[2], payload[3]]),
    ))
}

/// Scroll wheel ratchet mode for `0x2110` (`SmartShift`) and `0x2111` (`SmartShiftEnhanced`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WheelMode {
    Freespin = 1,
    Ratchet = 2,
}

impl WheelMode {
    pub fn from_wire(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Freespin),
            2 => Some(Self::Ratchet),
            _ => None,
        }
    }
}

/// Capabilities reported by `0x2111` (`SmartShiftEnhanced`) `fn 0` (`getCapabilities`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmartShiftCapabilities {
    pub tunable_torque: bool,
    pub auto_disengage_default: u8,
    pub default_tunable_torque: u8,
    pub max_force_gf: u8,
}

/// Current wheel ratchet state for `0x2110` or `0x2111`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmartShiftState {
    pub wheel_mode: WheelMode,
    pub auto_disengage: u8,
    pub tunable_torque: Option<u8>,
    pub enhanced: bool,
}

pub fn read_smartshift_capabilities(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
) -> Option<SmartShiftCapabilities> {
    let fidx = table.index_of(FEATURE_SMARTSHIFT_ENHANCED)?;
    let r = call(t, index, fidx, 0x00, &[]).ok()?;
    let p = &r[4..];
    Some(SmartShiftCapabilities {
        tunable_torque: (p[0] & 0x01) != 0,
        auto_disengage_default: p[1],
        default_tunable_torque: p[2],
        max_force_gf: p[3],
    })
}

pub fn read_smartshift(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
) -> Option<SmartShiftState> {
    if let Some(fidx) = table.index_of(FEATURE_SMARTSHIFT_ENHANCED) {
        let r = call(t, index, fidx, 0x01, &[]).ok()?;
        let p = &r[4..];
        let wheel_mode = WheelMode::from_wire(p[0])?;
        return Some(SmartShiftState {
            wheel_mode,
            auto_disengage: p[1],
            tunable_torque: Some(p[2]),
            enhanced: true,
        });
    }
    if let Some(fidx) = table.index_of(FEATURE_SMARTSHIFT) {
        let r = call(t, index, fidx, 0x00, &[]).ok()?;
        let p = &r[4..];
        let wheel_mode = WheelMode::from_wire(p[0])?;
        return Some(SmartShiftState {
            wheel_mode,
            auto_disengage: p[1],
            tunable_torque: None,
            enhanced: false,
        });
    }
    None
}

/// Write `SmartShift` (`0x2110` `fn 1`) or `SmartShiftEnhanced` (`0x2111` `fn 2`).
/// When setting `tunable_torque` on `0x2111` without an explicit `wheel_mode`, reads the current
/// `wheel_mode` first so MX Master 4-class firmware applies the torque update cleanly.
pub fn write_smartshift(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    wheel_mode: Option<WheelMode>,
    auto_disengage: Option<u8>,
    tunable_torque: Option<u8>,
) -> Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    if auto_disengage == Some(0) {
        bail!("SmartShift auto_disengage must be 1..=255 (0 is the wire 'keep' sentinel)");
    }
    if let Some(tq) = tunable_torque {
        if !(1..=100).contains(&tq) {
            bail!("SmartShift tunable_torque must be 1..=100 (got {tq})");
        }
    }
    if let Some(fidx) = table.index_of(FEATURE_SMARTSHIFT_ENHANCED) {
        let mode_byte = match wheel_mode {
            Some(m) => m as u8,
            None if tunable_torque.is_some() => read_smartshift(t, index, table)
                .map_or(0, |s| s.wheel_mode as u8),
            None => 0,
        };
        call(
            t,
            index,
            fidx,
            0x02,
            &[mode_byte, auto_disengage.unwrap_or(0), tunable_torque.unwrap_or(0)],
        )
        .map_err(|e| refused("setRatchetControlMode(0x2111)", e))?;
        return Ok(());
    }
    if let Some(fidx) = table.index_of(FEATURE_SMARTSHIFT) {
        if tunable_torque.is_some() {
            bail!("SmartShift (0x2110) does not support tunable_torque (requires 0x2111)");
        }
        let mode_byte = wheel_mode.map_or(0, |m| m as u8);
        call(
            t,
            index,
            fidx,
            0x01,
            &[mode_byte, auto_disengage.unwrap_or(0), 0],
        )
        .map_err(|e| refused("setRatchetControlMode(0x2110)", e))?;
        return Ok(());
    }
    bail!("device does not expose SmartShift (0x2110/0x2111)")
}

/// `0x2121` (`HiResWheel`) capability struct (`fn 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiResWheelCapability {
    pub multiplier: u8,
    pub has_priority: bool,
    pub has_rate: bool,
    pub has_switch: bool,
    pub has_invert: bool,
    pub ratchets_per_rotation: u8,
    pub diameter_mm: u8,
}

/// `0x2121` (`HiResWheel`) mode byte (`fn 1` / `fn 2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiResWheelMode {
    pub target_hidpp: bool,
    pub high_res: bool,
    pub invert: bool,
    pub analytics: bool,
    pub priority: u8,
    pub rate: u8,
}

/// `0x2121` `ev 0` (`wheelMovement`) decoded delta event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiResWheelEvent {
    pub high_res: bool,
    pub periods: u8,
    pub delta_v: i16,
    pub delta_h: i16,
}

pub fn read_hires_wheel_capability(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
) -> Option<HiResWheelCapability> {
    let fidx = table.index_of(FEATURE_HIRES_WHEEL)?;
    let r = call(t, index, fidx, 0x00, &[]).ok()?;
    let p = &r[4..];
    Some(HiResWheelCapability {
        multiplier: p[0],
        has_priority: (p[1] & 0x01) != 0,
        has_rate: (p[1] & 0x02) != 0,
        has_switch: (p[1] & 0x04) != 0,
        has_invert: (p[1] & 0x08) != 0,
        ratchets_per_rotation: p[2],
        diameter_mm: p[3],
    })
}

pub fn read_hires_wheel_mode(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
) -> Option<HiResWheelMode> {
    let fidx = table.index_of(FEATURE_HIRES_WHEEL)?;
    let r = call(t, index, fidx, 0x01, &[]).ok()?;
    let p = &r[4..];
    Some(HiResWheelMode {
        target_hidpp: (p[0] & 0x01) != 0,
        high_res: (p[0] & 0x02) != 0,
        invert: (p[0] & 0x04) != 0,
        analytics: (p[0] & 0x08) != 0,
        priority: p[1],
        rate: p[2],
    })
}

pub fn write_hires_wheel_mode(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    mode: HiResWheelMode,
) -> Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    let fidx = table
        .index_of(FEATURE_HIRES_WHEEL)
        .ok_or_else(|| anyhow::anyhow!("device does not expose HiResWheel (0x2121)"))?;
    let b0 = u8::from(mode.target_hidpp)
        | (u8::from(mode.high_res) << 1)
        | (u8::from(mode.invert) << 2)
        | (u8::from(mode.analytics) << 3);
    call(t, index, fidx, 0x02, &[b0, mode.priority, mode.rate])
        .map_err(|e| refused("setWheelMode(0x2121)", e))?;
    Ok(())
}

#[must_use]
pub fn parse_hires_wheel_event(payload: &[u8]) -> Option<HiResWheelEvent> {
    if payload.len() < 5 {
        return None;
    }
    Some(HiResWheelEvent {
        high_res: (payload[0] & 0x10) != 0,
        periods: payload[0] & 0x0F,
        delta_v: i16::from_be_bytes([payload[1], payload[2]]),
        delta_h: i16::from_be_bytes([payload[3], payload[4]]),
    })
}

/// Easy-Switch host bus type from `0x1815` (`HostsInfo`) `fn 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBusType {
    Unknown(u8),
    Unifying,
    Usb,
    BluetoothClassic,
    Ble,
    LogiBolt,
}

impl HostBusType {
    pub fn from_wire(b: u8) -> Self {
        match b {
            1 => Self::Unifying,
            2 => Self::Usb,
            3 => Self::BluetoothClassic,
            4 => Self::Ble,
            5 => Self::LogiBolt,
            other => Self::Unknown(other),
        }
    }
}

/// Easy-Switch host OS type from `0x1815` (`HostsInfo`) `fn 7`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOsType {
    Unknown(u8),
    Windows,
    WinEmbedded,
    Linux,
    ChromeOs,
    Android,
    MacOs,
    Ios,
    WebOs,
    Tizen,
}

impl HostOsType {
    pub fn from_wire(b: u8) -> Self {
        match b {
            1 => Self::Windows,
            2 => Self::WinEmbedded,
            3 => Self::Linux,
            4 => Self::ChromeOs,
            5 => Self::Android,
            6 => Self::MacOs,
            7 => Self::Ios,
            8 => Self::WebOs,
            9 => Self::Tizen,
            other => Self::Unknown(other),
        }
    }
}

/// One paired or empty Easy-Switch host slot from `0x1815` (`HostsInfo`) / `0x1814` (`ChangeHost`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSlotInfo {
    pub index: u8,
    pub paired: bool,
    pub bus: HostBusType,
    pub name: Option<String>,
    pub os: Option<HostOsType>,
}

/// Query Easy-Switch host slots via `0x1815` (`HostsInfo`), returning `(current_host, slots)`.
pub fn read_hosts_info(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
) -> Option<(u8, Vec<HostSlotInfo>)> {
    if let Some(fidx) = table.index_of(FEATURE_HOSTS_INFO) {
        let info_frame = call(t, index, fidx, 0x00, &[]).ok()?;
        let info = &info_frame[4..];
        let can_get_name = (info[0] & 0x01) != 0;
        let host_count = info[2].min(16);
        let current_host = info[3];
        let mut slots = Vec::with_capacity(usize::from(host_count));
        for h in 0..host_count {
            let Ok(slot_frame) = call(t, index, fidx, 0x01, &[h]) else {
                continue;
            };
            let slot = &slot_frame[4..];
            let paired = slot[1] != 0;
            let bus = HostBusType::from_wire(slot[2]);
            let name_len = usize::from(slot[4]);
            let name = if paired && can_get_name && name_len > 0 {
                let mut raw = Vec::with_capacity(name_len);
                let mut off = 0usize;
                while off < name_len && off < 252 {
                    let Ok(chunk_frame) = call(t, index, fidx, 0x03, &[h, off as u8]) else {
                        break;
                    };
                    let chunk = &chunk_frame[4..];
                    let take = (name_len - raw.len()).min(chunk.len() - 2).min(14);
                    raw.extend_from_slice(&chunk[2..2 + take]);
                    off += 14;
                }
                while raw.last() == Some(&0) {
                    raw.pop();
                }
                let s: String = String::from_utf8_lossy(&raw).chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
                (!s.is_empty()).then_some(s)
            } else {
                None
            };
            let os = if paired {
                call(t, index, fidx, 0x07, &[h])
                    .ok()
                    .map(|r| HostOsType::from_wire(r[5]))
            } else {
                None
            };
            slots.push(HostSlotInfo {
                index: h,
                paired,
                bus,
                name,
                os,
            });
        }
        return Some((current_host, slots));
    }
    if let Some(fidx) = table.index_of(FEATURE_CHANGE_HOST) {
        let info_frame = call(t, index, fidx, 0x00, &[]).ok()?;
        let info = &info_frame[4..];
        let host_count = info[0].min(16);
        let current_host = info[1];
        let slots = (0..host_count)
            .map(|h| HostSlotInfo {
                index: h,
                paired: true,
                bus: HostBusType::Unknown(0),
                name: None,
                os: None,
            })
            .collect();
        return Some((current_host, slots));
    }
    None
}

/// Switch Easy-Switch active host via `0x1814` `fn 1` (`setCurrentHost`).
/// Fire-and-forget: the device immediately switches radio link and sends no reply.
pub fn change_host(
    t: &dyn Transport,
    index: u8,
    table: &FeatureTable,
    host: u8,
) -> Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(HIDPP_VID))?;
    let fidx = table
        .index_of(FEATURE_CHANGE_HOST)
        .ok_or_else(|| anyhow::anyhow!("device does not expose ChangeHost (0x1814)"))?;
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());
    let frame = build_long(index, fidx, 0x01, &[host]);
    t.write_output(&frame)?;
    Ok(())
}

/// Owned [`crate::facet::CapabilityBackend`] adapter over a boxed HID++ 2.0 transport so
/// `UniversalDeviceRouter` can store it in `Box<dyn CapabilityBackend>`.
pub struct OwnedHidppBackend {
    pub transport: Box<dyn Transport>,
    pub index: u8,
    pub name: Option<String>,
    pub features: FeatureTable,
    pub sensor: u8,
}

impl OwnedHidppBackend {
    pub fn as_borrowed(&self) -> HidppBackend<'_> {
        HidppBackend {
            transport: self.transport.as_ref(),
            index: self.index,
            name: self.name.clone(),
            features: self.features.clone(),
            sensor: self.sensor,
        }
    }
}

impl OwnedHidppBackend {
    /// Read paired Easy-Switch host table (`0x1815` `HostsInfo`), returning `(current_host, slots)`.
    #[must_use]
    pub fn read_hosts_info(&self) -> Option<(u8, Vec<HostSlotInfo>)> {
        read_hosts_info(self.transport.as_ref(), self.index, &self.features)
    }

    /// Switch Easy-Switch host (`0x1814` `ChangeHost`) after failing closed on missing `0x1815`
    /// host metadata, out-of-range host index, or unpaired target slot (prevents user lockout).
    pub fn change_host_checked(&self, host: u8) -> Result<()> {
        if !self.features.supports(FEATURE_HOSTS_INFO) {
            anyhow::bail!("refusing Easy-Switch change_host({host}): device does not expose 0x1815 HostsInfo");
        }
        let Some((_, slots)) = self.read_hosts_info() else {
            anyhow::bail!("refusing Easy-Switch change_host({host}): device did not report 0x1815 HostsInfo");
        };
        let Some(slot) = slots.iter().find(|s| s.index == host) else {
            anyhow::bail!("host index {host} not present in 0x1815 HostsInfo");
        };
        if !slot.paired {
            anyhow::bail!("refusing Easy-Switch change_host({host}): target host slot is not paired");
        }
        change_host(self.transport.as_ref(), self.index, &self.features, host)
    }

    /// Update SmartShift (`0x2110` / `0x2111`) ratchet/freespin mode & torque.
    pub fn write_smartshift(
        &self,
        wheel_mode: Option<WheelMode>,
        auto_disengage: Option<u8>,
        tunable_torque: Option<u8>,
    ) -> Result<()> {
        write_smartshift(
            self.transport.as_ref(),
            self.index,
            &self.features,
            wheel_mode,
            auto_disengage,
            tunable_torque,
        )
    }

    /// Update Hi-Res wheel (`0x2121`) resolution/invert/HID++ reporting flags.
    pub fn write_hires_wheel_mode(&self, mode: HiResWheelMode) -> Result<()> {
        write_hires_wheel_mode(self.transport.as_ref(), self.index, &self.features, mode)
    }

    /// Divert or restore a Control ID (`0x1B04` `ReprogControlsV4`).
    pub fn write_cid_reporting(&self, cid: u16, patch: CidReportingPatch) -> Result<()> {
        write_cid_reporting(self.transport.as_ref(), self.index, &self.features, cid, patch)
    }
}

impl crate::facet::CapabilityBackend for OwnedHidppBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "hidpp",
            name: self.name.clone(),
            capabilities: self.features.known_summary(),
            zones: Vec::new(),
        }
    }
    fn read_battery(&self) -> Option<crate::facet::BatteryInfo> {
        let r = read_battery(self.transport.as_ref(), self.index, &self.features)?;
        Some(crate::facet::BatteryInfo {
            percent: r.percent,
            charging: r.charging,
            voltage_mv: r.voltage_mv,
            source: "hidpp20",
        })
    }
    fn read_dpi(&self) -> Option<crate::facet::DpiInfo> {
        let r = read_dpi(self.transport.as_ref(), self.index, &self.features, self.sensor)?;
        Some(crate::facet::DpiInfo {
            x: r.x,
            y: r.y,
            default_x: r.default_x,
            default_y: r.default_y,
            stages: Vec::new(),
        })
    }
    fn write_dpi(&self, x: u16, y: u16) -> Result<crate::facet::DpiInfo> {
        let r = write_dpi(self.transport.as_ref(), self.index, &self.features, self.sensor, x, y)?;
        Ok(crate::facet::DpiInfo {
            x: r.x,
            y: r.y,
            default_x: r.default_x,
            default_y: r.default_y,
            stages: Vec::new(),
        })
    }
    fn read_polling_hz(&self) -> Option<u16> {
        read_report_rate_hz(self.transport.as_ref(), self.index, &self.features)
    }
    fn write_polling_hz(&self, hz: u16) -> Result<u16> {
        write_report_rate_hz(self.transport.as_ref(), self.index, &self.features, hz)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::DevicePath;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// A scripted HID++ mock: records every OUTPUT report written and replays canned INPUT frames
    /// in FIFO order. Implements ONLY the output/input surface (the feature-report methods bail, as
    /// a real HID++ collection would). This is the whole point of the transport extension.
    struct MockHidpp {
        writes: Mutex<Vec<Vec<u8>>>,
        inbox: Mutex<VecDeque<Vec<u8>>>,
        padded: bool,
    }

    impl MockHidpp {
        fn with_replies(frames: Vec<Vec<u8>>) -> Self {
            MockHidpp {
                writes: Mutex::new(Vec::new()),
                inbox: Mutex::new(frames.into_iter().collect()),
                padded: false,
            }
        }
        fn last_write(&self) -> Vec<u8> {
            self.writes.lock().unwrap().last().expect("a request was written").clone()
        }
    }

    impl Transport for MockHidpp {
        fn padded_input_reports(&self) -> bool { self.padded }
        fn set_feature(&self, _buf: &[u8]) -> Result<()> {
            bail!("hidpp mock carries no feature reports")
        }
        fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> {
            bail!("hidpp mock carries no feature reports")
        }
        fn write_output(&self, buf: &[u8]) -> Result<()> {
            self.writes.lock().unwrap().push(buf.to_vec());
            Ok(())
        }
        fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
            match self.inbox.lock().unwrap().pop_front() {
                Some(frame) => {
                    let n = frame.len().min(buf.len());
                    buf[..n].copy_from_slice(&frame[..n]);
                    Ok(n)
                }
                None => bail!("mock inbox empty (no more scripted replies)"),
            }
        }
    }

    /// Pad a leading byte sequence out to a full 20-byte long frame.
    fn frame(prefix: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; LONG_LEN];
        v[..prefix.len()].copy_from_slice(prefix);
        v
    }

    fn info(vid: u16, output_len: u16, input_len: u16) -> HidDeviceInfo {
        HidDeviceInfo {
            vid,
            pid: 0,
            usage_page: 0,
            usage: 0,
            feature_len: 0,
            input_len,
            output_len,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: DevicePath::from_str_for_tests("x"),
            product: String::new(),
        }
    }

    #[test]
    fn getprotocolversion_request_matches_golden() {
        // The exact 20-byte getProtocolVersion request: [0x11, 0xFF, 0x00, 0x1C, 0x00, 0x00, ping].
        // 0x1C = (function 1 << 4) | softwareId 0x0C. Confirms build_long framing byte-for-byte.
        let mut want = [0u8; LONG_LEN];
        want[0] = 0x11; // long report id
        want[1] = 0xFF; // device index (receiver-direct default)
        want[2] = 0x00; // IRoot feature index
        want[3] = 0x1C; // (getProtocolVersion=1 << 4) | swId 0x0C
        want[4] = 0x00; // ping param byte 0
        want[5] = 0x00; // ping param byte 1
        want[6] = PING_TOKEN; // echoed ping token
        let built = build_long(DEVICE_INDEX, IROOT_FEATURE, IROOT_FN_GET_PROTOCOL, &[0x00, 0x00, PING_TOKEN]);
        assert_eq!(built, want, "getProtocolVersion request must be byte-identical to the golden");
    }

    #[test]
    fn probe_report_round_trips_protocol_and_features() {
        // Scripted: ping reply (major 0x04 = HID++ 2.0, echo 0x5A), then shared feature probes
        // (0x1004 absent, 0x1000 -> 6; 0x2202 absent, 0x2201 -> 7).
        let mock = MockHidpp::with_replies(vec![
            frame(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, PING_TOKEN]), // getProtocolVersion reply
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]), // getFeature(0x1004) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x06]), // getFeature(0x1000) → index 6
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]), // getFeature(0x2202) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x07]), // getFeature(0x2201) → index 7
        ]);
        let report = probe_report(&mock).expect("valid 2.0 ping");
        assert_eq!(report.protocol_major, 0x04);
        assert_eq!(report.protocol_minor, 0x02);
        assert_eq!(report.battery_feature, Some(0x06));
        assert_eq!(report.dpi_feature, Some(0x07));
        // The FIRST thing written must be the exact ping golden.
        let first = mock.writes.lock().unwrap()[0].clone();
        assert_eq!(first.len(), LONG_LEN, "probe emits a full advertised LONG output report");
        assert_eq!(first[..7], [0x11, 0xFF, 0x00, 0x1C, 0x00, 0x00, PING_TOKEN]);
    }

    #[test]
    fn error_report_maps_to_error_with_code() {
        // exec for feature 0x06 fn 0; the device answers with a 2.0 error, code 0x02 (InvalidArgument).
        let mock = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, ERR_HIDPP20, 0x06, func_swid(0x00), 0x02,
        ])]);
        let err = HidppDialect
            .exec(&mock, 0x00, 0x06, 0x00, 0x00, &[RESHAPE_NONE])
            .expect_err("an error report must map to Err");
        let msg = format!("{err}");
        assert!(msg.contains("InvalidArgument"), "error names the code: {msg}");
    }

    #[test]
    fn hidpp10_errors_use_their_own_names() {
        // 1.0 code 0x08 is UnknownDevice; the 2.0 table would call it Busy.
        let mock = MockHidpp::with_replies(vec![vec![
            0x10, 0xFF, ERR_HIDPP10, 0x06, func_swid(0x00), 0x08, 0,
        ]]);
        let msg = format!("{}", HidppDialect.exec(&mock, 0, 0x06, 0x00, 0, &[RESHAPE_NONE]).unwrap_err());
        assert!(msg.contains("UnknownDevice"), "{msg}");
    }

    #[test]
    fn another_clients_error_is_not_ours() {
        // G HUB (swId 0x0D) gets an error just ahead of our reply on the same device.
        let foreign = frame(&[0x11, 0xFF, ERR_HIDPP20, 0x06, 0x0D, 0x08]);
        let ours = frame(&[0x11, 0xFF, 0x07, func_swid(0x02), 0x00, 0x03, 0x20]);
        let mock = MockHidpp::with_replies(vec![foreign, ours]);
        let out = HidppDialect.exec(&mock, 0, 0x07, 0x02, 0, &[RESHAPE_DPI]).expect("our reply");
        assert_eq!(&out[1..3], &[0x03, 0x20]);
    }

    #[test]
    fn bluetooth_reply_on_index_zero_is_accepted() {
        let mock = MockHidpp::with_replies(vec![frame(&[0x11, 0x00, 0x07, func_swid(0x02), 0x00, 0x03, 0x20])]);
        assert!(HidppDialect.exec(&mock, 0, 0x07, 0x02, 0, &[RESHAPE_DPI]).is_ok());
    }

    #[test]
    fn notifications_ahead_of_the_reply_do_not_end_the_wait() {
        // Eleven notifications (swId 0) ahead of our reply: a frame count would give up first.
        let mut frames: Vec<Vec<u8>> = (0..11).map(|_| frame(&[0x11, 0xFF, 0x04, 0x00, 0x55])).collect();
        frames.push(frame(&[0x11, 0xFF, 0x07, func_swid(0x02), 0x00, 0x03, 0x20]));
        let mock = MockHidpp::with_replies(frames);
        assert!(HidppDialect.exec(&mock, 0, 0x07, 0x02, 0, &[RESHAPE_DPI]).is_ok());
    }

    #[test]
    fn an_unknown_battery_level_is_not_zero_percent() {
        let mock = MockHidpp::with_replies(vec![frame(&[0x11, 0xFF, 0x06, func_swid(0x00), 0, 0, 0])]);
        let err = HidppDialect.exec(&mock, 0, 0x06, 0x00, 0, &[RESHAPE_BATTERY]).unwrap_err();
        assert!(format!("{err}").contains("unknown"), "{err}");
    }

    #[test]
    fn a_battery_above_100_is_unknown_not_clamped() {
        let mock = MockHidpp::with_replies(vec![frame(&[0x11, 0xFF, 0x06, func_swid(0x00), 250, 0, 0])]);
        let err = HidppDialect.exec(&mock, 0, 0x06, 0x00, 0, &[RESHAPE_BATTERY]).unwrap_err();
        assert!(format!("{err}").contains("unknown"), "{err}");
    }

    #[test]
    fn a_zero_or_sentinel_dpi_is_unknown() {
        for payload in [[0x00, 0x00, 0x00], [0x00, 0xFF, 0xFF]] {
            let mut body = vec![0x11, 0xFF, 0x07, func_swid(0x02)];
            body.extend_from_slice(&payload);
            let mock = MockHidpp::with_replies(vec![frame(&body)]);
            let err = HidppDialect.exec(&mock, 0, 0x07, 0x02, 0, &[RESHAPE_DPI]).unwrap_err();
            assert!(format!("{err}").contains("unknown"), "{err}");
        }
    }

    #[test]
    fn a_mouse_with_only_the_newer_features_still_gets_battery_and_dpi() {
        // ping, 0x1004 at index 8, 0x2202 at index 9; then the reads.
        let mock = MockHidpp::with_replies(vec![
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_PROTOCOL), 0x04, 0x02, PING_TOKEN]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x08]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x09]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]),
            // the lighting features 0x8081, 0x8071 and 0x8070: absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]),
            frame(&[0x11, 0xFF, 0x08, func_swid(FN_UNIFIED_GET_STATUS), 64, 0x04, 0x00]),
            frame(&[0x11, 0xFF, 0x09, func_swid(FN_EXTENDED_GET_SENSOR_DPI), 0x00, 0x06, 0x40, 0x03, 0x20, 0x03, 0x20]),
        ]);
        let s = HidppDialect.probe(&mock, &hidpp_ctx("Logitech G Pro X Superlight")).expect("adopted");
        let bat = s.def.command("battery_level").expect("battery from 0x1004");
        assert_eq!((bat.class, bat.id), (0x08, FN_UNIFIED_GET_STATUS));
        let dpi = s.def.command("dpi").expect("dpi from 0x2202");
        assert_eq!((dpi.class, dpi.id), (0x09, FN_EXTENDED_GET_SENSOR_DPI));
        let out = HidppDialect.exec(&mock, 0, bat.class, bat.id, 0, &bat.args).unwrap();
        assert_eq!((u32::from(out[1]) * 100 + 127) / 255, 64, "64% charge");
        let out = HidppDialect.exec(&mock, 0, dpi.class, dpi.id, 0, &dpi.args).unwrap();
        assert_eq!(&out[1..5], &[0x06, 0x40, 0x03, 0x20], "X 1600, Y 800 read separately");
        let sent = mock.writes.lock().unwrap();
        assert_eq!(sent.last().unwrap()[4], 0x00, "the DPI read asks sensor 0");
    }

    #[test]
    fn a_single_axis_extended_dpi_reads_y_as_x() {
        let out = reshape(RESHAPE_DPI_XY, &[0x00, 0x03, 0x20, 0x03, 0x20, 0x00, 0x00]);
        assert_eq!(&out[1..5], &[0x03, 0x20, 0x03, 0x20]);
    }

    #[test]
    fn webcams_are_never_claimed() {
        let cam = HidDeviceInfo { pid: 0x085E, ..info(HIDPP_VID, LONG_LEN as u16, LONG_LEN as u16) };
        assert!(!HidppDialect.claims(&cam));
    }

    #[test]
    fn battery_reply_reshapes_percentage_into_args1() {
        // Feature 0x06 fn 0 (battery), tag RESHAPE_BATTERY. Device reports 85% at payload[0].
        // capability::battery_percent reads args[1]; 85% must land as round(85*255/100) = 217.
        let mock = MockHidpp::with_replies(vec![frame(&[
            0x11,
            0xFF,
            0x06,
            func_swid(0x00),
            85, // batteryDischargeLevel (percentage) at payload[0]
            80, // next level
            0x00, // status
        ])]);
        let out = HidppDialect
            .exec(&mock, 0x00, 0x06, 0x00, 0x00, &[RESHAPE_BATTERY])
            .expect("battery reply");
        assert_eq!(out[1], 217, "85% scaled into the 0..255 space at args[1]");
        assert_eq!(out[0], 0, "args[0] stays clear (the semantic decoder ignores it)");
        // And the request stripped the tag: params are empty, feature/fn framed correctly.
        let request = mock.last_write();
        assert_eq!(request.len(), LONG_LEN, "exec emits a full LONG output report");
        assert_eq!(request[..4], [0x11, 0xFF, 0x06, func_swid(0x00)]);
    }

    #[test]
    fn dpi_reply_mirrors_single_resolution_to_xy() {
        // getSensorDpi payload [sensorId, dpiHi, dpiLo] = [0, 0x03, 0x20] → 800 DPI, big-endian.
        let mock = MockHidpp::with_replies(vec![frame(&[
            0x11,
            0xFF,
            0x07,
            func_swid(0x02),
            0x00, // sensorId
            0x03, // dpiHi
            0x20, // dpiLo  (0x0320 = 800)
        ])]);
        let out = HidppDialect
            .exec(&mock, 0x00, 0x07, 0x02, 0x00, &[RESHAPE_DPI, 0x00])
            .expect("dpi reply");
        // capability::dpi reads args[1..5] big-endian X_hi,X_lo,Y_hi,Y_lo — X and Y both 800.
        assert_eq!([out[1], out[2], out[3], out[4]], [0x03, 0x20, 0x03, 0x20]);
    }

    fn info_pid(vid: u16, pid: u16, output_len: u16, input_len: u16) -> HidDeviceInfo {
        HidDeviceInfo { pid, ..info(vid, output_len, input_len) }
    }

    #[test]
    fn claims_matrix() {
        // A claimable pipe needs BOTH a HID++ CLASS output report AND an input able to carry the reply.
        assert!(HidppDialect.claims(&info(HIDPP_VID, 20, 20)), "20-byte out + 20-byte in = HID++ long, bidirectional");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 7, 20)), "short-only output is gated because this dialect writes long requests");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 7, 7)), "short-only bidirectional pipe is gated until short framing exists");
        assert!(HidppDialect.claims(&info(HIDPP_VID, 20, 7)), "a short input maximum carries standard replies");
        assert!(HidppDialect.claims(&info(HIDPP_VID, 20, 64)), "a 64-byte padded input maximum carries standard replies");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 20, 8)), "nonstandard input maximum is not claimed");
        // One-direction collections can never complete write_output → read_input:
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 20, 0)), "output-only (no input report) can't carry a reply");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 7, 0)), "output-only short pipe is unsupported and can't carry a reply");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 0, 20)), "input-only (no output report) can't send a request");
        // 64-byte very-long HID++ 0x12 pipe is claimed; unrelated 32-byte shape / wrong vendor rejected:
        assert!(HidppDialect.claims(&info(HIDPP_VID, 64, 64)), "64-byte very-long HID++ pipe is claimed");
        assert!(!HidppDialect.claims(&info(HIDPP_VID, 32, 32)), "Logitech + 32-byte report ≠ HID++");
        assert!(!HidppDialect.claims(&info(0x1532, 91, 0)), "Razer VID ≠ HID++");
    }

    #[test]
    fn very_long_64_byte_frames_and_battery_fallbacks_work() {
        // 64-byte padded short/long input replies decode cleanly.
        let mut padded = MockHidpp::with_replies(vec![{
            let mut r = vec![0u8; VERY_LONG_LEN];
            r[..7].copy_from_slice(&[REPORT_ID_LONG, DEVICE_INDEX, 0x07, func_swid(2), 0x00, 0x03, 0x20]);
            r
        }]);
        padded.padded = true;
        let dpi = HidppDialect.exec(&padded, 0, 7, 2, 0, &[RESHAPE_DPI]).unwrap();
        assert_eq!(&dpi[1..5], &[0x03, 0x20, 0x03, 0x20]);

        // Genuine 0x12 64-byte reply decodes cleanly.
        let mut vl = vec![0u8; VERY_LONG_LEN];
        vl[..5].copy_from_slice(&[REPORT_ID_VERY_LONG, DEVICE_INDEX, 0x06, func_swid(1), 75]);
        let vl_mock = MockHidpp::with_replies(vec![vl]);
        let bat_vl = HidppDialect
            .exec(&vl_mock, 0, 6, 1, 0, &[RESHAPE_UNIFIED_BATTERY])
            .unwrap();
        assert_eq!((u32::from(bat_vl[1]) * 100 + 127) / 255, 75);

        // 0x1004 coarse bitmask fallback when state_of_charge == 0.
        let out_good = reshape(RESHAPE_UNIFIED_BATTERY, &[0x00, 0x04, 0x00]);
        assert_eq!((u32::from(out_good[1]) * 100 + 127) / 255, 50);
        let out_low = reshape(RESHAPE_UNIFIED_BATTERY, &[0x00, 0x02, 0x00]);
        assert_eq!((u32::from(out_low[1]) * 100 + 127) / 255, 20);
        let unknown_mock = MockHidpp::with_replies(vec![frame(&[
            0x11,
            0xFF,
            0x06,
            func_swid(FN_UNIFIED_GET_STATUS),
            0x00,
            0x00,
            0x00,
        ])]);
        assert!(
            HidppDialect
                .exec(&unknown_mock, 0, 6, FN_UNIFIED_GET_STATUS, 0, &[RESHAPE_UNIFIED_BATTERY])
                .is_err()
        );

        // 0x1001 Solaar Li-ion voltage curve: 3811 mV → 50%, 3859 mV → 60%, 4186 mV → 100%,
        // 3500 mV → 0%; charging-error/invalid status and out-of-range voltages rejected.
        let half = reshape(RESHAPE_BATTERY_VOLTAGE, &3811u16.to_be_bytes());
        assert_eq!((u32::from(half[1]) * 100 + 127) / 255, 50);
        let sixty = reshape(RESHAPE_BATTERY_VOLTAGE, &3859u16.to_be_bytes());
        assert_eq!((u32::from(sixty[1]) * 100 + 127) / 255, 60);
        let full = reshape(RESHAPE_BATTERY_VOLTAGE, &4186u16.to_be_bytes());
        assert_eq!((u32::from(full[1]) * 100 + 127) / 255, 100);
        let empty = reshape(RESHAPE_BATTERY_VOLTAGE, &3500u16.to_be_bytes());
        assert_eq!((u32::from(empty[1]) * 100 + 127) / 255, 0);
        let oob_mock = MockHidpp::with_replies(vec![frame(&[
            0x11,
            0xFF,
            0x07,
            func_swid(FN_VOLTAGE_GET_STATUS),
            0x03,
            0xE8, // 1000 mV: absurd/out-of-range
        ])]);
        assert!(
            HidppDialect
                .exec(&oob_mock, 0, 7, FN_VOLTAGE_GET_STATUS, 0, &[RESHAPE_BATTERY_VOLTAGE])
                .is_err()
        );

        // 0x1004 rejects multi-bit coarse flags & error status; 0x1000 rejects error status >= 5.
        let multi_bit_mock = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, 0x08, func_swid(FN_UNIFIED_GET_STATUS), 0x00, 0x0C, 0x00,
        ])]);
        assert!(HidppDialect.exec(&multi_bit_mock, 0, 8, FN_UNIFIED_GET_STATUS, 0, &[RESHAPE_UNIFIED_BATTERY]).is_err());
        let bad_1004_status = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, 0x08, func_swid(FN_UNIFIED_GET_STATUS), 80, 0x04, 0x04,
        ])]);
        assert!(HidppDialect.exec(&bad_1004_status, 0, 8, FN_UNIFIED_GET_STATUS, 0, &[RESHAPE_UNIFIED_BATTERY]).is_err());
        let bad_1000_status = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, 0x06, func_swid(FN_GET_BATTERY_STATUS), 80, 0x00, 0x06,
        ])]);
        assert!(HidppDialect.exec(&bad_1000_status, 0, 6, FN_GET_BATTERY_STATUS, 0, &[RESHAPE_BATTERY]).is_err());
        let volt_err_flag = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, 0x0A, func_swid(FN_VOLTAGE_GET_STATUS), 0x0E, 0xE3, 0x87,
        ])]);
        assert!(HidppDialect.exec(&volt_err_flag, 0, 0x0A, FN_VOLTAGE_GET_STATUS, 0, &[RESHAPE_BATTERY_VOLTAGE]).is_err());
        let volt_full_flag = MockHidpp::with_replies(vec![frame(&[
            0x11, 0xFF, 0x0A, func_swid(FN_VOLTAGE_GET_STATUS), 0x0E, 0xE3, 0x81,
        ])]);
        let full_out = HidppDialect.exec(&volt_full_flag, 0, 0x0A, FN_VOLTAGE_GET_STATUS, 0, &[RESHAPE_BATTERY_VOLTAGE]).unwrap();
        assert_eq!((u32::from(full_out[1]) * 100 + 127) / 255, 100);

        // Probe adopts a device exposing only 0x1001 battery voltage after 0x1004 & 0x1000 miss.
        let volt_probe = MockHidpp::with_replies(vec![
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_PROTOCOL), 0x04, 0x05, PING_TOKEN]),
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x1004 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x1000 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x0A]), // 0x1001 at 0x0A
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x2202 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x2201 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x0005 name absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x8081 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x8071 absent
            frame(&[0x11, 0xFF, 0x00, func_swid(IROOT_FN_GET_FEATURE), 0x00]), // 0x8070 absent
            frame(&[0x11, 0xFF, 0x0A, func_swid(FN_VOLTAGE_GET_STATUS), 0x0E, 0xE3]), // 3811 mV
        ]);
        let s = HidppDialect.probe(&volt_probe, &hidpp_ctx("Logitech M705")).expect("adopted");
        let bat = s.def.command("battery_level").expect("battery from 0x1001");
        assert_eq!((bat.class, bat.id), (0x0A, FN_VOLTAGE_GET_STATUS));
        let out = HidppDialect.exec(&volt_probe, 0, bat.class, bat.id, 0, &bat.args).unwrap();
        assert_eq!((u32::from(out[1]) * 100 + 127) / 255, 50);
    }

    #[test]
    fn receivers_are_claimed_and_reached_through_their_pairing_slots() {
        for pid in [0xC52B, 0xC548, 0xC545] {
            assert!(HidppDialect.claims(&info_pid(HIDPP_VID, pid, LONG_LEN as u16, LONG_LEN as u16)), "{pid:04x}");
        }
        // Slot 1 is empty (the receiver answers a 1.0 error), slot 2 holds a mouse that names itself.
        let ping_fn = func_swid(IROOT_FN_GET_PROTOCOL);
        let feat_fn = func_swid(IROOT_FN_GET_FEATURE);
        let mut name = vec![0x11, 0x02, 0x05, func_swid(FN_NAME_FRAGMENT)];
        name.extend_from_slice(b"G502 X LIGHTSPEED");
        let mock = MockHidpp::with_replies(vec![
            vec![0x10, 0x01, ERR_HIDPP10, IROOT_FEATURE, ping_fn, 0x08, 0x00],
            frame(&[0x11, 0x02, 0x00, ping_fn, 0x04, 0x02, PING_TOKEN]),
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x00]), // 0x1004 absent
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x06]), // 0x1000
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x00]), // 0x2202 absent
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x07]), // 0x2201
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x05]), // 0x0005 DeviceName at index 5
            frame(&[0x11, 0x02, 0x05, func_swid(FN_NAME_COUNT), 17]),
            frame(&name[..LONG_LEN.min(name.len())]),
            frame(&[0x11, 0x02, 0x05, func_swid(FN_NAME_FRAGMENT), b'D']),
            // the lighting features 0x8081, 0x8071 and 0x8070: absent
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x00]),
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x00]),
            frame(&[0x11, 0x02, 0x00, feat_fn, 0x00]),
            frame(&[0x11, 0x02, 0x06, func_swid(FN_GET_BATTERY_STATUS), 50]),
        ]);
        let ctx = crate::synth::SynthCtx { pid: 0xC547, product: "USB Receiver".into(), ..hidpp_ctx("") };
        let s = HidppDialect.probe(&mock, &ctx).expect("adopted through slot 2");
        assert_eq!(s.def.transaction_id, 2, "the def carries the slot");
        assert_eq!(s.def.name, "G502 X LIGHTSPEED", "named by the device, not the receiver");
        let bat = s.def.command("battery_level").unwrap();
        let out = HidppDialect.exec(&mock, s.def.transaction_id, bat.class, bat.id, 0, &bat.args).unwrap();
        assert_eq!((u32::from(out[1]) * 100 + 127) / 255, 50);
        let sent = mock.writes.lock().unwrap();
        assert_eq!(sent[0][1], 0x01, "slot 1 asked first");
        assert!(sent[1..].iter().all(|w| w[1] == 0x02), "everything after addresses slot 2");
    }

    #[test]
    fn a_receiver_with_nothing_awake_is_not_adopted_yet() {
        let ping_fn = func_swid(IROOT_FN_GET_PROTOCOL);
        let errs = (1..=6).map(|slot| vec![0x10, slot, ERR_HIDPP10, IROOT_FEATURE, ping_fn, 0x09, 0x00]).collect();
        let mock = MockHidpp::with_replies(errs);
        let ctx = crate::synth::SynthCtx { pid: 0xC548, ..hidpp_ctx("") };
        assert!(HidppDialect.probe(&mock, &ctx).is_none());
        assert_eq!(mock.writes.lock().unwrap().len(), 6, "one ping per slot");
    }

    /// A minimal hidpp-tagged `DeviceDef` with a chosen control usage pair (`feature_report_len` is
    /// deliberately 0 — meaningless for HID++). `vendor_id` 1133 = 0x046D.
    fn hidpp_def(usage_page: u16, usage: u16) -> crate::registry::DeviceDef {
        let text = format!(
            "name = \"L\"\ncodename = \"l\"\ndialect = \"hidpp\"\nvendor_id = 1133\ntransaction_id = 0\n\
             [[modes]]\nname = \"default\"\nproduct_id = 1\n\
             [control_interface]\nusage_page = {usage_page}\nusage = {usage}\nfeature_report_len = 0\n\
             [commands]\n"
        );
        toml::from_str(&text).expect("minimal hidpp test def parses")
    }

    #[test]
    fn matches_control_rides_shape_plus_usage_not_feature_len() {
        // HID++ control matching = claims() (VID + 20-byte LONG output shape) AND the stored usage pair;
        // the feature_report_len is meaningless. The usage pair is what disambiguates a receiver's
        // several HID++-shaped collections — right shape, wrong usage is a SIBLING pipe, not control.
        let def = hidpp_def(0x0001, 0x0002);
        let pipe = |up: u16, us: u16, out: u16, inp: u16| HidDeviceInfo {
            vid: HIDPP_VID,
            pid: 0,
            usage_page: up,
            usage: us,
            feature_len: 0,
            input_len: inp,
            output_len: out,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: DevicePath::from_str_for_tests("x"),
            product: String::new(),
        };
        assert!(
            def.matches_control(&pipe(0x0001, 0x0002, LONG_LEN as u16, LONG_LEN as u16)),
            "Logitech + bidirectional 20-byte shape + matching usage = the control pipe"
        );
        assert!(
            !def.matches_control(&pipe(0x000c, 0x0001, LONG_LEN as u16, LONG_LEN as u16)),
            "right report SHAPE but a different usage = a sibling collection, not control"
        );
        assert!(
            !def.matches_control(&pipe(0x0001, 0x0002, 7, 20)),
            "matching usage but a short-only output shape = not claimed at all"
        );
    }

    #[test]
    fn interested_widens_to_any_logitech() {
        assert!(HidppDialect.interested(&info(HIDPP_VID, 64, 64)), "any Logitech pipe → interested");
        assert!(HidppDialect.interested(&info(HIDPP_VID, 0, 0)));
        assert!(!HidppDialect.interested(&info(0x1532, 91, 0)), "non-Logitech vendor → not ours");
    }

    /// A HID++ ctx shaped like a live Logitech mouse pipe.
    fn hidpp_ctx(product: &str) -> crate::synth::SynthCtx {
        crate::synth::SynthCtx {
            vid: HIDPP_VID,
            pid: 0xC088,
            usage_page: 0x0001,
            usage: 0x0002,
            feature_len: 0, // HID++ has no feature reports; matching rides claims()
            product: String::from(product),
            keyboard: false,
        }
    }

    #[test]
    fn probe_synthesizes_a_hidpp_def_and_battery_round_trips() {
        use crate::registry::DefOrigin;
        // Scripted: 2.0 ping, battery feature idx 6, DPI feature idx 7, then a battery reply for the
        // exec below (the mock inbox is FIFO — probe drains the first three, exec drains the fourth).
        let mock = MockHidpp::with_replies(vec![
            frame(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, PING_TOKEN]), // getProtocolVersion → 4.2
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x1004) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x06]),                   // getFeature(0x1000) → idx 6
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x2202) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x07]),                   // getFeature(0x2201) → idx 7
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x0005) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x8081) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x8071) → absent
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),                   // getFeature(0x8070) → absent
            frame(&[0x11, 0xFF, 0x06, func_swid(FN_GET_BATTERY_STATUS), 85]), // battery: 85%
        ]);
        let s = HidppDialect
            .probe(&mock, &hidpp_ctx("Logitech G Pro"))
            .expect("a valid 2.0 pipe synthesizes Some");
        let d = &s.def;
        assert_eq!(d.dialect, "hidpp", "def tagged with the synthesizing dialect");
        assert_eq!(d.origin, DefOrigin::Auto, "synthesized ⇒ Auto");
        assert_eq!(d.name, "Logitech G Pro");
        // The battery command carries the resolved feature index + the reshape tag at args[0].
        let bat = d.command("battery_level").expect("battery command synthesized");
        assert_eq!(bat.class, 0x06, "class = resolved battery feature index");
        assert_eq!(bat.id, FN_GET_BATTERY_STATUS);
        assert_eq!(bat.args.first().copied(), Some(RESHAPE_BATTERY), "reshape tag 0x01 at args[0]");
        // DPI likewise; and NO setters (read-only until hardware verification exists).
        assert_eq!(d.command("dpi").map(|c| c.class), Some(0x07), "class = resolved DPI feature index");
        assert!(d.command("set_dpi").is_none(), "no DPI setter synthesized");
        assert!(d.command("set_brightness").is_none(), "no setters at all");
        assert!(d.lighting.is_none(), "no lighting block");
        // Battery round-trip THROUGH the synthesized def: exec the spec, then decode args[1] with
        // capability::battery_percent's exact math ((raw*100+127)/255) — it must recover the 85%.
        let out = HidppDialect
            .exec(&mock, d.transaction_id, bat.class, bat.id, bat.size, &bat.args)
            .expect("battery reply reshapes");
        let pct = (u32::from(out[1]) * 100 + 127) / 255;
        assert_eq!(pct, 85, "reshaped args[1] decodes back to the reported 85%");
    }

    #[test]
    fn probe_returns_none_when_the_pipe_never_answers() {
        // Empty inbox: read_input bails every drain window, so the ping never resolves → not ours.
        let mock = MockHidpp::with_replies(vec![]);
        assert!(
            HidppDialect.probe(&mock, &hidpp_ctx("")).is_none(),
            "no ping reply → not a HID++ 2.0 pipe → None"
        );
    }

    #[test]
    fn emitted_hidpp_toml_round_trips_with_the_dialect_tag() {
        use crate::registry::DeviceDef;
        // Probe (no exec this time, so three replies suffice), emit, and parse the file back.
        let mock = MockHidpp::with_replies(vec![
            frame(&[0x11, 0xFF, 0x00, 0x1C, 0x04, 0x02, PING_TOKEN]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x06]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x07]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
            frame(&[0x11, 0xFF, 0x00, 0x0C, 0x00]),
        ]);
        let s = HidppDialect.probe(&mock, &hidpp_ctx("Logitech G Pro")).unwrap();
        let text = crate::synth::emit_toml(&s);
        let mut parsed: DeviceDef = toml::from_str(&text)
            .unwrap_or_else(|e| panic!("emitted hidpp TOML must parse: {e}\n---\n{text}"));
        // `origin` is a serde-skipped LOAD fact (a bare parse defaults Builtin) — reconcile it like
        // synth's own round-trip tests before the equality; the FILE content is what's lossless.
        parsed.origin = s.def.origin.clone();
        assert_eq!(parsed.dialect, "hidpp", "the non-razer dialect tag survives the round-trip");
        assert_eq!(parsed, s.def, "emit → parse must be lossless for a hidpp def");
    }

    #[test]
    fn padded_short_reports_require_an_explicit_transport_envelope() {
        let mut reply = frame(&[0x10, 0xFF, 7, func_swid(2), 0, 3, 0x20]);
        reply[7..].fill(0xA5);
        let exact = MockHidpp::with_replies(vec![reply.clone()]);
        assert!(HidppDialect.exec(&exact, 0, 7, 2, 0, &[RESHAPE_DPI]).is_err());

        let mut padded = MockHidpp::with_replies(vec![reply.clone(), reply]);
        padded.padded = true;
        let dpi = HidppDialect.exec(&padded, 0, 7, 2, 0, &[RESHAPE_DPI]).unwrap();
        assert_eq!(&dpi[1..5], &[3, 0x20, 3, 0x20]);
        let raw = HidppDialect.exec(&padded, 0, 7, 2, 0, &[RESHAPE_NONE]).unwrap();
        assert_eq!(&raw[..3], &[0, 3, 0x20]);
        assert!(raw[3..].iter().all(|b| *b == 0), "OS envelope bytes are not protocol payload");

        let mut probe = MockHidpp::with_replies(vec![
            frame(&[0x10, 0xFF, 0, 0x1C, 2, 0, PING_TOKEN]),
            frame(&[0x10, 0xFF, 0, 0x0C, 0, 0, 0]),
            frame(&[0x10, 0xFF, 0, 0x0C, 6, 0, 0]),
            frame(&[0x10, 0xFF, 0, 0x0C, 0, 0, 0]),
            frame(&[0x10, 0xFF, 0, 0x0C, 7, 0, 0]),
        ]);
        probe.padded = true;
        let report = probe_report(&probe).unwrap();
        assert_eq!(report.battery_feature, Some(6));
        assert_eq!(report.dpi_feature, Some(7));

        // Non-HID++ report IDs are rejected even when output_len/input_len match 20 bytes.
        let mut wrong_ids = info(HIDPP_VID, 20, 20);
        wrong_ids.output_reports.insert(0x01, 20);
        wrong_ids.input_reports.insert(0x01, 20);
        assert!(!HidppDialect.claims(&wrong_ids), "non-0x11/0x10/0x12 report ids must not be claimed");

        let mut custom_very_long = info(HIDPP_VID, 20, 48);
        custom_very_long.output_reports.insert(REPORT_ID_LONG, 20);
        custom_very_long.input_reports.insert(REPORT_ID_VERY_LONG, 48);
        assert!(HidppDialect.claims(&custom_very_long), "descriptor-defined 0x12 48B report must be claimed");

        // Descriptor-defined non-64B (e.g. 48B or 128B) 0x12 reply decodes cleanly.
        struct CustomVeryLong(Mutex<VecDeque<Vec<u8>>>, usize);
        impl Transport for CustomVeryLong {
            fn set_feature(&self, _: &[u8]) -> Result<()> { bail!("no feature") }
            fn get_feature(&self, _: &mut [u8]) -> Result<usize> { bail!("no feature") }
            fn write_output(&self, _: &[u8]) -> Result<()> { Ok(()) }
            fn read_input(&self, buf: &mut [u8], _: u32) -> Result<usize> {
                let f = self.0.lock().unwrap().pop_front().ok_or_else(|| anyhow::anyhow!("empty"))?;
                let n = f.len().min(buf.len());
                buf[..n].copy_from_slice(&f[..n]);
                Ok(n)
            }
            fn input_report_max_len(&self) -> usize { self.1 }
            fn input_report_len(&self, id: u8) -> Option<usize> { (id == REPORT_ID_VERY_LONG).then_some(self.1) }
        }
        for len in [48usize, 128usize] {
            let mut reply = vec![0u8; len];
            reply[..5].copy_from_slice(&[REPORT_ID_VERY_LONG, DEVICE_INDEX, 0x06, func_swid(1), 72]);
            let t = CustomVeryLong(Mutex::new(VecDeque::from([reply])), len);
            let out = HidppDialect.exec(&t, 0, 6, 1, 0, &[RESHAPE_UNIFIED_BATTERY]).unwrap();
            assert_eq!((u32::from(out[1]) * 100 + 127) / 255, 72);
        }
    }

    #[test]
    fn reply_matching_requires_a_complete_report_for_its_id() {
        let mut short = [0u8; SHORT_LEN as usize];
        short[..4].copy_from_slice(&[REPORT_ID_SHORT, DEVICE_INDEX, 7, func_swid(2)]);
        assert!(valid_report_shape(&short));
        assert!(matches_reply(&short, DEVICE_INDEX, 7, 2));
        assert!(!matches_reply(&short[..SHORT_LEN as usize - 1], DEVICE_INDEX, 7, 2));

        let mut long = [0u8; LONG_LEN];
        long[..4].copy_from_slice(&[REPORT_ID_LONG, DEVICE_INDEX, 7, func_swid(2)]);
        assert!(valid_report_shape(&long));
        assert!(matches_reply(&long, DEVICE_INDEX, 7, 2));
        assert!(!matches_reply(&long[..LONG_LEN - 1], DEVICE_INDEX, 7, 2));
        assert!(!matches_reply(&long[..4], DEVICE_INDEX, 7, 2));

        let truncated_error = [REPORT_ID_LONG, DEVICE_INDEX, ERR_HIDPP20, 0, 0, 9];
        assert_eq!(error_for(&truncated_error, DEVICE_INDEX, 0, 0), None);
    }

    // ---- Property tests (EXPERIMENTAL dialect — see module doc: spec-implemented, zero
    // hardware verification). These properties pin the STRUCTURAL contracts that follow from the
    // code as written — reshape's `.unwrap_or(0)`/`.get(..)` semantics, the fixed 80-byte output
    // shape, the length guards on `error_for`/`matches_reply`, and the wire-length constants —
    // not the truth of the underlying Logitech spec, which nothing here can hardware-verify.
    mod props {
        use super::*;
        use proptest::prelude::*;

        fn cfg() -> ProptestConfig {
            ProptestConfig { cases: 256, ..ProptestConfig::default() }
        }

        proptest! {
            #![proptest_config(cfg())]

            /// (a) `reshape` never panics for ANY tag and ANY payload length 0..64, and its output
            /// is always exactly the documented 80-byte arg-layout shape (fixed-size array, so this
            /// is really pinning "no panic" — the shape is a compile-time fact of the return type,
            /// restated here so a future signature change trips the test).
            #[test]
            fn reshape_never_panics_on_arbitrary_payloads(
                tag in any::<u8>(),
                payload in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let out = reshape(tag, &payload);
                prop_assert_eq!(out.len(), 80, "reshape's documented arg-layout shape is fixed at 80 bytes");
            }

            /// (b) RESHAPE_BATTERY structural contract (hidpp.rs:237-238): a payload with NO byte
            /// at index 0 (`payload.first().copied().unwrap_or(0)`) must decode as pct=0, i.e.
            /// `out[1] == 0` — the "empty payload reads as unknown/0%" default, never a garbage
            /// byte borrowed from elsewhere. Whenever a first byte DOES exist, out[1] is exactly
            /// the documented `(pct*255+50)/100` scale-up, clamped to 255 (pct is a raw u8 so the
            /// clamp is unreachable in practice, but the property pins the formula regardless).
            #[test]
            fn battery_reshape_truncated_payload_yields_zero_not_garbage(
                payload in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let out = reshape(RESHAPE_BATTERY, &payload);
                let expected = match payload.first().copied() {
                    None => 0u8,
                    Some(pct) => ((u32::from(pct) * 255 + 50) / 100).min(255) as u8,
                };
                prop_assert_eq!(out[1], expected);
                // Every other byte of the 80-byte output stays untouched-zero — RESHAPE_BATTERY
                // writes ONLY out[1] (hidpp.rs:238).
                prop_assert!(out[0] == 0 && out[2..].iter().all(|&b| b == 0));
            }

            /// (b) RESHAPE_DPI structural contract (hidpp.rs:244-249): `payload.get(1)`/`get(2)`
            /// each `.unwrap_or(0)` independently — a payload too short to hold byte 1 and/or byte 2
            /// must decode those fields as 0, NOT borrow an adjacent byte (e.g. a 1-byte payload
            /// must NOT let payload[0] leak into the "hi" slot). The single DPI value is always
            /// mirrored identically onto both X (out[1..3]) and Y (out[3..5]).
            #[test]
            fn dpi_reshape_truncated_payload_yields_zeroed_fields_not_adjacent_bytes(
                payload in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let out = reshape(RESHAPE_DPI, &payload);
                let hi = payload.get(1).copied().unwrap_or(0);
                let lo = payload.get(2).copied().unwrap_or(0);
                prop_assert_eq!([out[1], out[2], out[3], out[4]], [hi, lo, hi, lo]);
                prop_assert_eq!(out[0], 0, "the reshape tag slot is never populated by RESHAPE_DPI");
            }
            /// (b) RESHAPE_NONE (and any unrecognized tag — the `_` arm, hidpp.rs:251-255): the raw
            /// payload is copied left-aligned into out[0..], truncated to 80 bytes, with everything
            /// past the payload's length left zeroed. Covers both the documented RESHAPE_NONE tag
            /// and arbitrary unknown tags, since they share the same `_` arm.
            #[test]
            fn none_and_unknown_tag_reshape_copies_payload_left_aligned_and_zero_pads(
                tag in any::<u8>().prop_filter(
                    "not a recognized tag",
                    |t| ![
                        RESHAPE_BATTERY,
                        RESHAPE_DPI,
                        RESHAPE_DPI_XY,
                        RESHAPE_UNIFIED_BATTERY,
                        RESHAPE_BATTERY_VOLTAGE,
                    ]
                    .contains(t),
                ),
                payload in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let out = reshape(tag, &payload);
                let n = payload.len().min(80);
                prop_assert_eq!(&out[..n], &payload[..n]);
                prop_assert!(out[n..].iter().all(|&b| b == 0), "bytes past the payload stay zero-padded");
            }

            /// (c) `error_for`/`matches_reply` accept only complete HID++ report shapes:
            /// short 0x10 reports are 7 bytes and long 0x11 reports are 20 bytes. Arbitrary
            /// slices must remain length-safe and cannot be mistaken for a complete reply.
            #[test]
            fn error_for_and_matches_reply_are_length_safe(
                full in proptest::collection::vec(any::<u8>(), 0..24),
                cut_at in 0usize..24,
                feature_idx in any::<u8>(),
                fn_id in any::<u8>(),
            ) {
                let cut = cut_at.min(full.len());
                let buf = &full[..cut];

                let ec = error_for(buf, DEVICE_INDEX, feature_idx, fn_id); // must not panic

                let mr = matches_reply(buf, DEVICE_INDEX, feature_idx, fn_id); // must not panic
                if !valid_report_shape(buf) {
                    prop_assert_eq!(ec, None, "truncated or overlong frames are not error reports");
                    prop_assert!(!mr, "truncated or overlong frames are not normal replies");
                }
            }

            /// (d) Golden-consistency: `build_long` for ARBITRARY feature/fn/params never exceeds
            /// [`LONG_LEN`] — the wire limit this dialect always frames to (module doc: "We frame
            /// everything as LONG reports"). Params past the 16-byte body are silently dropped
            /// (hidpp.rs:153-157: `if 4 + i < LONG_LEN`), never overflowing the frame or panicking,
            /// for a params slice of ANY length. Also pins SHORT_LEN <= LONG_LEN, the ordering the
            /// module doc's frame table asserts (7-byte short, 20-byte long).
            #[test]
            fn build_long_request_never_exceeds_the_long_wire_limit(
                feature_idx in any::<u8>(),
                fn_id in any::<u8>(),
                params in proptest::collection::vec(any::<u8>(), 0..64),
            ) {
                let req = build_long(DEVICE_INDEX, feature_idx, fn_id, &params);
                prop_assert_eq!(req.len(), LONG_LEN, "build_long's frame is pinned at the LONG_LEN wire limit");
                prop_assert!((SHORT_LEN as usize) <= LONG_LEN, "SHORT_LEN must never exceed LONG_LEN");
                // Header bytes are exactly as build_long documents, for every input.
                prop_assert_eq!(req[0], REPORT_ID_LONG);
                prop_assert_eq!(req[1], DEVICE_INDEX);
                prop_assert_eq!(req[2], feature_idx);
                prop_assert_eq!(req[3], func_swid(fn_id));
            }
        }
    }

    #[test]
    #[allow(clippy::vec_init_then_push)]
    fn enumerate_features_builds_complete_table_and_reads_typed_facets() {
        #[allow(clippy::vec_init_then_push)]
        let mut replies = Vec::new();
        // 1. IRoot.getFeature(0x0001 FEATURE_SET) -> index 1
        replies.push(build_long(DEVICE_INDEX, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &[1, 0, 0]));
        // 2. IFeatureSet.getCount() -> 4 features
        replies.push(build_long(DEVICE_INDEX, 1, FN_FEATURE_SET_COUNT, &[4]));
        // 3..6. IFeatureSet.getFeatureID(1..=4)
        replies.push(build_long(DEVICE_INDEX, 1, FN_FEATURE_SET_ID, &[0x00, 0x01, 0x00, 0x01]));
        replies.push(build_long(DEVICE_INDEX, 1, FN_FEATURE_SET_ID, &[0x10, 0x04, 0x00, 0x01]));
        replies.push(build_long(DEVICE_INDEX, 1, FN_FEATURE_SET_ID, &[0x22, 0x01, 0x00, 0x02]));
        replies.push(build_long(DEVICE_INDEX, 1, FN_FEATURE_SET_ID, &[0x80, 0x60, 0x00, 0x00]));
        // 7. UnifiedBattery getStatus -> 82%, charging=1
        replies.push(build_long(DEVICE_INDEX, 2, FN_UNIFIED_GET_STATUS, &[82, 4, 1]));
        // 8. AdjustableDPI setSensorDpi(0, 1600) ack
        replies.push(build_long(DEVICE_INDEX, 3, FN_SET_SENSOR_DPI, &[0, 0x06, 0x40]));
        // 9. AdjustableDPI read-back getSensorDpi(0) -> 1600 (default 800)
        replies.push(build_long(DEVICE_INDEX, 3, FN_GET_SENSOR_DPI, &[0, 0x06, 0x40, 0x03, 0x20]));
        // 10. ReportRate setReportRate(1ms = 1000Hz) ack
        replies.push(build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_SET, &[1]));
        // 11. ReportRate read-back getReportRate -> 1ms
        replies.push(build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_GET, &[1]));

        let mock = MockHidpp { writes: Mutex::new(Vec::new()), inbox: Mutex::new(replies.into_iter().map(|r| r.to_vec()).collect()), padded: false };
        let table = enumerate_features(&mock, DEVICE_INDEX).expect("feature table");
        assert_eq!(table.index_of(FEATURE_UNIFIED_BATTERY), Some(2));
        assert_eq!(table.index_of(FEATURE_ADJUSTABLE_DPI), Some(3));
        assert_eq!(table.index_of(FEATURE_REPORT_RATE), Some(4));
        assert!(table.known_summary().contains(&"unified-battery"));
        assert!(table.known_summary().contains(&"report-rate"));

        let batt = read_battery(&mock, DEVICE_INDEX, &table).expect("battery");
        assert_eq!(batt, BatteryReading { percent: 82, charging: true, voltage_mv: None });

        let dpi = write_dpi(&mock, DEVICE_INDEX, &table, 0, 1600, 1600).expect("write dpi");
        assert_eq!(dpi, DpiReading { x: 1600, y: 1600, default_x: Some(800), default_y: Some(800) });

        let hz = write_report_rate_hz(&mock, DEVICE_INDEX, &table, 1000).expect("write hz");
        assert_eq!(hz, 1000);
    }

    #[test]
    #[allow(clippy::vec_init_then_push)]
    fn enumerate_receiver_slots_discovers_multiple_paired_devices() {
        let err_for_slot = |slot: u8| {
            let mut f = [0u8; LONG_LEN];
            f[0] = REPORT_ID_LONG;
            f[1] = slot;
            f[2] = ERR_HIDPP10;
            f[3] = IROOT_FEATURE;
            f[4] = func_swid(IROOT_FN_GET_PROTOCOL);
            f[5] = 0x09; // RESOURCE_ERROR (empty slot)
            f.to_vec()
        };
        #[allow(clippy::vec_init_then_push)]
        let mut replies: Vec<Vec<u8>> = Vec::new();
        // Slot 1: live HID++ 4.5 device, no name feature, 1 feature (UnifiedBattery)
        replies.push(build_long(1, IROOT_FEATURE, IROOT_FN_GET_PROTOCOL, &[4, 5, PING_TOKEN]).to_vec());
        replies.push(build_long(1, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &[0]).to_vec()); // no name
        replies.push(build_long(1, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &[1]).to_vec()); // FEATURE_SET at 1
        replies.push(build_long(1, 1, FN_FEATURE_SET_COUNT, &[1]).to_vec());
        replies.push(build_long(1, 1, FN_FEATURE_SET_ID, &[0x10, 0x04, 0, 1]).to_vec());
        // Slot 2: empty
        replies.push(err_for_slot(2));
        // Slot 3: live HID++ 4.2 device, no name, no FEATURE_SET
        replies.push(build_long(3, IROOT_FEATURE, IROOT_FN_GET_PROTOCOL, &[4, 2, PING_TOKEN]).to_vec());
        replies.push(build_long(3, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &[0]).to_vec());
        replies.push(build_long(3, IROOT_FEATURE, IROOT_FN_GET_FEATURE, &[0]).to_vec());
        // Slots 4, 5, 6: empty
        replies.push(err_for_slot(4));
        replies.push(err_for_slot(5));
        replies.push(err_for_slot(6));

        let mock = MockHidpp { writes: Mutex::new(Vec::new()), inbox: Mutex::new(replies.into()), padded: false };
        let paired = enumerate_receiver_slots(&mock);
        assert_eq!(paired.len(), 2);
        assert_eq!(paired[0].slot, 1);
        assert_eq!((paired[0].major, paired[0].minor), (4, 5));
        assert!(paired[0].features.as_ref().is_some_and(|f| f.supports(FEATURE_UNIFIED_BATTERY)));
        assert_eq!(paired[1].slot, 3);
        assert_eq!((paired[1].major, paired[1].minor), (4, 2));
    }
    #[test]
    fn hidpp_backend_drives_protocol_agnostic_capability_trait() {
        use crate::facet::CapabilityBackend;
        let replies = vec![
            // UnifiedBattery getStatus -> 91%, not charging
            build_long(DEVICE_INDEX, 2, FN_UNIFIED_GET_STATUS, &[91, 4, 0]).to_vec(),
            // ExtendedAdjustableDPI setSensorDpi(0, 1200, 1600) ack + read-back
            build_long(DEVICE_INDEX, 3, FN_EXTENDED_SET_SENSOR_DPI, &[0, 0x04, 0xB0, 0x06, 0x40]).to_vec(),
            build_long(DEVICE_INDEX, 3, FN_EXTENDED_GET_SENSOR_DPI, &[0, 0x04, 0xB0, 0x03, 0x20, 0x06, 0x40, 0x03, 0x20]).to_vec(),
            // ReportRate setReportRate(2ms = 500Hz) ack + read-back
            build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_SET, &[2]).to_vec(),
            build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_GET, &[2]).to_vec(),
        ];
        let mock = MockHidpp::with_replies(replies);
        let backend = HidppBackend {
            transport: &mock,
            index: DEVICE_INDEX,
            name: Some("Logitech G PRO X SUPERLIGHT".into()),
            features: FeatureTable {
                entries: vec![
                    FeatureEntry { id: FEATURE_UNIFIED_BATTERY, index: 2, flags: 0, version: 1 },
                    FeatureEntry { id: FEATURE_EXTENDED_DPI, index: 3, flags: 0, version: 0 },
                    FeatureEntry { id: FEATURE_REPORT_RATE, index: 4, flags: 0, version: 0 },
                ],
            },
            sensor: 0,
        };
        let dyn_dev: &dyn CapabilityBackend = &backend;
        let desc = dyn_dev.describe();
        assert_eq!(desc.dialect, "hidpp");
        assert!(desc.capabilities.contains(&"extended-dpi-xy"));
        let batt = dyn_dev.read_battery().expect("battery");
        assert_eq!((batt.percent, batt.charging), (91, false));
        let dpi = dyn_dev.write_dpi_verified(1200, 1600).expect("verified X/Y DPI");
        assert_eq!((dpi.x, dpi.y), (1200, 1600));
        assert_eq!(dyn_dev.write_polling_verified(500).expect("verified 500Hz"), 500);
    }



    #[test]
    fn write_dpi_rejects_invalid_bounds_and_asymmetric_xy_on_2201() {
        let mock = MockHidpp::with_replies(vec![]);
        let features = FeatureTable {
            entries: vec![FeatureEntry { id: FEATURE_ADJUSTABLE_DPI, index: 3, flags: 0, version: 0 }],
        };
        assert!(write_dpi(&mock, DEVICE_INDEX, &features, 0, 0, 800).is_err());
        assert!(write_dpi(&mock, DEVICE_INDEX, &features, 0, 800, 0).is_err());
        assert!(write_dpi(&mock, DEVICE_INDEX, &features, 0, u16::MAX, 800).is_err());
        assert!(write_dpi(&mock, DEVICE_INDEX, &features, 0, 800, u16::MAX).is_err());
        assert!(
            write_dpi(&mock, DEVICE_INDEX, &features, 0, 800, 1600).is_err(),
            "0x2201 AdjustableDPI must reject asymmetric X/Y"
        );
    }

    #[test]
    fn write_report_rate_hz_rejects_mismatched_readback() {
        let replies = vec![
            build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_SET, &[1]).to_vec(), // ack 1000Hz (1ms)
            build_long(DEVICE_INDEX, 4, FN_REPORT_RATE_GET, &[2]).to_vec(), // readback says 500Hz (2ms)!
        ];
        let mock = MockHidpp::with_replies(replies);
        let features = FeatureTable {
            entries: vec![FeatureEntry { id: FEATURE_REPORT_RATE, index: 4, flags: 0, version: 0 }],
        };
        assert!(
            write_report_rate_hz(&mock, DEVICE_INDEX, &features, 1000).is_err(),
            "mismatched polling-rate readback must fail verification"
        );
    }

    #[test]
    fn voltage_percent_is_monotone_and_bounded_0_to_100() {
        // Non-full flags (neither 0x80 nor low-3-bit == 1 simultaneously) follow monotone mV curve.
        for flags in [0x00u8, 0x80u8, 0x01u8] {
            let mut prev = 0u32;
            for mv in 2500u16..=5000u16 {
                let pct = voltage_percent(mv, flags);
                assert!(pct <= 100, "voltage_percent({mv}, {flags:#x}) = {pct} > 100");
                assert!(pct >= prev, "non-monotone at {mv}mV: {pct} < {prev}");
                prev = pct;
            }
        }
        // Full-charge flag (bit 7 + status == 1 -> 0x81) reports 100% even at low mV.
        for mv in [2500u16, 3600, 4200] {
            assert_eq!(voltage_percent(mv, 0x81), 100, "full flag 0x81 must report 100% at {mv}mV");
        }
    }
}

#[cfg(test)]
#[path = "hidpp_lighting_tests.rs"]
mod lighting_tests;
