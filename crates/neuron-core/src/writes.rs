// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Device write-completion — verified firmware writes plus host-side remap helpers.
//!
//! Neuron's read side and several setters (DPI/polling/brightness, lighting) already work. This
//! module owns the write primitives that are safe enough to expose: firmware writes are gated
//! device operations (back up -> write to volatile first -> verify round-trip byte-for-byte, per
//! the project's safety gates), while remaps/HyperShift are shaped as host-side
//! [`crate::engine::Rule`] values consumed by the Engine.
//!
//! Scope (the WRITES agent owns this file):
//! * **Button remap** — host-side: produce the [`crate::engine::Rule`] the Engine consumes. The
//!   firmware path is [`crate::buttons`] (`02/0C`). [`set_mouse_button_key`] writes `15/02`, which
//!   reads back through `15/82` but does not change what a key emits (live 2026-07-22 and
//!   2026-09-29); no verb calls it now (the CLI `remap` authors a bind, `neuron button` writes `02/0C`).
//! * **DPI-stage apply** — write the full DPI stage LIST (the cycle), not just the active DPI
//!   (active-stage read = `dpi_stages` class 0x04/0x86; SET = 0x04/0x06, hardware-proven, verified
//!   against the 0x04/0x86 read-back).
//! * **Scroll-stage apply** — write `HyperScroll` wheel stages (class 0x0B; user has two).
//! * **`HyperShift`** — produce software hold-layer rules for the cast/Engine path. No onboard
//!   `HyperShift` Mapping write API is exposed until the firmware layout is proven.
//! * **Sensor/power writes** — expose verified LOD, idle, polling, and Snap Tap helpers. Debounce is
//!   intentionally absent: no opcode/getter has been proven for this hardware yet.
//!
//! ## The gate (every write goes through it)
//! 1. **Driver mode** — Razer gates host control behind `device_mode` 0x03 (00/04 = [0x03,0x00]).
//!    [`ensure_custody`] flips it idempotently; reopening Synapse / power-cycling reverts it.
//! 2. **Volatile first** — write NOSTORE ([`Store::Volatile`], varstore byte 0x00) so nothing is
//!    flashed to onboard memory until a write has proven correct. Persist is opt-in per call.
//! 3. **Read-back verify** — re-read the relevant getter and confirm the bytes we set landed
//!    ([`verify_getter`]). Mirrors `backup::Snapshot::diff` but scoped to the one getter we touched,
//!    because `&Device` already abstracts interface selection (no full multi-iface re-snapshot).
//! 4. **Never the active profile destructively** — DPI/scroll stages and effects target the live
//!    config additively; onboard *profile-slot* writes (true persistence) are out of scope here and
//!    are documented as the follow-up that needs the storage chunk protocol.
//!
//! ## Confidence
//! `set_dpi_stages` SET opcode (0x04/0x06) is **hardware-proven** (Naga V2 Pro, 2026-06;
//! OpenRazer-confirmed `razer_chroma_misc_set_dpi_stages`, PR #1138). It is implemented with the
//! exact read layout (0x04/0x86) inverted and is additionally **verify-gated**: it refuses to claim
//! success unless the read-back against 0x04/0x86 matches. No env gate — the internal read-back is
//! the safety net. `set_scroll_stages` (class 0x0B `HyperScroll`) is the least-proven path and is behind the
//! `hyperscroll-write` feature flag — the byte layout is the best structural reconstruction from
//! the decoded `ScrollWheelStages` export and MUST be confirmed on hardware before trusting it.

use crate::action::Action;
use crate::capability::Store;
use crate::device::Device;
use crate::engine::{Rule, Trigger};
use crate::registry::DeviceDef;
use anyhow::{bail, Result};

// ---------------------------------------------------------------------------------------------
// Process-global WRITES-PAUSE gate (the kill-switch). Mirrors `action::INPUT_ARMED` and
// `hook`'s shared policy carrier: ONE process-wide flag so the GUI's "pause writes" toggle (and
// the CLI `--safe` flag) freeze EVERY device-write path — including the live dispatch loop's
// DPI/scroll/profile intents, which run on a worker thread that has no view of the GUI `Runtime`.
// Default = NOT paused (writes allowed). Reads are always safe and never gated.
// ---------------------------------------------------------------------------------------------

/// Pause (or un-pause) ALL device writes process-wide — the "pause writes" kill-switch. When
/// paused, [`writes_paused`] returns true and every write-driving entry point (the live daemon's
/// DPI/scroll/profile intents, perf-panel ops) should refuse with a `[writes paused]` status
/// rather than touching the device. Reads are unaffected. Idempotent.
pub fn set_writes_paused(paused: bool) {
    crate::safety::set_writes_paused(paused);
}

/// Whether device writes are currently paused process-wide (the kill-switch). The live dispatch
/// path (CLI daemon + GUI worker) checks this before any device write so the GUI/`--safe` toggle
/// freezes the headline live remaps too — not just the GUI config panels.
#[must_use]
pub fn writes_paused() -> bool {
    crate::safety::writes_paused()
}

// ---------------------------------------------------------------------------------------------
// The gate primitives (shared by every write below).
// ---------------------------------------------------------------------------------------------

/// Device-mode getter/setter codes — the ONE home of the device-mode opcode; every mode switch
/// (`ensure_custody`, the CLI `mode` verb, macro-key arming, lighting's take-control) routes through
/// [`set_device_mode`] and these consts. (Verified live: `mode driver` flips 00/04=[0x03,0x00];
/// lighting/DPI writes only land in driver mode.)
pub const CLASS_DEVICE_MODE: u8 = 0x00;
pub const ID_DEVICE_MODE_GET: u8 = 0x84;
pub const ID_DEVICE_MODE_SET: u8 = 0x04;
const DRIVER_MODE: u8 = 0x03;
const NORMAL_MODE: u8 = 0x00;

/// The raw device-mode switch: `(class 0x00, id 0x04, size 0x02, args [mode, 0x00])`. This is
/// [`ensure_custody`]'s unconditional building block (no read-first guard — that's `ensure_custody`'s
/// job), exported so the CLI's explicit `neuron mode` verb and the app's macro-key arming don't
/// re-derive the opcode. Returns the device's reply body. driver=0x03, hardware=0x00.
///
/// TEARDOWN must NOT call this directly — use [`Device::release_custody`](crate::device::Device::release_custody)
/// (dialect-routed), so a non-razer family can't be handed a razer-framed mode packet. This raw form
/// is for the RAZER-EXPLICIT paths only (`ensure_custody`, the CLI `mode` verb).
pub fn set_device_mode(d: &Device, mode: u8) -> Result<[u8; 80]> {
    set_device_mode_for(d, mode, crate::safety::WriteClass::HardwareConfig)
}

/// [`set_device_mode`] tagged with the caller's [`WriteClass`](crate::safety::WriteClass) so
/// volatile lighting custody flips remain permitted when `allow_lighting` is true under
/// `enterprise_restricted()`.
pub(crate) fn set_device_mode_for(
    d: &Device,
    mode: u8,
    class: crate::safety::WriteClass,
) -> Result<[u8; 80]> {
    crate::safety::gate_write(class, Some(d.def.vendor_id))?;
    if refuses_mode_writes(&d.def) {
        bail!("{} never takes device-mode writes", d.def.name);
    }
    d.exec_classed_tx(
        d.def.transaction_id,
        CLASS_DEVICE_MODE,
        ID_DEVICE_MODE_SET,
        0x02,
        &[mode, 0x00],
        class,
    )
}

/// Razer Tartarus Pro: it resets when it receives a device-mode write (`razerkbd_driver.c`
/// L6072-L6079 @cd5c4243).
const MODE_WRITE_RESETS: &[u16] = &[0x0244];

/// Devices neuron must never send a device-mode write: the Tartarus Pro, which resets on one, and
/// every Blade laptop keyboard, which openrazer never switches (`razer_set_device_mode` returns
/// early for laptops, `razerkbd_driver.c` L536-L543 @cd5c4243). They are painted in the mode they
/// are in.
#[must_use]
pub fn refuses_mode_writes(def: &crate::registry::DeviceDef) -> bool {
    def.modes.iter().any(|m| {
        (def.vendor_id == crate::dialect::RAZER_VID && MODE_WRITE_RESETS.contains(&m.product_id))
            || crate::atlas::lookup(def.vendor_id, m.product_id).is_some_and(crate::atlas::Keyboard::is_laptop)
    })
}

/// Put the device in the mode its [`Custody`](crate::registry::Custody) policy needs for host
/// writes, before a write. `Driver` devices only honour writes in driver mode, so they are flipped
/// there; `Firmware` devices take every write in normal mode, so one left in driver mode is
/// returned to normal. Idempotent. Returns the prior mode byte so a caller can restore it.
///
/// Best-effort by design: if the mode getter doesn't answer (e.g. an asleep wireless mouse) a
/// `Driver` device still gets the SET, because that is exactly what Synapse does on every command
/// burst; a `Firmware` device is left alone.
pub fn ensure_custody(d: &Device) -> u8 {
    let prior = d.exec_dynamic(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, 0x02, &[]).ok().map(|a| a[0]);
    if refuses_mode_writes(&d.def) {
        return prior.unwrap_or(0);
    }
    match d.def.custody() {
        crate::registry::Custody::Driver if prior != Some(DRIVER_MODE) => {
            let _ = set_device_mode(d, DRIVER_MODE);
        }
        crate::registry::Custody::Firmware if prior == Some(DRIVER_MODE) => {
            let _ = set_device_mode_for(d, NORMAL_MODE, crate::safety::WriteClass::BlackoutOrRelease);
        }
        _ => {}
    }
    prior.unwrap_or(0)
}

/// Read the device's CURRENT device-mode byte (0x00 = hardware/firmware, 0x03 = driver) WITHOUT
/// changing it — the read-only sibling of [`ensure_custody`] (which flips). `None` when the getter
/// doesn't answer (asleep link). (Formerly the wake-reconcile gated on this — a "driver mode owns the
/// wake" assumption the 2026-07-07 trap DISPROVED, since a NORMAL-mode wake restored stale volatile
/// state too; the reconcile is now disagreement-gated and mode-independent, see
/// [`reconcile_volatile_with_persisted`].)
#[must_use]
pub fn device_mode(d: &Device) -> Option<u8> {
    d.exec_dynamic(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, 0x02, &[])
        .ok()
        .map(|a| a[0])
}

/// Is the device CURRENTLY held in DRIVER mode? A read-only gate (never flips) so callers can scope
/// driver-mode-only duties without leaking [`DRIVER_MODE`]. A getter that doesn't answer reads as
/// `false`. (It NO LONGER gates the wake-reconcile — the 2026-07-07 trap disproved the "driver mode
/// owns the wake" premise — but is kept as the honest read-only mode probe.)
#[must_use]
pub fn is_driver_mode(d: &Device) -> bool {
    mode_is_driver(device_mode(d))
}

/// Does a [`device_mode`] answer say driver mode? `None` (no answer) is not.
#[must_use]
pub fn mode_is_driver(mode: Option<u8>) -> bool {
    mode == Some(DRIVER_MODE)
}

// ---------------------------------------------------------------------------------------------
// DEVICE-SIDE BUTTON REMAP — Razer class 0x15 "set button function" (Synapse-4 family).
//
// Reverse-engineered live on the Naga V2 Pro (2026-07-22). The thumb grid is a hardware keyboard:
// each button emits its key AT THE SOURCE. `15/02 [button_id, type, param]` reassigns a physical
// button so the DEVICE emits the new key directly — one keystroke, no host injection, no
// double-send. This is exactly how Synapse remaps (device-side, volatile), and it composes with
// neuron holding driver mode: the remap stays live while a host keeps the device in driver mode;
// the mouse auto-reverts to its onboard profile when no host is present.
//
// Payload layout (RE'd via the paired `15/82` readback oracle):
//   SET 15/02 [button_id, type, param_len, param...]
//   GET 15/82 [button_id, type] -> [button_id, type, param_len, param...]
// `type` enum (validated live — 0x00 & 0xFF are rejected; 0x01/0x02 accepted):
//   0x01 = mouse button (param = 1-based Button-page index; param_len 1)
//   0x02 = keyboard      (param = RAW HID Keyboard/Keypad usage, e.g. 'g' = 0x0A; param_len 1)
// NB: `param_len` is REQUIRED — a 3-byte `[button, type, usage]` write is mis-parsed as
// `param_len = usage` and maps the button to a null key (emits nothing). Always send the length.
//
// Thumb-grid button ids are 0x40..=0x4B (from the 02/84 button table). At stock they emit the
// keypad 1 2 3 4 5 6 7 8 9 0 - = (usages 0x1E..0x27, 0x2D, 0x2E) in button-id order — the mapping
// used to resolve a captured keypad usage back to its physical button id.
//
// Because the `15/82` getter reads the map back, every write here IS verify-gated (round-trip
// confirmed byte-for-byte) exactly like DPI. Volatile — no onboard slot is exposed to us.
// ---------------------------------------------------------------------------------------------

/// Razer "set button function" command (class 0x15, id 0x02) + its readback getter (0x82). RE'd
/// live; see section header.
pub const CLASS_BUTTON_FUNC: u8 = 0x15;
pub const ID_BUTTON_FUNC_SET: u8 = 0x02;
pub const ID_BUTTON_FUNC_GET: u8 = 0x82;
const BTN_FN_TYPE_MOUSE: u8 = 0x01;
const BTN_FN_TYPE_KEYBOARD: u8 = 0x02;

/// Write one button-function record and confirm it round-trips through the `15/82` getter. `tail`
/// is `[param_len, param...]`; the full SET payload is `[button_id, kind, tail...]`. Errors (never
/// silently trusts) if the device's read-back doesn't echo exactly what we wrote — the same
/// honesty gate as [`verify_getter`], using the button-map's own paired getter.
fn write_button_func(d: &Device, button_id: u8, kind: u8, tail: &[u8]) -> Result<()> {
    let mut payload = Vec::with_capacity(2 + tail.len());
    payload.push(button_id);
    payload.push(kind);
    payload.extend_from_slice(tail);
    d.exec_dynamic(
        CLASS_BUTTON_FUNC,
        ID_BUTTON_FUNC_SET,
        payload.len() as u8,
        &payload,
    )
    .map_err(|e| anyhow::anyhow!("button remap (15/02) not accepted: {e}"))?;
    // Read the map back for this (button, kind): reply = [button, kind, param_len, param...].
    let got = d
        .exec_dynamic(CLASS_BUTTON_FUNC, ID_BUTTON_FUNC_GET, 0x20, &[button_id, kind])
        .map_err(|e| anyhow::anyhow!("button-map read-back (15/82) failed: {e}"))?;
    let end = 2 + tail.len();
    if got[0] != button_id || got[1] != kind || got.get(2..end) != Some(tail) {
        bail!(
            "button remap did not round-trip: wrote button {button_id:#04x} kind {kind:#04x} \
             {tail:02X?}, device holds {:02X?}",
            &got[..end.min(got.len())]
        );
    }
    Ok(())
}

/// Lowest thumb-grid button id (the "1"-position button on the 12-key side plate).
pub const THUMB_BUTTON_BASE: u8 = 0x40;
/// Stock thumb-grid layout: button ids `0x40..=0x4B` emit these HID keyboard usages
/// (`1 2 3 4 5 6 7 8 9 0 - =`) in order. THE reference for (a) mapping a captured keypad usage
/// back to its button id and (b) resetting the grid to a known baseline before applying remaps.
pub const THUMB_STOCK_USAGES: [u8; 12] =
    [0x1E, 0x1F, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2D, 0x2E];

/// Resolve a captured keypad usage (what a *stock* thumb button emits) to its physical button id
/// (`0x40..=0x4B`). `None` if `usage` isn't one of the 12 stock keypad keys — i.e. not a thumb
/// button we can address at the device, so the caller leaves it to host-side dispatch.
#[must_use]
pub fn thumb_button_id_for_usage(usage: u8) -> Option<u8> {
    THUMB_STOCK_USAGES
        .iter()
        .position(|&u| u == usage)
        .map(|i| THUMB_BUTTON_BASE + i as u8)
}

/// Reassign a physical mouse button to emit a keyboard `usage` at the source (type 0x02). Volatile;
/// flips driver mode first. No read-back getter exists for button maps, so success is the command
/// ACK (see section header). Honors the process-wide writes-pause kill-switch.
pub fn set_mouse_button_key(d: &Device, button_id: u8, usage: u8) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    ensure_custody(d);
    write_button_func(d, button_id, BTN_FN_TYPE_KEYBOARD, &[0x01, usage])
}

/// Reassign a physical mouse button to emit a mouse-button `index` (type 0x01, 1-based).
pub fn set_mouse_button_click(d: &Device, button_id: u8, index: u8) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    ensure_custody(d);
    write_button_func(d, button_id, BTN_FN_TYPE_MOUSE, &[0x01, index])
}

/// Restore the whole thumb grid to its stock keypad layout (`1..9 0 - =`). Neuron normalizes the
/// device to this known baseline before applying the user's remaps, so a stale onboard profile
/// (e.g. a leftover Synapse gaming layout) can't shadow the intended bindings. Best-effort per
/// button — the first hard failure aborts and is returned.
pub fn reset_thumb_buttons(d: &Device) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    ensure_custody(d);
    for (i, &usage) in THUMB_STOCK_USAGES.iter().enumerate() {
        write_button_func(d, THUMB_BUTTON_BASE + i as u8, BTN_FN_TYPE_KEYBOARD, &[0x01, usage])?;
    }
    Ok(())
}

/// Does this device speak the class-0x15 button-function protocol? A read-only probe of a known
/// 0x15 getter (the serial, `15/8B`): a successful reply means the Synapse-4 button-map family is
/// present, so device-side remaps are safe to apply. Cheap; call once when arming the live loop.
#[must_use]
pub fn supports_button_remap(d: &Device) -> bool {
    d.exec_dynamic(CLASS_BUTTON_FUNC, 0x8B, 0x20, &[]).is_ok()
}

/// Read a getter back and confirm the bytes we intended to write are present. `expect` is checked
/// against the reply payload starting at `at` (the offset where our written field re-appears in the
/// getter's response). This is the round-trip verify primitive — scoped to one getter because the
/// `&Device` already targets the right control interface.
///
/// Returns the full read-back payload on success (so callers can log / further-inspect), or an
/// error describing the mismatch (the write is then treated as *failed*, never silently trusted).
pub fn verify_getter(
    d: &Device,
    class: u8,
    id: u8,
    size: u8,
    at: usize,
    expect: &[u8],
) -> Result<[u8; 80]> {
    verify_getter_args(d, class, id, size, &[], at, expect)
}

fn verify_getter_args(
    d: &Device,
    class: u8,
    id: u8,
    size: u8,
    req_args: &[u8],
    at: usize,
    expect: &[u8],
) -> Result<[u8; 80]> {
    let got = d
        .exec_dynamic(class, id, size, req_args)
        .map_err(|e| anyhow::anyhow!("read-back of {class:#04x}/{id:#04x} failed: {e}"))?;
    let end = at + expect.len();
    if end > got.len() {
        bail!(
            "read-back of {class:#04x}/{id:#04x} too short ({} bytes) for verify at {at}",
            got.len()
        );
    }
    if &got[at..end] != expect {
        bail!(
            "VERIFY FAILED on {class:#04x}/{id:#04x}: wrote {} but device reports {} (at byte {at}) — write NOT trusted",
            hex_slice(expect),
            hex_slice(&got[at..end]),
        );
    }
    Ok(got)
}

fn hex_slice(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------------
// 1. DPI STAGES — write the full stage table (the cycle).
// ---------------------------------------------------------------------------------------------

/// DPI stage commands. SET = 0x04/0x06, verified against the 0x04/0x86 "active stages" getter —
/// OpenRazer-confirmed (`razer_chroma_misc_set_dpi_stages`, PR #1138): exact inverse of the read
/// layout `[store, active, count, {stage_id, Xhi,Xlo,Yhi,Ylo, 0,0}*]`. (The earlier 0x04/0x02 was a
/// wrong derivation that the device byte-shifted/rejected; 0x86 is the getter that reflects the
/// user's real active stage list, so we verify against it.)
const CLASS_DPI: u8 = 0x04;
const ID_DPI_STAGES_GET: u8 = 0x86;
const ID_DPI_STAGES_SET: u8 = 0x06;
/// The plain active-DPI getter (`0x04/0x85`, reply `[varstore, X_hi, X_lo, Y_hi, Y_lo]`, size 7 —
/// the same command `capability::dpi` reads). The wake-reassert reads the PERSISTED plane of this to
/// copy the onboard DPI back into volatile after a driver-mode wake reverted it.
const ID_DPI_GET: u8 = 0x85;
const DPI_GET_SIZE: u8 = 0x07;
/// The varstore arg that selects the ONBOARD (persisted) plane on a store-aware getter. Reading a
/// stage/DPI getter with `[PERSISTED]` returns the flashed truth (the user's intent — what wake
/// SHOULD have restored), not the volatile plane the wake corrupted.
const PERSISTED: u8 = 0x01;
/// The varstore arg that selects the VOLATILE (live) plane — what the device is ACTING on right now,
/// which a bad wake corrupts. The wake-reconcile reads THIS and compares it to `[PERSISTED]` to decide
/// whether the wake left the two planes disagreeing (and thus whether any heal is owed at all).
const VOLATILE: u8 = 0x00;
/// Read/write payload size for the stage table (matches the registry `dpi_stages` size 0x26 = 38).
const DPI_STAGES_SIZE: u8 = 0x26;
/// Per-stage record stride in the table body: {`stage_id`, `X_hi`, `X_lo`, `Y_hi`, `Y_lo`, 0, 0}.
const DPI_STAGE_STRIDE: usize = 7;

/// One DPI stage as it sits in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpiStage {
    /// X resolution (DPI). Big-endian on the wire.
    pub x: u16,
    /// Y resolution (DPI). Mouse stages are usually symmetric (x == y).
    pub y: u16,
}

impl DpiStage {
    #[must_use]
    pub fn symmetric(dpi: u16) -> Self {
        DpiStage { x: dpi, y: dpi }
    }
}

/// Which stage a table actually lands on, given a requested index.
///
/// The firmware has no say and neither does the caller: an out-of-range request is CLAMPED to the
/// last stage rather than refused. That is one rule, and it has to be one function — the stage
/// writer stamps the resulting DPI as the value the device is about to announce, and if its notion
/// of "active" ever drifted from the payload's, the write would go out unattributed and the wake
/// reconcile would fight it. An empty table has no active stage; callers reject that before here.
fn active_index(stage_count: usize, active_idx: u8) -> usize {
    usize::from(active_idx).min(stage_count.saturating_sub(1))
}

/// Build the DPI-stage SET payload from a stage list and the active index (0-based API).
///
/// Layout (the exact inverse of the proven read at 0x04/0x83):
/// `[varstore, active(1-BASED), count, {stage_id, X_hi, X_lo, Y_hi, Y_lo, 0, 0} * count]`.
/// BOTH `stage_id` and the active byte are 1-based on the wire (Synapse numbers stages 1..=N).
/// PROBED LIVE (Naga V2 Pro, 2026-07-06): an active byte of 0 makes the firmware REJECT the whole
/// write with FAIL — every all-defaults write failed until the byte was 1. The earlier "proven"
/// round-trips happened to carry a nonzero byte, which is how the 0-based encoding slipped
/// through. The buffer is `DPI_STAGES_SIZE` long; unused stage slots stay zero. Pure (no I/O) so
/// the byte construction is unit-testable.
pub fn build_dpi_stages_payload(
    stages: &[DpiStage],
    active_idx: u8,
    store: Store,
) -> Result<Vec<u8>> {
    if stages.is_empty() {
        bail!("refusing to write an empty DPI stage table");
    }
    let max = (DPI_STAGES_SIZE as usize - 3) / DPI_STAGE_STRIDE; // header is [vs, active, count]
    if stages.len() > max {
        bail!(
            "too many DPI stages: {} (device table holds at most {max})",
            stages.len()
        );
    }
    let count = stages.len() as u8;
    let active = active_index(stages.len(), active_idx) as u8;
    let mut buf = vec![0u8; DPI_STAGES_SIZE as usize];
    buf[0] = store.byte();
    buf[1] = active + 1; // 1-based on the wire — 0 is REJECTED by the firmware (probed live)
    buf[2] = count;
    for (i, s) in stages.iter().enumerate() {
        let off = 3 + i * DPI_STAGE_STRIDE;
        buf[off] = (i + 1) as u8; // stage_id, 1-based
        buf[off + 1] = (s.x >> 8) as u8;
        buf[off + 2] = s.x as u8;
        buf[off + 3] = (s.y >> 8) as u8;
        buf[off + 4] = s.y as u8;
        // buf[off + 5], buf[off + 6] reserved = 0
    }
    Ok(buf)
}

/// Decode a DPI stage-table getter reply into the list of X resolutions (the cycle) — the ONE
/// inverse of [`build_dpi_stages_payload`], matching the device layout
/// `[varstore, active_idx, count, {stage_id, X_hi, X_lo, Y_hi, Y_lo, 0, 0} * count]`. Zero-DPI
/// records (empty hardware slots) are skipped and an out-of-range `count` is clamped to what the
/// buffer holds. Pure (slice in, Vec out) so it needs no hardware. Every consumer imports THIS —
/// the terrain survey found three drifted copies (CLI, profile capture, app perf-snapshot).
#[must_use]
pub fn decode_dpi_stages(s: &[u8]) -> Vec<u16> {
    if s.len() < 3 {
        return Vec::new();
    }
    let count = s[2] as usize;
    let mut out = Vec::new();
    for i in 0..count {
        let off = 3 + i * DPI_STAGE_STRIDE; // [id, X_hi, X_lo, Y_hi, Y_lo, 0, 0]
        if off + 2 < s.len() {
            let x = (u16::from(s[off + 1]) << 8) | u16::from(s[off + 2]);
            if x > 0 {
                out.push(x);
            }
        }
    }
    out
}

/// The active stage index (0-based) from a DPI stage-table getter reply, if present. The wire
/// byte is 1-BASED (probed live: the firmware REJECTS a 0 in the setter; the getter echoes the
/// same numbering) — the old raw passthrough marked the WRONG stage as active, one past reality.
/// A wire 0 means "no active stage reported" → None. The companion inverse to [`decode_dpi_stages`].
#[must_use]
pub fn decode_dpi_active(s: &[u8]) -> Option<u8> {
    s.get(1).copied().filter(|&b| b > 0).map(|b| b - 1)
}

/// Read the device's PERSISTED onboard DPI stage table (0x04/0x86, persisted plane) as the X-axis
/// cycle values. Empty on any failure (no getter answer / asleep wireless) — callers treat that as
/// "no onboard cycle known", never an error. This is THE stage source the FEEL page writes and the
/// firmware itself walks in normal mode — so the software `DpiCycle` (the deferred-button duty neuron
/// takes while holding driver-mode custody) reads it too, keeping the button's behaviour identical
/// whichever side of the custody line owns it.
#[must_use]
pub fn read_persisted_dpi_stages(d: &Device) -> Vec<u16> {
    d.exec_dynamic(CLASS_DPI, ID_DPI_STAGES_GET, DPI_STAGES_SIZE, &[PERSISTED])
        .map(|a| decode_dpi_stages(&a))
        .unwrap_or_default()
}

/// Write the full DPI stage table: driver-mode -> write (volatile unless `store` is Persist)
/// -> read-back verify the active index + stage count + every stage's bytes.
///
/// SAFETY / CONFIDENCE: the SET opcode (0x04/0x06) is HARDWARE-PROVEN (Naga V2 Pro round-trip;
/// OpenRazer-confirmed) and verified internally against the 0x04/0x86 read-back — no env gate. The
/// verify step is the safety net: if the device doesn't echo the table we wrote, this returns an
/// error and the table is treated as not applied. Default `store` (Volatile) keeps nothing
/// permanent until a clean round-trip.
/// `cause` is threaded through for the same reason [`crate::capability::set_dpi`] takes one: landing
/// a stage table also lands its ACTIVE stage as the live DPI (firmware behaviour), so this write
/// produces a `05 02` announce exactly like a direct DPI set does. Without attribution here, neuron
/// would see its own stage-table apply come back and try to heal it.
pub fn set_dpi_stages(
    d: &Device,
    stages: &[DpiStage],
    active_idx: u8,
    store: Store,
    cause: crate::dpi_origin::Cause,
) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    // HARDWARE-PROVEN (Naga V2 Pro, 2026-06): SET 0x04/0x06 write + 0x04/0x86 read-back verified
    // live — wrote a 3-stage [400/800/1600] change and the user's real 2-stage [800/30000] back,
    // both round-tripped. Opcode is OpenRazer-confirmed (razer_chroma_misc_set_dpi_stages, PR#1138).
    // No env gate needed; the internal read-back verify (below) is the safety net.
    //
    // Built BEFORE anything is claimed, so a table this device could never accept (an empty list, a
    // list longer than the hardware table) fails without having recorded a write.
    let payload = build_dpi_stages_payload(stages, active_idx, store)?;

    // The active stage becomes the live DPI, so THAT is the value the device will announce — read
    // through the same clamp the payload used, never the raw request, or a clamped write would go
    // out unattributed. Claimed before the bytes leave and rolled back below if the table does not
    // land, exactly as in `capability::set_dpi`.
    let landing = stages.get(active_index(stages.len(), active_idx));
    let prev_stamp = landing.map(|a| crate::dpi_origin::expect(d.pid, &d.dpi_unit, a.x, cause));
    let intent_claim = if cause.is_durable() && landing.is_some() {
        let xs: Vec<u16> = stages.iter().map(|s| s.x).collect();
        crate::feel_intent::begin_stages_write(
            d.pid,
            &d.dpi_unit,
            &xs,
            active_index(stages.len(), active_idx) as u8,
        )
        .ok()
    } else {
        None
    };

    let landed = (|| -> Result<()> {
        ensure_custody(d);
        d.exec_dynamic(CLASS_DPI, ID_DPI_STAGES_SET, DPI_STAGES_SIZE, &payload)
            .map_err(|e| anyhow::anyhow!("DPI-stage write (0x04/0x06) was not accepted: {e}"))?;

        // Read-back verify ON THE PLANE WE WROTE: the table body (from active_idx onward) must echo
        // what we wrote. The old arg-less read-back landed on whichever plane the firmware defaults
        // to — a Persist write with a diverged volatile plane then verify-failed against the WRONG
        // plane's bytes. Passing the store byte as the getter arg reads the written plane itself.
        let expect = &payload[1..];
        let got = d
            .exec_dynamic(CLASS_DPI, ID_DPI_STAGES_GET, DPI_STAGES_SIZE, &[store.byte()])
            .map_err(|e| anyhow::anyhow!("stage-table read-back (0x04/0x86) failed: {e}"))?;
        if got.get(1..1 + expect.len()) != Some(expect) {
            bail!(
                "VERIFY FAILED on DPI stages ({:?} plane): wrote {} but device reports {} — write NOT trusted",
                store,
                hex_slice(expect),
                hex_slice(&got[1..(1 + expect.len()).min(got.len())]),
            );
        }
        Ok(())
    })();

    if let Err(e) = &landed {
        if let Some(prev) = prev_stamp {
            crate::dpi_origin::rollback(d.pid, &d.dpi_unit, prev);
        }
        // As in `capability::set_dpi`: a table a sleeping device never answered stays intended.
        if let Some(claim) = intent_claim.filter(|_| !crate::dialect::is_no_reply(e)) {
            let _ = crate::feel_intent::rollback_stages(claim);
        }
    }
    landed
}

// ---------------------------------------------------------------------------------------------
// INTENT-DRIVEN REASSERT — heal the device from the HOST'S recorded feel intent.
//
// The 2026-07-23 live incident proved the device-persisted plane is NOT a trustworthy record of
// user intent: the Naga's unmapped onboard-PROFILE flash restored the FACTORY stage table into
// BOTH varstore planes, so `reconcile_volatile_with_persisted` faithfully re-enforced factory
// 400/800/1600/3200/6400 against the user. The fix is an authority the firmware cannot corrupt:
// `crate::feel_intent` (host disk), written only on verify-gated applies. This reassert heals
// BOTH planes from it — volatile so the mouse acts right NOW, persisted so onboard-mode /
// zero-software operation matches too (devices whose varstore reads fail simply skip the
// persisted half: host reassert-on-wake IS their durability story).
// ---------------------------------------------------------------------------------------------

/// Heal this device's DPI state (stage table + active DPI, both varstore planes) from the host's
/// recorded intent. Disagreement-gated per plane: a plane already matching the intent is not
/// written. Returns a summary of what was actually healed (empty = nothing was wrong). Honours
/// the writes-paused kill-switch. An empty intent is an error — callers must fall back to
/// [`reconcile_volatile_with_persisted`] (device-derived truth) instead, never call this blind.
pub fn reassert_feel(d: &Device, intent: &crate::feel_intent::FeelIntent) -> Result<Vec<String>> {
    if writes_paused() {
        bail!("[writes paused]");
    }
    if intent.is_empty() {
        bail!("no recorded feel intent for this device");
    }
    let mut done: Vec<String> = Vec::new();

    // 1) STAGE TABLE — per-plane compare against the intent's cycle + active index.
    if !intent.stages.is_empty() {
        let stages: Vec<DpiStage> = intent.stages.iter().map(|&x| DpiStage::symmetric(x)).collect();
        for (label, vs, store) in [
            ("volatile", VOLATILE, Store::Volatile),
            ("persisted", PERSISTED, Store::Persist),
        ] {
            let Ok(plane) = d.exec_dynamic(CLASS_DPI, ID_DPI_STAGES_GET, DPI_STAGES_SIZE, &[vs])
            else {
                continue; // unreadable plane (no varstore / asleep) — not this device's story
            };
            let live_xs = decode_dpi_stages(&plane);
            let live_active = decode_dpi_active(&plane).unwrap_or(0);
            if live_xs != intent.stages || live_active != intent.active {
                set_dpi_stages(d, &stages, intent.active, store, crate::dpi_origin::Cause::Reassert)
                    .map_err(|e| anyhow::anyhow!("{label} stage reassert failed: {e}"))?;
                done.push(format!(
                    "{label} stages [{}] active {}",
                    intent.stages.iter().map(std::string::ToString::to_string).collect::<Vec<_>>().join(","),
                    intent.active + 1
                ));
            }
        }
    }

    // 2) ACTIVE DPI — same per-plane shape via the 0x04/0x85 getter.
    if let Some((want_x, want_y)) = intent.dpi {
        for (label, vs, store) in [
            ("volatile", VOLATILE, Store::Volatile),
            ("persisted", PERSISTED, Store::Persist),
        ] {
            let Ok(a) = d.exec_dynamic(CLASS_DPI, ID_DPI_GET, DPI_GET_SIZE, &[vs]) else {
                continue;
            };
            let live_x = (u16::from(a[1]) << 8) | u16::from(a[2]);
            let live_y = (u16::from(a[3]) << 8) | u16::from(a[4]);
            if (live_x, live_y) != (want_x, want_y) {
                crate::capability::set_dpi(d, want_x, want_y, store, crate::dpi_origin::Cause::Reassert)
                    .map_err(|e| anyhow::anyhow!("{label} dpi reassert failed: {e}"))?;
                done.push(format!("{label} dpi {want_x}"));
            }
        }
    }

    // 3) LIFT-OFF DISTANCE — disagreement-gated; unreadable/unsupported/gated sensors skip cleanly.
    if let Some(lod) = intent.lod {
        match lod {
            crate::feel_intent::LodIntent::Symmetric { level } => {
                let want = level.min(2);
                let cur = lift_off_distance(d);
                let matches = matches!(cur, Ok(v) if v == want);
                let supported = cur.is_ok() || lift_off_async(d).is_some();
                if !matches && supported && lod_write_enabled(d.pid) {
                    set_lift_off_distance_inner(d, want, false)
                        .map_err(|e| anyhow::anyhow!("lod reassert failed: {e}"))?;
                    done.push(format!("lod {want}"));
                }
            }
            crate::feel_intent::LodIntent::Asymmetric { lift, landing } => {
                if supports_lod_async(d) {
                    let want = (
                        lift.clamp(LOD_LIFT_MIN, LOD_LIFT_MAX),
                        landing.clamp(LOD_LAND_MIN, LOD_LAND_MAX),
                    );
                    if lift_off_async(d) != Some(want) {
                        set_lift_off_asymmetric_inner(d, want.0, want.1, false)
                            .map_err(|e| anyhow::anyhow!("async lod reassert failed: {e}"))?;
                        done.push(format!("lod async {}/{}", want.0, want.1));
                    }
                }
            }
        }
    }

    Ok(done)
}

/// WAKE-RECONCILE (the Synapse duty): heal a wake that loaded the WRONG volatile state by copying this
/// device's persisted plane — the user's intent — over whatever the wake left live. Only touches the
/// DPI plane (lighting re-streams continuously and needs no reconcile).
///
/// THE STORE (trap-proven TWICE, `dpi_trap.log` 2026-07-07): the persisted (onboard varstore) plane is
/// the user's intent, and a wake that loads ANYTHING else must be healed. The first trap blamed
/// driver mode (`device_mode` 0x03) — "software owns volatile state, and neuron holds the lease with
/// nobody on wake duty." The 07:42-07:51 re-run DISPROVED that gate: with the Naga in NORMAL mode
/// (0x00) and BOTH varstores verified clean ([800,30000] active 1), a sleep/wake STILL restored the
/// volatile plane to the FACTORY table ([800,16000,…] active 2, DPI 16000) while persisted stayed
/// clean. The restoring source is neither varstore — it is the unmapped onboard-PROFILE flash (class
/// 0x05 reads 5 slots, active slot 1; its content/write path is a standing recon target). It reloads
/// factory tables on wake in EVERY device mode, so this heal is mode-INDEPENDENT.
///
/// DISAGREEMENT-GATED (the do-no-harm property): before writing anything, read the VOLATILE plane
/// (`[VOLATILE]`) and compare it to PERSISTED (`[PERSISTED]`). Write the stage table ONLY if volatile
/// disagrees (the decoded cycle OR the active index drifted) and write DPI ONLY if the volatile DPI
/// disagrees. A clean wake — stores already agree — writes NOTHING and returns an empty Vec. Because
/// firmware is never fought when it behaved, running this on every wake regardless of device mode is
/// safe (the gate is what the old driver-mode gate was only approximating). Everything is derived from
/// DEVICE truth so no host-side cached state is trusted. Honours the writes-paused kill-switch like
/// every other autonomous write path. Returns a summary of ONLY what was actually reconciled.
pub fn reconcile_volatile_with_persisted(d: &Device) -> Result<Vec<String>> {
    if writes_paused() {
        bail!("[writes paused]");
    }
    let mut done: Vec<String> = Vec::new();

    // 1) STAGE TABLE. Read BOTH planes of the stage getter (0x04/0x86). PERSISTED is the intended
    //    cycle+active; VOLATILE is what the wake left live. Reconcile ONLY on a disagreement — compare
    //    the decoded stage list AND the (de-1-based) active index; if either drifted, copy
    //    persisted→volatile via the proven stage writer.
    let persisted = d
        .exec_dynamic(CLASS_DPI, ID_DPI_STAGES_GET, DPI_STAGES_SIZE, &[PERSISTED])
        .map_err(|e| anyhow::anyhow!("persisted stage read (0x04/0x86) failed: {e}"))?;
    let volatile = d
        .exec_dynamic(CLASS_DPI, ID_DPI_STAGES_GET, DPI_STAGES_SIZE, &[VOLATILE])
        .map_err(|e| anyhow::anyhow!("volatile stage read (0x04/0x86) failed: {e}"))?;
    let want_xs = decode_dpi_stages(&persisted);
    if !want_xs.is_empty() {
        let live_xs = decode_dpi_stages(&volatile);
        // decode_dpi_active already de-1-bases the wire byte back to a 0-based index; default to the
        // first stage when a plane reports none, so both sides compare on the same footing.
        let want_active = decode_dpi_active(&persisted).unwrap_or(0);
        let live_active = decode_dpi_active(&volatile).unwrap_or(0);
        if live_xs != want_xs || live_active != want_active {
            let stages: Vec<DpiStage> = want_xs.iter().map(|&x| DpiStage::symmetric(x)).collect();
            set_dpi_stages(d, &stages, want_active, Store::Volatile, crate::dpi_origin::Cause::Reassert)
                .map_err(|e| anyhow::anyhow!("volatile stage reconcile failed: {e}"))?;
            done.push(format!(
                "stages [{}] active {}",
                want_xs
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
                want_active + 1
            ));
        }
    }

    // 2) ACTIVE DPI. Same shape: reply is [varstore, X_hi, X_lo, Y_hi, Y_lo]. Read PERSISTED (intent)
    //    and VOLATILE (live), and write the persisted X/Y back volatile ONLY when the live DPI drifted
    //    (the capability setter — the sibling module owns the DPI opcode).
    let persisted_dpi = d
        .exec_dynamic(CLASS_DPI, ID_DPI_GET, DPI_GET_SIZE, &[PERSISTED])
        .map_err(|e| anyhow::anyhow!("persisted dpi read (0x04/0x85) failed: {e}"))?;
    let volatile_dpi = d
        .exec_dynamic(CLASS_DPI, ID_DPI_GET, DPI_GET_SIZE, &[VOLATILE])
        .map_err(|e| anyhow::anyhow!("volatile dpi read (0x04/0x85) failed: {e}"))?;
    let want_x = (u16::from(persisted_dpi[1]) << 8) | u16::from(persisted_dpi[2]);
    let want_y = (u16::from(persisted_dpi[3]) << 8) | u16::from(persisted_dpi[4]);
    let live_x = (u16::from(volatile_dpi[1]) << 8) | u16::from(volatile_dpi[2]);
    let live_y = (u16::from(volatile_dpi[3]) << 8) | u16::from(volatile_dpi[4]);
    if want_x > 0 && (want_x != live_x || want_y != live_y) {
        crate::capability::set_dpi(d, want_x, want_y, Store::Volatile, crate::dpi_origin::Cause::Reassert)
            .map_err(|e| anyhow::anyhow!("volatile dpi reconcile failed: {e}"))?;
        done.push(format!("dpi {want_x}"));
    }

    Ok(done)
}

// Whether a device-announced DPI is worth reconciling is decided in `crate::dpi_origin`, from the
// cause recorded when the write happened, not from the announced value.

// ---------------------------------------------------------------------------------------------
// 2. SCROLL STAGES — HyperScroll (class 0x0B). Least-proven path: feature-gated.
// ---------------------------------------------------------------------------------------------

/// `HyperScroll` class. The user has two scroll modes (tactile/free-spin) the wheel cycles. The READ
/// of `ScrollWheelStages` decoded as a small table; the SET layout below is the structural
/// reconstruction and is the LEAST certain write in this module — hence it is gated behind an
/// explicit runtime opt-in (the `NEURON_HYPERSCROLL_WRITE` env flag) plus the hardware-verify note.
/// (A Cargo feature would be cleaner, but `neuron-core/Cargo.toml` is frozen for subsystem agents;
/// the env gate keeps the unverified write off by default without touching a manifest. See the
/// return-report: Integration should promote this to a `hyperscroll-write` Cargo feature.)
const CLASS_HYPERSCROLL: u8 = 0x0B;
const ID_SCROLL_STAGES_GET: u8 = 0x83;
const ID_SCROLL_STAGES_SET: u8 = 0x02;
const SCROLL_STAGES_SIZE: u8 = 0x10;

// REAL scroll active-stage command — CAPTURED LIVE off the wire from Synapse (USBPcap, 2026-06):
// class 0x15 / id 0x00, size 0x02, payload [store(Synapse sent 0x01=persist), stage]. The 0x0B
// getters + the `build_scroll_stages_payload` table above were a wrong derivation; THIS is the
// confirmed opcode. Per-stage tension/steps curves never hit the wire = host-side software.
const CLASS_SCROLL: u8 = 0x15;
const ID_SCROLL_STAGE_SET: u8 = 0x00;
const SCROLL_STAGE_SIZE: u8 = 0x02;
// Verified live on the Naga V2 Pro (2026-09-29): both answer `[varstore, value]` for `[varstore]`.
const ID_SCROLL_STAGE_GET: u8 = 0x80;
const ID_SCROLL_STAGE_COUNT_GET: u8 = 0x81;

/// Whether the unverified `HyperScroll` device-write path is enabled. Two independent gates open it:
/// the compile-time `hyperscroll-write` Cargo feature (the clean, preferred gate) OR the
/// `NEURON_HYPERSCROLL_WRITE` env var (a runtime escape hatch so the layout can be probed without a
/// rebuild). Either one suffices; both default off.
fn hyperscroll_write_enabled() -> bool {
    cfg!(feature = "hyperscroll-write") || std::env::var_os("NEURON_HYPERSCROLL_WRITE").is_some()
}

/// Build the `HyperScroll` stage SET payload (structural reconstruction from `ScrollWheelStages`):
/// `[varstore, active_idx, count, {stage_id, mode} * count]` where `mode` is the per-stage scroll
/// mode byte (e.g. 0x00 tactile / 0x01 free-spin). Pure, so the layout is unit-testable even with
/// the feature off-by-default at the device-write boundary.
///
/// NOTE: this layout is UNCONFIRMED. It mirrors the DPI-stage table shape (the closest proven
/// analogue) but the real per-stage record width for 0x0B is the thing to confirm on hardware.
pub fn build_scroll_stages_payload(modes: &[u8], active_idx: u8, store: Store) -> Result<Vec<u8>> {
    if modes.is_empty() {
        bail!("refusing to write an empty scroll stage table");
    }
    let count = modes.len() as u8;
    let active = active_idx.min(count.saturating_sub(1));
    // header [vs, active, count] + {stage_id, mode} per stage.
    let mut buf = vec![0u8; 3 + modes.len() * 2];
    buf[0] = store.byte();
    buf[1] = active;
    buf[2] = count;
    for (i, &m) in modes.iter().enumerate() {
        let off = 3 + i * 2;
        buf[off] = (i + 1) as u8; // stage_id, 1-based
        buf[off + 1] = m;
    }
    Ok(buf)
}

/// Write `HyperScroll` wheel stages (class 0x0B), GATED + verify-gated. Off by default: refuses
/// unless `NEURON_HYPERSCROLL_WRITE` is set, because the class 0x0B byte layout still needs live RE
/// confirmation. The payload builder is always compiled & tested; only the device write is gated.
///
/// HARDWARE-VERIFY: set `NEURON_HYPERSCROLL_WRITE=1`, run against the Naga with the wheel awake,
/// then physically cycle the scroll-mode toggle and confirm `0x0B/0x83` reads back the table
/// (active index advancing). If the read-back doesn't match the written `[active,count,records]`,
/// the record width or opcode is wrong — adjust [`build_scroll_stages_payload`] and re-verify. The
/// `verify_getter` step here means a wrong layout returns an error rather than silently "working".
pub fn set_scroll_stages(d: &Device, modes: &[u8], active_idx: u8, store: Store) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    let payload = build_scroll_stages_payload(modes, active_idx, store)?;
    if !hyperscroll_write_enabled() {
        bail!(
            "HyperScroll stage write is gated off (class 0x0B layout not yet hardware-verified). \
             Set NEURON_HYPERSCROLL_WRITE=1 to enable, then verify the round-trip on the Naga \
             before trusting it."
        );
    }
    ensure_custody(d);
    d.exec_dynamic(
        CLASS_HYPERSCROLL,
        ID_SCROLL_STAGES_SET,
        SCROLL_STAGES_SIZE,
        &payload,
    )
    .map_err(|e| anyhow::anyhow!("scroll-stage write (0x0B/0x02) was not accepted: {e}"))?;
    let expect = &payload[1..];
    verify_getter(
        d,
        CLASS_HYPERSCROLL,
        ID_SCROLL_STAGES_GET,
        SCROLL_STAGES_SIZE,
        1,
        expect,
    )?;
    Ok(())
}

/// Build the active-scroll-stage SET payload — the wire-confirmed `[store, stage]` (size 0x02).
/// Pure (no I/O) so the exact byte layout is unit-testable, matching the other proven builders.
/// `store` picks volatile vs onboard-persist; `stage` is the 1-based stage value Synapse cycles
/// over the ENABLED stages (captured live as `[01 01]` / `[01 02]`).
#[must_use]
pub fn build_scroll_stage_payload(stage: u8, store: Store) -> [u8; 2] {
    [store.byte(), stage]
}

/// Select the active scroll-wheel stage. CAPTURED LIVE from Synapse via `USBPcap` (2026-06):
/// class 0x15 / id 0x00, size 0x02, payload `[store, stage]` (Synapse sent store=0x01=persist).
/// `stage` is the 1-based stage value Synapse cycles over the ENABLED stages; the device FAILs a
/// stage past [`scroll_stage_count`]. The per-stage tension/steps curves are host-side software
/// (never written to the device), so this only switches which stage is active.
///
/// Read-back verified: the `0x15/0x80` getter on the same plane must report `stage`, or this errors.
pub fn set_scroll_stage(d: &Device, stage: u8, store: Store) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    let payload = build_scroll_stage_payload(stage, store);
    ensure_custody(d);
    d.exec_dynamic(
        CLASS_SCROLL,
        ID_SCROLL_STAGE_SET,
        SCROLL_STAGE_SIZE,
        &payload,
    )
    .map_err(|e| anyhow::anyhow!("scroll-stage write (0x15/0x00) was not accepted: {e}"))?;
    let got = scroll_stage(d, store)?;
    if got != stage {
        bail!(
            "VERIFY FAILED on 0x15/0x80: selected scroll stage {stage} but device reports {got} — write NOT trusted"
        );
    }
    Ok(())
}

/// Read one `[varstore] -> [varstore, value]` scroll getter, refusing a reply that doesn't echo the
/// plane asked for or carries a zero (both stage and count are 1-based on the wire).
fn read_scroll_getter(d: &Device, id: u8, store: Store, what: &str) -> Result<u8> {
    let a = d
        .exec_dynamic(CLASS_SCROLL, id, SCROLL_STAGE_SIZE, &[store.byte()])
        .map_err(|e| anyhow::anyhow!("{what} read (0x15/{id:#04x}) failed: {e}"))?;
    decode_scroll_getter(&a, store).ok_or_else(|| {
        anyhow::anyhow!("{what} read (0x15/{id:#04x}) returned an unusable reply {}", hex_slice(&a[..2]))
    })
}

/// The pure half of [`read_scroll_getter`]: `[varstore, value]` -> `value` when the plane echoes
/// and the value is a real 1-based number.
#[must_use]
pub fn decode_scroll_getter(reply: &[u8], store: Store) -> Option<u8> {
    match reply {
        [vs, v, ..] if *vs == store.byte() && *v >= 1 => Some(*v),
        _ => None,
    }
}

/// The device's active scroll stage (1-based) on `store`'s plane — `0x15/0x80`.
pub fn scroll_stage(d: &Device, store: Store) -> Result<u8> {
    read_scroll_getter(d, ID_SCROLL_STAGE_GET, store, "scroll stage")
}

/// How many scroll stages the device has enabled on `store`'s plane — `0x15/0x81`. A stage select
/// past this count is rejected by the firmware.
pub fn scroll_stage_count(d: &Device, store: Store) -> Result<u8> {
    read_scroll_getter(d, ID_SCROLL_STAGE_COUNT_GET, store, "scroll stage count")
}

/// Step the device's scroll stage by `step` over its enabled stages, reading both the current stage
/// and the count from the device rather than remembering them: the firmware moves the stage itself
/// in normal mode, so any host-side memory goes stale. Returns `(from, to, count)`.
pub fn cycle_device_scroll_stage(d: &Device, step: i32) -> Result<(u8, u8, u8)> {
    let count = scroll_stage_count(d, Store::Volatile)?;
    let from = scroll_stage(d, Store::Volatile)?;
    let to = cycle_scroll_stage(from, step, count);
    set_scroll_stage(d, to, Store::Volatile)?;
    Ok((from, to, count))
}

/// Apply the active scroll stage via the real wire-confirmed command (0x15/0x00).
pub fn apply_scroll_stages(d: &Device, stages: &[u16]) -> Result<()> {
    let stage = stages.first().copied().unwrap_or(1) as u8;
    set_scroll_stage(d, stage, Store::Volatile)
}

/// Step a 1-based stage cursor by `step` (+1 / -1) over `count` stages, wrapping at both ends. Pure +
/// testable; `count == 0` and `cur == 0` collapse to 1 so it can never return an invalid stage.
#[must_use]
pub fn cycle_scroll_stage(cur: u8, step: i32, count: u8) -> u8 {
    let n = i32::from(count.max(1));
    let cur0 = (i32::from(cur.max(1)) - 1).rem_euclid(n);
    ((cur0 + step).rem_euclid(n) + 1) as u8
}

// ---------------------------------------------------------------------------------------------
// 2b. LED POWER / IDLE-OFF TIMEOUT — Synapse `LedPowerSettings` (IdleStateValue, seconds).
//     Power class 0x07. Sleep/idle timeout READ observed live at 0x07/0x83 (=300s). The SET
//     (0x07/0x03, the standard get/set pairing) is hardware-CONFIRMED on the Naga V2 Pro
//     (2026-07-02: wrote 120s, 0x83 echoed 0x0078, restored 300s) — the app + CLI enable the
//     `idle-power-write` feature, and every write still round-trips through `verify_getter`.
// ---------------------------------------------------------------------------------------------

/// Power class (battery/sleep live here: battery 0x07/0x80, charging 0x07/0x84, sleep/idle 0x07/0x83).
const CLASS_POWER: u8 = 0x07;
const ID_IDLE_GET: u8 = 0x83;
const ID_IDLE_SET: u8 = 0x03;
/// Idle-timeout payload size: a single big-endian u16 seconds value (the observed read width).
const IDLE_SIZE: u8 = 0x02;

/// Gate for the idle-timeout write. Both directions are hardware-CONFIRMED (read 0x07/0x83 and
/// the SET 0x07/0x03, Naga V2 Pro round-trip 2026-07-02), so the app + CLI crates enable the
/// `idle-power-write` Cargo feature; the `NEURON_IDLE_WRITE` env stays as a runtime escape hatch
/// for builds without it. A bare library build still defaults to no device writes.
#[must_use]
pub fn idle_write_enabled() -> bool {
    cfg!(feature = "idle-power-write") || std::env::var_os("NEURON_IDLE_WRITE").is_some()
}

pub(crate) fn idle_write_disabled_message() -> &'static str {
    "LED idle/power-timeout write is compiled out (built without the `idle-power-write` feature). \
     The opcode (0x07/0x03) is hardware-verified; rebuild with the feature — as the app and CLI \
     do — or set NEURON_IDLE_WRITE=1 to enable at runtime."
}

/// Build the LED idle/power timeout SET payload: a big-endian u16 of seconds. `0` means "never
/// sleep / stay lit". Pure (no I/O) so the byte layout is unit-testable with the write gated off.
#[must_use]
pub fn build_idle_payload(secs: u32) -> Vec<u8> {
    let s = secs.min(u32::from(u16::MAX)) as u16;
    vec![(s >> 8) as u8, s as u8]
}

/// Write the LED idle-off timeout (seconds), verify-gated.
///
/// CONFIDENCE: hardware-CONFIRMED both ways on the Naga V2 Pro (2026-07-02): the READ (0x07/0x83)
/// was long proven live (=300s), and the SET (0x07/0x03, the standard pairing with the 0x80 read
/// bit cleared) round-tripped — wrote 120s, 0x83 echoed 0x0078, restored 300s. It also matches
/// openrazer's known `set_idle_time`. `verify_getter` still re-reads 0x07/0x83 after every write
/// and confirms the big-endian seconds echo back, so a regression errors rather than silently
/// "working".
pub fn set_idle_secs(d: &Device, secs: u32) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    let payload = build_idle_payload(secs);
    if !idle_write_enabled() {
        bail!(idle_write_disabled_message());
    }
    ensure_custody(d);
    d.exec_dynamic(CLASS_POWER, ID_IDLE_SET, IDLE_SIZE, &payload)
        .map_err(|e| anyhow::anyhow!("idle-timeout write (0x07/0x03) was not accepted: {e}"))?;
    verify_getter(d, CLASS_POWER, ID_IDLE_GET, IDLE_SIZE, 0, &payload)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2c. HYPERPOLLING (hi-res polling, >1000Hz) — the EXTENDED rate path.
//     Polling class 0x00. The proven legacy REPORT RATE (≤1000Hz) is `capability::set_polling_hz`
//     (0x00/0x05). THIS is the EXTENDED HyperPolling command:
//       SET 0x00/0x40 (data_size 2, args=[0x00, bitmask]); GET 0x00/0xC0.
//     bitmask: 8000→0x01 4000→0x02 2000→0x04 1000→0x08 500→0x10 250→0x20 125→0x40 (OpenRazer polling2).
//
//     RE FINDING (HIGH confidence, OpenRazer): the OLD opcode here (0x00/0x06) was a NONEXISTENT
//     command (the device times out on it). 0x00/0x40 is the real one. BUT OpenRazer routes the Naga
//     V2 Pro (PID 0x00A8) to the LEGACY path — capped at 1000Hz over its stock dongle. Only the
//     separate HyperPolling Wireless Dongle (PID 0x00B3) + Viper-8K-class mice take the extended path,
//     so on the Naga 2000–8000Hz simply cannot work. The caller gates this on an extended-PID
//     allowlist (`sel-can-hyperpoll`); this write stays ENV-gated (`NEURON_INGAME_POLL_WRITE`) too
//     because we can't confirm the round-trip without a 0x00B3 puck.
// ---------------------------------------------------------------------------------------------

const CLASS_POLLING: u8 = 0x00;
/// EXTENDED `HyperPolling` getter (hi-res rate read). Reply `args[0]` = the rate bitmask.
const ID_HYPERPOLL_GET: u8 = 0xC0;
/// EXTENDED `HyperPolling` setter (hi-res rate write). args = `[0x00, bitmask]`.
const ID_HYPERPOLL_SET: u8 = 0x40;
const HYPERPOLL_SET_SIZE: u8 = 0x02;
const HYPERPOLL_GET_SIZE: u8 = 0x02;

/// Independent gate for the EXTENDED `HyperPolling` write. Off by default; the `ingame-poll-write`
/// Cargo feature or `NEURON_INGAME_POLL_WRITE` env opens it. The plain single-rate `set_polling`
/// (0x00/0x05, ≤1000Hz) is proven and lives in `capability`; THIS is the >1000Hz path, which we
/// can't confirm without a `HyperPolling` dongle (PID 0x00B3).
#[must_use]
pub fn ingame_poll_write_enabled() -> bool {
    cfg!(feature = "ingame-poll-write") || std::env::var_os("NEURON_INGAME_POLL_WRITE").is_some()
}

pub(crate) fn ingame_poll_write_disabled_message() -> &'static str {
    "HyperPolling (hi-res >1000Hz) write is gated off (extended opcode 0x00/0x40 needs a HyperPolling \
     dongle, PID 0x00B3, to confirm). Set NEURON_INGAME_POLL_WRITE=1 to enable, then verify the \
     0x00/0xC0 bitmask round-trip on extended hardware. (Integration: promote to an `ingame-poll-write` \
     Cargo feature.) The plain single-rate `capability::set_polling_hz` (0x00/0x05) is proven up to 1000Hz."
}

/// Map a polling rate in Hz to the Razer divisor byte (1=1000, 2=500, 4=250, 8=125). Same snapping
/// as `capability::set_polling_hz`. The LEGACY (≤1000Hz, 0x00/0x05) encoding. Pure & unit-testable.
#[must_use]
pub fn polling_divisor(hz: u32) -> u8 {
    match hz {
        h if h >= 1000 => 1,
        h if h >= 500 => 2,
        h if h >= 250 => 4,
        _ => 8,
    }
}

/// Map a polling rate in Hz to the EXTENDED `HyperPolling` bitmask byte (`OpenRazer` polling2):
/// 8000→0x01, 4000→0x02, 2000→0x04, 1000→0x08, 500→0x10, 250→0x20, 125→0x40. An unrecognised rate
/// snaps DOWN to the nearest supported tier (so a stray value never writes an undefined bitmask).
/// Pure & unit-testable.
#[must_use]
pub fn hyperpoll_bitmask(hz: u32) -> u8 {
    crate::razer_universal::hyperpolling_hz_to_code_floor(hz)
}

/// Build the EXTENDED `HyperPolling` SET payload: `[0x00, bitmask]` (the 0x00/0x40 command). Pure &
/// testable. The leading `0x00` is the fixed arg0; the bitmask is [`hyperpoll_bitmask`] of the rate.
#[must_use]
pub fn build_in_game_polling_payload(hz: u32) -> Vec<u8> {
    vec![0x00, hyperpoll_bitmask(hz)]
}

/// Write the EXTENDED `HyperPolling` (hi-res >1000Hz) rate, GATED + verify-gated + hardware-flagged.
///
/// CONFIDENCE: the OLD opcode (0x00/0x06) was NONEXISTENT (timed out); 0x00/0x40 is the `OpenRazer`-
/// confirmed extended command (HIGH confidence). It is a SINGLE device-wide hi-res rate (the prior
/// "wired vs dongle split" was the wrong 0x06 model), so the wired tier is the rate written — the
/// `dongle_hz` arg is kept for call-site compatibility and ignored. Gated by
/// [`ingame_poll_write_enabled`] (we can't confirm without a 0x00B3 dongle); `verify_getter` re-reads
/// 0x00/0xC0 and confirms the bitmask echoes back, so a wrong opcode errors rather than "working".
///
/// HARDWARE-VERIFY: on a `HyperPolling` dongle (PID 0x00B3) / Viper-8K-class mouse, set
/// `NEURON_INGAME_POLL_WRITE=1`, write a hi-res rate, re-read 0x00/0xC0 and confirm the bitmask echo.
pub fn set_in_game_polling(d: &Device, wired_hz: u32, _dongle_hz: u32) -> Result<()> {
    if writes_paused() {
        bail!("device writes are paused");
    }
    let payload = build_in_game_polling_payload(wired_hz);
    if !ingame_poll_write_enabled() {
        bail!(ingame_poll_write_disabled_message());
    }
    ensure_custody(d);
    d.exec_dynamic(
        CLASS_POLLING,
        ID_HYPERPOLL_SET,
        HYPERPOLL_SET_SIZE,
        &payload,
    )
    .map_err(|e| anyhow::anyhow!("HyperPolling write (0x00/0x40) was not accepted: {e}"))?;
    // Match `capability::polling_rate_hz_hires` / `razer_universal::parse_hyperpolling_v2_reply`:
    // OpenRazer #1869 places the bitmask at args[1] (with args[0] == 0x00), falling back to args[0].
    let got = d
        .exec_dynamic(CLASS_POLLING, ID_HYPERPOLL_GET, HYPERPOLL_GET_SIZE, &[])
        .map_err(|e| anyhow::anyhow!("HyperPolling verify getter (0x00/0xC0) failed: {e}"))?;
    let expected_hz = crate::capability::polling2_code_to_hz(payload[1]);
    let actual_hz = crate::razer_universal::parse_hyperpolling_v2_reply(&got).map(u32::from);
    if actual_hz != Some(expected_hz) {
        bail!(
            "HyperPolling verify mismatch (0x00/0xC0): wrote {expected_hz} Hz ({:#04x}), device reported {actual_hz:?} Hz (args[0..2]={:02x?})",
            payload[1],
            &got[..2]
        );
    }
    // The bitmask snaps between tiers (3000 → 2000 Hz): record the rate the device took.
    record_in_game_polling(d.pid, expected_hz);
    Ok(())
}

/// Per-PID record of the in-game rate a device confirmed by read-back this process lifetime. The
/// 0x00/0xC0 getter isn't graded for a standalone read, so this is the only rate neuron can vouch for.
fn in_game_polling_verified() -> &'static std::sync::Mutex<std::collections::HashMap<u16, u32>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u16, u32>>> =
        std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

fn record_in_game_polling(pid: u16, hz: u32) {
    in_game_polling_verified()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(pid, hz);
}

/// The in-game polling rate device `pid` last confirmed after a [`set_in_game_polling`], if any.
#[must_use]
pub fn verified_in_game_polling(pid: u16) -> Option<u32> {
    in_game_polling_verified()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&pid)
        .copied()
}

// ---------------------------------------------------------------------------------------------
// 2e. LIFT-OFF DISTANCE — sensor "feel" control.
//     LIFT-OFF DISTANCE is now a REAL verify-gated write (symmetric low/med/high), reverse-engineered
//     from razerctl and cross-checked against OpenRazer (HIGH confidence). Debounce is deliberately
//     not exposed here until an opcode/getter is proven.
// ---------------------------------------------------------------------------------------------

/// Sensor lift-off-distance class (the Razer "sensor config" class). SET = 0x0B/0x0B (symmetric LOD),
/// GET = 0x0B/0x85. razerctl-derived, OpenRazer-cross-checked. Note this is the SAME class byte as
/// `HyperScroll` (`CLASS_HYPERSCROLL` above) — the class is shared; the id distinguishes the command.
const CLASS_SENSOR: u8 = 0x0B;
const ID_LOD_SET: u8 = 0x0B;
const ID_LOD_GET: u8 = 0x85;
/// Basilisk V3 alternate LOD mode/level getter (`[0x00, 0x04] -> [0x00, 0x04, mode, level]`).
const ID_LOD_GET_ALT: u8 = 0x8B;
/// SET payload size for symmetric LOD: `[0x00, 0x04, 0x01, level]` (4 bytes).
const LOD_SET_SIZE: u8 = 0x04;
/// GET payload size for LOD: a 1-byte request; the reply carries `[.., .., mode, level, ..]`.
const LOD_GET_SIZE: u8 = 0x01;
/// GET payload size for the `0x0B/0x8B` Basilisk LOD fallback: `[0x00, 0x04, ..]`.
const LOD_GET_ALT_SIZE: u8 = 0x04;
/// The "symmetric" LOD mode byte the getter reports at `args[2]` (vs the asymmetric lift/landing mode).
const LOD_MODE_SYMMETRIC: u8 = 0x01;
/// The "asymmetric" (separate lift vs landing) mode byte the getter reports at `args[2]`.
const LOD_MODE_ASYMMETRIC: u8 = 0x04;

// ── ASYMMETRIC lift-off (separate LIFT vs LANDING) — the Focus-Pro-30K flex. Same class 0x0B as
// symmetric, but a 3-step handshake: enable async (0x0B/0x03) → step2 (0x0B/0x0B) → set lift+landing
// (0x0B/0x05). razerctl-derived; HARDWARE-CONFIRMED on the Naga V2 Pro (async round-trip + feel test),
// with the SHARED 0x0B/0x85 read-back as the safety net.
const ID_LOD_ASYNC_ENABLE: u8 = 0x03;
const ID_LOD_ASYNC_STEP2: u8 = 0x0B;
const ID_LOD_ASYNC_SET: u8 = 0x05;
/// SET payload size for the async enable step: `[0x00, 0x04, 0x01]` (3 bytes).
const LOD_ASYNC_ENABLE_SIZE: u8 = 0x03;
/// SET payload size for the async step2 / set-lift-landing steps: 4 bytes.
const LOD_ASYNC_SET_SIZE: u8 = 0x04;
/// LIFT (lift-off) level range when asymmetric: 2..=26 (written as `value - 1` on the wire).
const LOD_LIFT_MIN: u8 = 2;
const LOD_LIFT_MAX: u8 = 26;
/// LANDING level range when asymmetric: 1..=25 (written as `value - 1` on the wire).
const LOD_LAND_MIN: u8 = 1;
const LOD_LAND_MAX: u8 = 25;

/// Hardware-confirmed Focus Pro PIDs whose `0x0B/0x0B` + `0x0B/0x03 -> 0x0B/0x0B -> 0x0B/0x05`
/// handshake is live-verified on silicon. Non-Focus-Pro mice (e.g. Basilisk V3 where `0x0B/0x05`
/// writes an 8-byte surface calibration blob) remain env-gated until captured/verified.
const FOCUS_PRO_LOD_PIDS: &[u16] = &[0x00A7, 0x00A8, 0x00A9];

fn env_flag_set(name: &str) -> bool {
    std::env::var_os(name)
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

fn is_focus_pro_lod_pid(pid: u16) -> bool {
    FOCUS_PRO_LOD_PIDS.contains(&pid)
}

/// Symmetric LOD write gate (`0x0B/0x0B`): unlocked for proven Focus Pro PIDs (`00a7`/`00a8`/`00a9`);
/// other PIDs require explicit opt-in via `NEURON_LOD_WRITE=1`.
#[must_use]
pub fn lod_write_enabled(pid: u16) -> bool {
    is_focus_pro_lod_pid(pid) || env_flag_set("NEURON_LOD_WRITE")
}

/// Asymmetric LOD write gate (`0x0B/0x03 -> 0x0B/0x0B -> 0x0B/0x05`): unlocked for proven Focus Pro
/// PIDs; other PIDs require explicit `NEURON_LOD_ASYNC_WRITE=1` plus a verified `0x0B/0x85` `[0x00, 0x04]` reply.
#[must_use]
pub fn lod_async_write_enabled(pid: u16) -> bool {
    is_focus_pro_lod_pid(pid) || env_flag_set("NEURON_LOD_ASYNC_WRITE")
}

fn has_lod_selector(args: &[u8]) -> bool {
    args.len() >= 4 && args[0] == 0x00 && args[1] == 0x04
}

fn lod_async_getter_ready(d: &Device) -> bool {
    d.exec_dynamic(CLASS_SENSOR, ID_LOD_GET, LOD_GET_SIZE, &[])
        .ok()
        .is_some_and(|args| args.len() >= 6 && has_lod_selector(&args) && args[2] != 0x00)
}

/// Whether `d` supports asymmetric LOD writes cleanly (proven Focus Pro PID, or env-opted with
/// live `0x0B/0x85` `[0x00, 0x04]` non-zero mode verification).
#[must_use]
pub fn supports_lod_async(d: &Device) -> bool {
    is_focus_pro_lod_pid(d.pid) || (env_flag_set("NEURON_LOD_ASYNC_WRITE") && lod_async_getter_ready(d))
}

/// Set the sensor LIFT-OFF DISTANCE (how high the mouse can be raised before it stops tracking) to a
/// symmetric `level`: 0 = low, 1 = medium, 2 = high. Proven Focus Pro PIDs run verify-gated; other
/// devices require `NEURON_LOD_WRITE=1` until hardware-verified.
///
/// PROTOCOL (symmetric LOD — args[2] = 0x01 is the "even" mode):
/// * SET: `class=0x0B, id=0x0B, data_size=0x04, args=[0x00, 0x04, 0x01, level]`, `level ∈ {0,1,2}`.
/// * GET: `class=0x0B, id=0x85, data_size=0x01`; reply `[0x00, 0x04, mode, level, ..]`.
/// * Fallback GET: `class=0x0B, id=0x8B, data_size=0x04, args=[0x00, 0x04]`.
pub fn set_lift_off_distance(d: &Device, level: u8) -> Result<()> {
    set_lift_off_distance_inner(d, level, true)
}

fn set_lift_off_distance_inner(d: &Device, level: u8, record_intent: bool) -> Result<()> {
    if writes_paused() {
        bail!("[writes paused]");
    }
    if !lod_write_enabled(d.pid) {
        bail!(
            "lift-off-distance write on non-Focus-Pro hardware ({:#06x}) is gated until verified; \
             set NEURON_LOD_WRITE=1 to test",
            d.pid
        );
    }
    let lvl = level.min(2);
    ensure_custody(d);
    d.exec_dynamic(CLASS_SENSOR, ID_LOD_SET, LOD_SET_SIZE, &[0x00, 0x04, 0x01, lvl])
        .map_err(|e| anyhow::anyhow!("lift-off-distance write (0x0B/0x0B) was not accepted: {e}"))?;
    match d.exec_dynamic(CLASS_SENSOR, ID_LOD_GET, LOD_GET_SIZE, &[]) {
        Ok(got) if has_lod_selector(&got) && got[2] == LOD_MODE_SYMMETRIC && got[3] == lvl => {}
        Ok(got) if has_lod_selector(&got) && got[2] != 0x00 => bail!(
            "VERIFY FAILED on {CLASS_SENSOR:#04x}/{ID_LOD_GET:#04x}: wrote {} but device reports {} (at byte 2) — write NOT trusted",
            hex_slice(&[LOD_MODE_SYMMETRIC, lvl]),
            hex_slice(&got[2..4]),
        ),
        primary => {
            match verify_getter_args(
                d,
                CLASS_SENSOR,
                ID_LOD_GET_ALT,
                LOD_GET_ALT_SIZE,
                &[0x00, 0x04],
                0,
                &[0x00, 0x04, LOD_MODE_SYMMETRIC, lvl],
            ) {
                Ok(_) => {}
                Err(alt_err) => match primary {
                    Ok(got) => bail!(
                        "VERIFY FAILED on {CLASS_SENSOR:#04x}/{ID_LOD_GET:#04x}: wrote {} but device reports {} (fallback 0x0B/0x8B failed: {alt_err}) — write NOT trusted",
                        hex_slice(&[0x00, 0x04, LOD_MODE_SYMMETRIC, lvl]),
                        hex_slice(&got[..4]),
                    ),
                    Err(prim_err) => {
                        return Err(anyhow::anyhow!(
                            "read-back of 0x0B/0x85 ({prim_err}) and fallback 0x0B/0x8B ({alt_err}) failed"
                        ));
                    }
                },
            }
        }
    }
    if record_intent {
        let _ = crate::feel_intent::record_lod_unit(
            d.pid,
            &d.dpi_unit,
            crate::feel_intent::LodIntent::Symmetric { level: lvl },
        );
    }
    Ok(())
}

/// Read the device's current symmetric LIFT-OFF DISTANCE level (0 = low / 1 = medium / 2 = high),
/// validating the `[0x00, 0x04]` selector and level bounds (`<= 2`) so raw calibration payloads
/// on `0x0B/0x85` fall through cleanly to `0x0B/0x8B [0x00, 0x04]`.
pub fn lift_off_distance(d: &Device) -> Result<u8> {
    let primary = d.exec_dynamic(CLASS_SENSOR, ID_LOD_GET, LOD_GET_SIZE, &[]);
    if let Ok(args) = primary {
        if has_lod_selector(&args) {
            if args[2] == LOD_MODE_SYMMETRIC && args[3] <= 2 {
                return Ok(args[3]);
            }
            if args[2] != 0x00 {
                bail!("device is not in symmetric lift-off mode (mode {:#04x}, level {:#04x})", args[2], args[3]);
            }
        }
    }
    match d.exec_dynamic(CLASS_SENSOR, ID_LOD_GET_ALT, LOD_GET_ALT_SIZE, &[0x00, 0x04]) {
        Ok(args) if has_lod_selector(&args) && args[2] == LOD_MODE_SYMMETRIC && args[3] <= 2 => {
            Ok(args[3])
        }
        Ok(args) => bail!(
            "lift-off-distance fallback (0x0B/0x8B) reported unusable response ({:02X?})",
            &args[..4]
        ),
        Err(alt_err) => match primary {
            Ok(args) => bail!(
                "0x0B/0x85 reported unparseable/zero response ({:02X?}) and 0x0B/0x8B failed: {alt_err}",
                &args[..4]
            ),
            Err(prim_err) => Err(prim_err),
        },
    }
}

/// Read the device's ASYMMETRIC lift-off pair `(lift, landing)` when in split mode, via
/// `0x0B/0x85`. Requires the `[0x00, 0x04]` selector, `args[2] == 0x04`, and valid level bounds
/// (`lift 2..=26`, `landing 1..=25`) so unrelated sensor calibration bytes return `None`.
#[must_use]
pub fn lift_off_async(d: &Device) -> Option<(u8, u8)> {
    let args = d.exec_dynamic(CLASS_SENSOR, ID_LOD_GET, LOD_GET_SIZE, &[]).ok()?;
    if args.len() < 6 || !has_lod_selector(&args) || args[2] != LOD_MODE_ASYMMETRIC {
        return None;
    }
    let lift = args[4].saturating_add(1);
    let landing = args[5].saturating_add(1);
    ((LOD_LIFT_MIN..=LOD_LIFT_MAX).contains(&lift) && (LOD_LAND_MIN..=LOD_LAND_MAX).contains(&landing))
        .then_some((lift, landing))
}

/// Set the sensor lift-off distance ASYMMETRICALLY — separate LIFT (lift-off) and LANDING distances.
/// Proven on Focus Pro (`00a7`/`00a8`/`00a9`); all other devices require `NEURON_LOD_ASYNC_WRITE=1`
/// AND a verified `[0x00, 0x04]` non-zero `0x0B/0x85` reply before any command leaves the wire.
pub fn set_lift_off_asymmetric(d: &Device, lift: u8, landing: u8) -> Result<()> {
    set_lift_off_asymmetric_inner(d, lift, landing, true)
}

fn set_lift_off_asymmetric_inner(
    d: &Device,
    lift: u8,
    landing: u8,
    record_intent: bool,
) -> Result<()> {
    if writes_paused() {
        bail!("[writes paused]");
    }
    if !lod_async_write_enabled(d.pid) {
        bail!(
            "asymmetric lift-off write on non-Focus-Pro hardware ({:#06x}) is gated; \
             set NEURON_LOD_ASYNC_WRITE=1 on confirmed 0x0B/0x85 hardware to enable",
            d.pid
        );
    }
    if !is_focus_pro_lod_pid(d.pid) && !lod_async_getter_ready(d) {
        bail!(
            "asymmetric lift-off write refused on {:#06x}: 0x0B/0x85 did not report a valid [0x00, 0x04] selector",
            d.pid
        );
    }
    let lift = lift.clamp(LOD_LIFT_MIN, LOD_LIFT_MAX);
    let landing = landing.clamp(LOD_LAND_MIN, LOD_LAND_MAX);
    ensure_custody(d);

    // 1) enable async.
    d.exec_dynamic(
        CLASS_SENSOR,
        ID_LOD_ASYNC_ENABLE,
        LOD_ASYNC_ENABLE_SIZE,
        &[0x00, 0x04, 0x01],
    )
    .map_err(|e| anyhow::anyhow!("async-LOD enable (0x0B/0x03) was not accepted: {e}"))?;
    // 2) step2.
    d.exec_dynamic(
        CLASS_SENSOR,
        ID_LOD_ASYNC_STEP2,
        LOD_ASYNC_SET_SIZE,
        &[0x00, 0x04, 0x04, 0x00],
    )
    .map_err(|e| anyhow::anyhow!("async-LOD step2 (0x0B/0x0B) was not accepted: {e}"))?;
    // 3) set lift + landing (each level written as value-1).
    d.exec_dynamic(
        CLASS_SENSOR,
        ID_LOD_ASYNC_SET,
        LOD_ASYNC_SET_SIZE,
        &[0x00, 0x04, lift - 1, landing - 1],
    )
    .map_err(|e| anyhow::anyhow!("async-LOD set (0x0B/0x05) was not accepted: {e}"))?;

    let got = d
        .exec_dynamic(CLASS_SENSOR, ID_LOD_GET, LOD_GET_SIZE, &[])
        .map_err(|e| anyhow::anyhow!("read-back of 0x0B/0x85 (async LOD) failed: {e}"))?;
    let (want_lift, want_land) = (lift - 1, landing - 1);
    if !has_lod_selector(&got)
        || got[2] != LOD_MODE_ASYMMETRIC
        || got[4] != want_lift
        || got[5] != want_land
    {
        bail!(
            "VERIFY FAILED on async LOD (0x0B/0x85): wrote [00, 04] mode=04 lift={want_lift:02X} landing={want_land:02X} but \
             device reports [{:02X}, {:02X}] mode={:02X} lift={:02X} landing={:02X} — write NOT trusted",
            got[0],
            got[1],
            got[2],
            got[4],
            got[5],
        );
    }
    if record_intent {
        let _ = crate::feel_intent::record_lod_unit(
            d.pid,
            &d.dpi_unit,
            crate::feel_intent::LodIntent::Asymmetric { lift, landing },
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2f. SNAP TAP (SOCD resolution) — the "mechanical advantage". A Synapse-4-era keyboard feature
//     that resolves opposing key-pairs (e.g. A vs D) to the LAST pressed (instant counter-strafe,
//     no stall). Decoded by OpenRazer issue #2754: SET class 0x02 / id 0x27, GET id 0xA7,
//     data_size 0x0F, up to 4 SOCD key-pairs. It HAS a getter (0xA7) → verify-gatable like
//     `set_idle_secs`. Env-gated (`NEURON_SNAP_TAP_WRITE`) until confirmed on a supporting board —
//     the user's BlackWidow Chroma V2 (2017, PID 0x0221) predates the feature and cannot do it.
// ---------------------------------------------------------------------------------------------

/// Snap Tap (SOCD) class + ids — `OpenRazer` #2754. SET 0x02/0x27, GET 0x02/0xA7, payload 0x0F bytes.
const CLASS_SNAP_TAP: u8 = 0x02;
const ID_SNAP_TAP_SET: u8 = 0x27;
const ID_SNAP_TAP_GET: u8 = 0xA7;
/// Snap Tap payload size (0x0F = 15): `[profile 0x01, reserved 0x00, enabled, {key_a, key_b, 0x00} * 4]`.
const SNAP_TAP_SIZE: u8 = 0x0F;
/// Up to four SOCD key-pairs fit the 0x0F-byte report (3 header bytes + 4*3 pair slots = 15).
const SNAP_TAP_MAX_PAIRS: usize = 4;
/// HID usage IDs for the default counter-strafe pair — `A` (0x04) and `D` (0x07), USB HID keyboard
/// usage page. The default SOCD pair Synapse seeds for counter-strafing.
pub const SNAP_TAP_KEY_A: u8 = 0x04;
pub const SNAP_TAP_KEY_D: u8 = 0x07;

/// One SOCD key-pair: two HID usage IDs whose opposing presses resolve to the last pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapTapPair {
    /// First key's HID usage ID (e.g. 0x04 = `A`).
    pub a: u8,
    /// Second key's HID usage ID (e.g. 0x07 = `D`).
    pub b: u8,
}

impl SnapTapPair {
    /// The default counter-strafe pair, `A`/`D`.
    #[must_use]
    pub fn ad() -> Self {
        SnapTapPair {
            a: SNAP_TAP_KEY_A,
            b: SNAP_TAP_KEY_D,
        }
    }
}

/// Whether the Snap Tap (SOCD) device-write path is enabled. Off by default; the `snap-tap-write`
/// Cargo feature or the `NEURON_SNAP_TAP_WRITE` env var opens it. The builder + verify path are
/// always compiled & tested; only the device write is gated — and only on a board that actually
/// supports the feature (the UI gates that with a supported-PID allowlist; here we won't fire blind).
#[must_use]
pub fn snap_tap_write_enabled() -> bool {
    cfg!(feature = "snap-tap-write") || std::env::var_os("NEURON_SNAP_TAP_WRITE").is_some()
}

pub(crate) fn snap_tap_write_disabled_message() -> &'static str {
    "Snap Tap (SOCD) write is gated off (Synapse-4-era feature; the user's BlackWidow Chroma V2 \
     can't do it, and the class 0x02/0x27 layout from OpenRazer #2754 needs confirming on a \
     supporting board). Set NEURON_SNAP_TAP_WRITE=1 on a V4-class keyboard to enable, then verify \
     the 0x02/0xA7 round-trip. (Integration: promote to a `snap-tap-write` Cargo feature.)"
}

/// Build the Snap Tap (SOCD) SET payload from a list of key-pairs — `OpenRazer` #2754's layout:
/// `[enable, count, {key_a, key_b} * count, 0-pad to SNAP_TAP_SIZE]`. `enable` is 0/1; `count` is
/// how many pairs follow. Pure (no I/O) so the byte layout is unit-testable with the write gated off.
/// An empty pair list writes `enable=0, count=0` (the "disable Snap Tap" payload).
pub fn build_snap_tap_payload(pairs: &[SnapTapPair], enable: bool) -> Result<Vec<u8>> {
    if pairs.len() > SNAP_TAP_MAX_PAIRS {
        bail!(
            "too many Snap Tap pairs: {} (the 0x0F report holds at most {SNAP_TAP_MAX_PAIRS})",
            pairs.len()
        );
    }
    let mut buf = vec![0u8; SNAP_TAP_SIZE as usize];
    buf[0] = 0x01; // profile 1
    buf[1] = 0x00; // reserved
    let on = enable && !pairs.is_empty();
    buf[2] = u8::from(on);
    if on {
        for (i, p) in pairs.iter().enumerate() {
            if p.a == 0 || p.b == 0 || p.a == p.b {
                bail!("invalid Snap Tap pair ({:#04x}, {:#04x}): keys must be non-zero and distinct", p.a, p.b);
            }
            let base = 3 + i * 3;
            buf[base] = p.a;
            buf[base + 1] = p.b;
            buf[base + 2] = 0x00;
        }
    }
    Ok(buf)
}

/// Write the Snap Tap (SOCD) key-pair config, GATED + verify-gated. Off by default: refuses unless
/// [`snap_tap_write_enabled`] (the user's Chroma V2 can't do it, and the layout still needs live
/// confirmation on a supporting board). `writes_paused`-guarded like the other live writes.
///
/// CONFIDENCE: the {class 0x02, SET id 0x27, GET id 0xA7, size 0x0F, up-to-4 pairs} layout is from
/// `OpenRazer` issue #2754 (MEDIUM confidence — decoded, not yet round-tripped here). Because it has a
/// getter (0xA7), it IS verify-gatable: `verify_getter` re-reads 0x02/0xA7 and confirms the
/// `[enable, count, pairs..]` we wrote echo back, so a wrong layout errors rather than "working".
///
/// HARDWARE-VERIFY: on a Snap-Tap-capable keyboard (`BlackWidow` V4 Pro/TKL, Huntsman V3), set
/// `NEURON_SNAP_TAP_WRITE=1`, write the A/D pair, then re-read 0x02/0xA7 and confirm the echo. If it
/// doesn't echo, the layout/opcode is wrong — adjust [`build_snap_tap_payload`] and re-verify.
pub fn set_snap_tap(d: &Device, pairs: &[SnapTapPair], enable: bool) -> Result<()> {
    if writes_paused() {
        bail!("[writes paused]");
    }
    let payload = build_snap_tap_payload(pairs, enable)?;
    if !snap_tap_write_enabled() {
        bail!(snap_tap_write_disabled_message());
    }
    ensure_custody(d);
    d.exec_dynamic(CLASS_SNAP_TAP, ID_SNAP_TAP_SET, SNAP_TAP_SIZE, &payload)
        .map_err(|e| anyhow::anyhow!("Snap Tap write (0x02/0x27) was not accepted: {e}"))?;
    // OpenRazer #2754: GET 0x02/0xA7 takes profile [0x01] and echoes the 15-byte layout.
    verify_getter_args(d, CLASS_SNAP_TAP, ID_SNAP_TAP_GET, SNAP_TAP_SIZE, &[0x01], 0, &payload)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 2g. FIRST-LIGHT LIGHTING VERIFY + TX SELF-HEAL (DIALECT-RND wave 2b).
//     Razer-dialect knowledge, living beside the other proven write recipes: a lighting write does
//     NOT echo honesty (a wrong tx ACKs then silently no-ops — the Chroma V2 split-brain bug), so
//     the ONLY way to know a tx is right is to write, then read the lighting_state getter back and
//     see the effect actually change. That read-back is these two primitives.
// ---------------------------------------------------------------------------------------------

/// Did the last lighting write LAND? Reads the def's `lighting_state` getter and compares the
/// echoed effect byte against `expected_effect`. The Naga TOML authored this getter "to verify
/// a lighting write actually landed" — this is its first actual consumer (survey 2026-07-06).
/// None = device has no `lighting_state` getter (verification impossible, not a failure).
///
/// Layout is per-era (read the two device TOMLs' `lighting_state` comments): the MATRIX state
/// (class 0x0F/0x82) is `[varstore, led, effect, param, brightness, …]` so the effect sits at
/// byte [2] and we compare it exactly. The LEGACY state (class 0x03/0x88, size 6) does NOT map to
/// a clean effect byte, so legacy verification is COARSE: an ALL-ZERO reply means nothing is lit
/// (the write didn't land), any nonzero byte in the state means it did — enough to tell "the tx
/// reached the LEDs" from "the tx no-op'd", which is all the heal needs.
#[must_use]
pub fn lighting_landed(d: &Device, def: &DeviceDef, expected_effect: u8) -> Option<bool> {
    let state = lighting_state_at(d, def, def.transaction_id)?;
    Some(match state {
        LightingState::Effect(e) => e == expected_effect,
        LightingState::Lit(lit) => lit,
    })
}

/// What the def's `lighting_state` getter says, read at `tx` and, when that goes unanswered, at
/// the device default. MATRIX (0x0F/0x82): the effect byte at [2]. LEGACY (0x03/0x88): coarse lit
/// or dark, an all-zero state being dark. `None` = no getter, or no answer.
#[must_use]
pub fn lighting_state_at(d: &Device, def: &DeviceDef, tx: u8) -> Option<LightingState> {
    let cmd = def.command("lighting_state")?;
    let got = d
        .exec_dynamic_tx(tx, cmd.class, cmd.id, cmd.size, &cmd.args)
        .or_else(|_| d.exec_dynamic_tx(def.transaction_id, cmd.class, cmd.id, cmd.size, &cmd.args))
        .ok()?;
    Some(match cmd.class {
        0x0F => LightingState::Effect(*got.get(2)?),
        _ => {
            if got.is_empty() {
                return None;
            }
            let size = (cmd.size as usize).clamp(1, got.len());
            LightingState::Lit(got[..size].iter().any(|&b| b != 0))
        }
    })
}

/// A `lighting_state` reading, per era.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightingState {
    /// Matrix: the effect id the board reports.
    Effect(u8),
    /// Legacy: whether anything is lit.
    Lit(bool),
}

/// [`ensure_custody`] with the mode read and set at `tx`, for a board that holds requests to one
/// tx cohort: custody taken at the wrong tx is acknowledged and ignored. Returns the mode read, if
/// any.
pub fn ensure_custody_at(d: &Device, tx: u8) -> Option<u8> {
    let prior = d.exec_dynamic_tx(tx, CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, 0x02, &[]).ok().and_then(|a| a.first().copied());
    if writes_paused() || refuses_mode_writes(&d.def) {
        return prior;
    }
    let want = match d.def.custody() {
        crate::registry::Custody::Driver if prior != Some(DRIVER_MODE) => Some(DRIVER_MODE),
        crate::registry::Custody::Firmware if prior == Some(DRIVER_MODE) => Some(NORMAL_MODE),
        _ => None,
    };
    if let Some(mode) = want {
        let _ = d.exec_dynamic_tx(tx, CLASS_DEVICE_MODE, ID_DEVICE_MODE_SET, 0x02, &[mode, 0x00]);
    }
    prior
}

/// FIRST-LIGHT HEAL: prove the tx a generated def's lighting effects land at, since a wrong-tx
/// write is acknowledged and dropped. At each candidate (the current lighting tx, then the Razer
/// cohorts) it takes custody at that tx, sends `off`, reads `lighting_state`, sends the custom-frame
/// display, and reads it again. A candidate lands only when the state moves from not-displaying
/// to displaying the custom frame, so a board that already showed a frame cannot pass a wrong tx.
/// The state is read at the candidate tx first. `None` = nothing verified (asleep, no getter, no
/// candidate landed). Only the volatile lighting writes the app streams, plus the device-mode
/// switch every lighting write takes. Stops when writes are paused.
#[must_use]
pub fn first_light_heal(d: &Device, def: &DeviceDef) -> Option<u8> {
    let l = def.lighting.as_ref()?;
    if l.protocol.is_razer() && l.custom_frame.is_none() {
        return None;
    }
    def.command("lighting_state")?;
    let display = l.custom_display_report();
    let display_size = display.size.unwrap_or_else(|| display.args.len().min(80) as u8);
    let off = l.native_effect_report(crate::lighting::Effect::Off, None, false);
    let current = def.lighting_tx().unwrap_or(def.transaction_id);
    let mut candidates: Vec<u8> = vec![current];
    candidates.extend(crate::dialect::RAZER_COHORTS.iter().copied().filter(|&c| c != current));
    for tx in candidates {
        if writes_paused() {
            return None;
        }
        ensure_custody_at(d, tx);
        let before = match &off {
            Some(off) => {
                let size = off.size.unwrap_or_else(|| off.args.len().min(80) as u8);
                if d.exec_dynamic_tx(tx, off.class, off.id, size, &off.args).is_err() {
                    continue;
                }
                lighting_state_at(d, def, tx)
            }
            None => lighting_state_at(d, def, tx),
        };
        if d.exec_dynamic_tx(tx, display.class, display.id, display_size, &display.args).is_err() {
            continue;
        }
        let after = lighting_state_at(d, def, tx);
        let landed = match (before, after) {
            (Some(LightingState::Effect(b)), Some(LightingState::Effect(a))) => b != l.custom_id && a == l.custom_id,
            (Some(LightingState::Lit(b)), Some(LightingState::Lit(a))) => !b && a,
            _ => false,
        };
        if landed {
            return Some(tx);
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// 2d. GAMING MODE — Synapse `GamingMode` (DisableAltTab / DisableWin / DisableAltF4).
//     This is enforced HOST-SIDE (a low-level keyboard hook suppresses the chords) — there is no
//     reliable device-write for it on these devices, and host-side is what Neuron's daemon already
//     does for remaps. We model the POLICY here (pure, testable); the daemon installs the hook.
// ---------------------------------------------------------------------------------------------

/// Which system key-chords a gaming-mode profile suppresses while active. Pure policy data — the
/// daemon's low-level keyboard hook consults [`suppresses`] to decide whether to swallow a chord.
/// Host-side by design (no firmware write): determinism + reversibility (lift on profile change).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamingMode {
    pub disable_alt_tab: bool,
    pub disable_win: bool,
    pub disable_alt_f4: bool,
    /// Alt+Esc — cycle windows without the switcher overlay (a stealth task-switch). The Key Guard's
    /// fourth toggle; it has no Synapse-import source but IS a native profile field, so `from_profile`
    /// takes it alongside the other three.
    pub disable_alt_esc: bool,
}

/// A system chord a low-level keyboard hook can recognise and (under gaming-mode) swallow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chord {
    /// Alt+Tab (and Alt+Shift+Tab) — the app-switcher.
    AltTab,
    /// The Windows key (either) — Start menu / Win shortcuts.
    Win,
    /// Alt+F4 — close active window.
    AltF4,
    /// Alt+Esc — cycle windows (a quieter task-switch that still yanks focus mid-game).
    AltEsc,
}

impl Chord {
    /// Every chord in canonical order — the single source for iterating the suppressible set (so a
    /// 5th chord is added in ONE place and every label/summary path picks it up).
    pub const ALL: [Chord; 4] = [Chord::AltTab, Chord::Win, Chord::AltF4, Chord::AltEsc];

    /// The human label for this chord (what the apply summary / UI shows).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Chord::AltTab => "Alt+Tab",
            Chord::Win => "Win",
            Chord::AltF4 => "Alt+F4",
            Chord::AltEsc => "Alt+Esc",
        }
    }
}

impl GamingMode {
    /// Build from a profile's four gaming-mode toggles. `disable_alt_esc` has no *Synapse-import*
    /// source, but it IS a native profile field (the Key Guard's fourth toggle), so a profile carries
    /// it and apply restores it like the other three — no more special-cased live-only bolt-on.
    #[must_use]
    pub fn from_profile(
        disable_alt_tab: bool,
        disable_win: bool,
        disable_alt_f4: bool,
        disable_alt_esc: bool,
    ) -> Self {
        GamingMode {
            disable_alt_tab,
            disable_win,
            disable_alt_f4,
            disable_alt_esc,
        }
    }
    /// True if anything is suppressed (so the daemon only installs the hook when needed).
    #[must_use]
    pub fn any(&self) -> bool {
        self.disable_alt_tab || self.disable_win || self.disable_alt_f4 || self.disable_alt_esc
    }
    /// The labels of every chord this policy suppresses, in canonical [`Chord::ALL`] order — the ONE
    /// source of the apply-summary chord list (so the summary can't drift from `suppresses`).
    #[must_use]
    pub fn suppressed_labels(&self) -> Vec<&'static str> {
        Chord::ALL
            .iter()
            .copied()
            .filter(|c| self.suppresses(*c))
            .map(Chord::label)
            .collect()
    }

    /// Whether a given chord should be swallowed under this policy. The host-side enforcement
    /// primitive: the daemon's hook calls this on each candidate chord.
    #[must_use]
    pub fn suppresses(&self, chord: Chord) -> bool {
        match chord {
            Chord::AltTab => self.disable_alt_tab,
            Chord::Win => self.disable_win,
            Chord::AltF4 => self.disable_alt_f4,
            Chord::AltEsc => self.disable_alt_esc,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 3. BUTTON REMAP.
//    - Keyboard (BlackWidow 0221): NO onboard => the remap is a host-side Engine `Rule`.
//    - Mouse (Naga): host-side until a firmware Mapping layout is proven.
// ---------------------------------------------------------------------------------------------

/// A single host button remap: the physical input (a [`Trigger::Input`] page/usage on this
/// device) mapped to an action. Mirrors Synapse's DKM abstraction (physical input ->
/// typed assignment) but as a plain, inspectable struct.
#[derive(Clone, Debug)]
pub struct ButtonRemap {
    /// The physical control to remap (expected to be a `Trigger::Input` for this device).
    pub from: Trigger,
    /// What it should do, as a Neuron [`Action`] (the host-side, Engine-consumable form).
    pub action: Action,
    /// Reserved for a future firmware-mapping payload; empty for the host-side remap path.
    pub assignment: Vec<u8>,
    /// Whether this lives on the held `HyperShift` layer (parallel second-tier map) or the base.
    pub hypershift: bool,
}

impl ButtonRemap {
    /// A host-side remap (the `BlackWidow` path, and the Naga path until onboard Mapping is RE'd).
    #[must_use]
    pub fn host(from: Trigger, action: Action, hypershift: bool) -> Self {
        ButtonRemap {
            from,
            action,
            assignment: Vec::new(),
            hypershift,
        }
    }
}

/// Register a button remap that the Engine consumes — the HOST-SIDE remap path. Since the keyboard
/// has no onboard memory (triple-confirmed: no class 0x06/0x0F), the universally-correct shape
/// of a button remap is a spine
/// [`Rule`]: `Trigger::Input -> Action`. This is what `run`/the Engine already dispatches, so this
/// is a real, working remap today (no device write, no gate needed — it's pure host config).
///
/// Returns the [`Rule`] to add to the active [`crate::engine::Engine`] (or persist to bindings).
/// `source_input` must be a [`Trigger::Input`]; anything else is rejected (a remap source is a
/// physical control, captured press-to-bind upstream — never hardcoded).
pub fn button_remap(source_input: Trigger, action: Action, hypershift: bool) -> Result<Rule> {
    match &source_input {
        Trigger::Input { .. } => {}
        other => bail!(
            "button remap source must be a physical Input, got {}",
            other.describe()
        ),
    }
    if hypershift {
        // A HyperShift remap is a base-layer rule whose trigger only "counts" while the hold-layer
        // is active. The Engine models the layer with `Trigger::Hold`; the cast hold-model gates
        // these. We still emit the Input->Action rule; the daemon scopes it to the held layer.
        Ok(Rule::new(source_input, action))
    } else {
        Ok(Rule::new(source_input, action))
    }
}

// ---------------------------------------------------------------------------------------------
// 4. HYPERSHIFT — the held second layer.
//    Host-side software HyperShift.
// ---------------------------------------------------------------------------------------------

/// Program/register a `HyperShift` hold-layer. HOST-SIDE (the software `HyperShift`, working today):
/// returns the spine [`Rule`]s for the held layer named `layer`. Each remap becomes an
/// `Input -> Action` rule; the daemon applies them only while the `Hold { layer }` trigger is
/// active (the cast hold-model + `GetAsyncKeyState` on the layer's trigger VK). This is exactly
/// how Neuron's cast hold-layer already works — this just shapes the bindings for the Engine.
///
pub fn hypershift_write(layer: &str, remaps: &[ButtonRemap]) -> Result<Vec<Rule>> {
    let mut rules = Vec::with_capacity(remaps.len());
    for r in remaps {
        match &r.from {
            Trigger::Input { .. } => {}
            other => bail!(
                "HyperShift layer '{layer}' remap source must be a physical Input, got {}",
                other.describe()
            ),
        }
        rules.push(Rule::new(r.from.clone(), r.action.clone()));
    }
    Ok(rules)
}

// ---------------------------------------------------------------------------------------------
// 2h. RAZER LAPTOP COOLING PAD (1532:0F43, RC21-0230) FAN CONTROL (Issue #53).
//     Class 0x0D at tx=0x02, data_size=0x03:
//       - 0x0D/0x01: set fan speed 500..=3200 RPM in 50 RPM steps (`raw = rpm / 50`, LE16).
//       - 0x0D/0x10: fan off / release (`[0x00, 0x06, 0x00, 0x00]`), leaving 18-LED lighting on.
//     Env-gated behind `NEURON_COOLING_PAD_FAN_WRITE=1` until live-verified on owner hardware.
//     No physical tachometer or onboard thermal sensor exists on RC21-0230; GET_FEATURE echoes
//     the last commanded setpoint.
// ---------------------------------------------------------------------------------------------

pub const COOLING_PAD_PID: u16 = 0x0F43;
pub const COOLING_PAD_TX: u8 = 0x02;
pub const COOLING_PAD_RPM_MIN: u16 = 500;
pub const COOLING_PAD_RPM_MAX: u16 = 3200;
pub const COOLING_PAD_RPM_STEP: u16 = 50;
const CLASS_COOLING: u8 = 0x0D;
const ID_COOLING_FAN_RPM_SET: u8 = 0x01;
const ID_COOLING_FAN_OFF: u8 = 0x10;
const COOLING_PAD_DATA_SIZE: u8 = 0x03;

/// Runtime opt-in gate for Razer Laptop Cooling Pad (`1532:0F43`) fan writes.
#[must_use]
pub fn cooling_pad_fan_write_enabled() -> bool {
    env_flag_set("NEURON_COOLING_PAD_FAN_WRITE")
}

/// Build the 4-byte `0x0D/0x01` argument payload for the Razer Laptop Cooling Pad (`1532:0F43`).
/// Rejects values outside `500..=3200 RPM` and snaps to the nearest 50 RPM hardware step,
/// returning `(payload, applied_rpm)`.
pub fn build_cooling_pad_fan_rpm_payload(rpm: u16) -> Result<([u8; 4], u16)> {
    if rpm == 0 {
        bail!(
            "cooling pad fan RPM must be {COOLING_PAD_RPM_MIN}..={COOLING_PAD_RPM_MAX} (50 RPM steps); got 0 (use --off to stop the fan)"
        );
    }
    if !(COOLING_PAD_RPM_MIN..=COOLING_PAD_RPM_MAX).contains(&rpm) {
        bail!(
            "cooling pad fan RPM must be {COOLING_PAD_RPM_MIN}..={COOLING_PAD_RPM_MAX} (50 RPM steps); got {rpm}"
        );
    }
    let raw = (rpm + COOLING_PAD_RPM_STEP / 2) / COOLING_PAD_RPM_STEP;
    let applied = raw * COOLING_PAD_RPM_STEP;
    let [lo, hi] = raw.to_le_bytes();
    Ok(([0x01, 0x05, lo, hi], applied))
}

fn ensure_cooling_pad_target(d: &Device) -> Result<()> {
    if d.def.vendor_id != crate::dialect::RAZER_VID || d.pid != COOLING_PAD_PID {
        bail!(
            "cooling pad fan control is scoped to Razer Laptop Cooling Pad ({:#06x}:{COOLING_PAD_PID:#06x}); refusing {:#06x}:{:#06x}",
            crate::dialect::RAZER_VID,
            d.def.vendor_id,
            d.pid
        );
    }
    Ok(())
}

/// Set the Razer Laptop Cooling Pad (`1532:0F43`) fan speed (`500..=3200 RPM`, 50 RPM steps).
/// Gated by `safety::gate_write(HardwareConfig)`, VID/PID `1532:0F43`, and `NEURON_COOLING_PAD_FAN_WRITE=1`.
/// Returns the quantized RPM written to the device.
pub fn set_cooling_pad_fan_rpm(d: &Device, rpm: u16) -> Result<u16> {
    crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(d.def.vendor_id))?;
    ensure_cooling_pad_target(d)?;
    let (payload, applied_rpm) = build_cooling_pad_fan_rpm_payload(rpm)?;
    if !cooling_pad_fan_write_enabled() {
        bail!(
            "cooling pad fan write (0x0D/0x01) is gated until confirmed on owner hardware — set NEURON_COOLING_PAD_FAN_WRITE=1 to enable"
        );
    }
    d.exec_classed_tx(
        COOLING_PAD_TX,
        CLASS_COOLING,
        ID_COOLING_FAN_RPM_SET,
        COOLING_PAD_DATA_SIZE,
        &payload,
        crate::safety::WriteClass::HardwareConfig,
    )
    .map_err(|e| anyhow::anyhow!("cooling pad fan RPM write (0x0D/0x01) was not accepted: {e}"))?;
    Ok(applied_rpm)
}

/// Turn off / release the Razer Laptop Cooling Pad (`1532:0F43`) fan while leaving LEDs on.
/// Gated by `safety::gate_write(BlackoutOrRelease)`, VID/PID `1532:0F43`, and `NEURON_COOLING_PAD_FAN_WRITE=1`.
pub fn set_cooling_pad_fan_off(d: &Device) -> Result<()> {
    crate::safety::gate_write(
        crate::safety::WriteClass::BlackoutOrRelease,
        Some(d.def.vendor_id),
    )?;
    ensure_cooling_pad_target(d)?;
    if !cooling_pad_fan_write_enabled() {
        bail!(
            "cooling pad fan-off write (0x0D/0x10) is gated until confirmed on owner hardware — set NEURON_COOLING_PAD_FAN_WRITE=1 to enable"
        );
    }
    d.exec_classed_tx(
        COOLING_PAD_TX,
        CLASS_COOLING,
        ID_COOLING_FAN_OFF,
        COOLING_PAD_DATA_SIZE,
        &[0x00, 0x06, 0x00, 0x00],
        crate::safety::WriteClass::BlackoutOrRelease,
    )
    .map_err(|e| anyhow::anyhow!("cooling pad fan-off write (0x0D/0x10) was not accepted: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Tests — byte-layout construction (pure, no device needed).
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The stock thumb map resolves each keypad usage to its button id (0x40..=0x4B in order) and
    /// rejects non-thumb usages, and the two tables agree on length/ordering.
    #[test]
    fn thumb_button_id_resolution() {
        assert_eq!(THUMB_STOCK_USAGES.len(), 12);
        // '1' (0x1E) is the first thumb button, '=' (0x2E) is the last.
        assert_eq!(thumb_button_id_for_usage(0x1E), Some(0x40));
        assert_eq!(thumb_button_id_for_usage(0x2E), Some(0x4B));
        // every stock usage maps to a distinct id in 0x40..=0x4B, in order.
        for (i, &u) in THUMB_STOCK_USAGES.iter().enumerate() {
            assert_eq!(thumb_button_id_for_usage(u), Some(THUMB_BUTTON_BASE + i as u8));
        }
        // a key that isn't on the stock thumb grid (e.g. 'g' = 0x0A) has no thumb button.
        assert_eq!(thumb_button_id_for_usage(0x0A), None);
    }

    #[test]
    fn dpi_stages_payload_layout() {
        // two stages 800 / 16000, active = stage 1, persisted.
        let stages = [DpiStage::symmetric(800), DpiStage::symmetric(16000)];
        let p = build_dpi_stages_payload(&stages, 1, Store::Persist).unwrap();
        assert_eq!(
            p.len(),
            DPI_STAGES_SIZE as usize,
            "buffer is the full table size"
        );
        assert_eq!(p[0], 0x01, "varstore = persist");
        assert_eq!(p[1], 2, "active byte is 1-BASED on the wire (API idx 1 = stage 2)");
        assert_eq!(p[2], 2, "count");
        // stage 0: id=1, X=800 (0x0320), Y=800
        assert_eq!(&p[3..10], &[0x01, 0x03, 0x20, 0x03, 0x20, 0x00, 0x00]);
        // stage 1: id=2, X=16000 (0x3E80), Y=16000
        assert_eq!(&p[10..17], &[0x02, 0x3E, 0x80, 0x3E, 0x80, 0x00, 0x00]);
        // remainder is zero-padded
        assert!(p[17..].iter().all(|&b| b == 0));
    }

    #[test]
    fn dpi_stages_inverts_the_read_layout() {
        // Round-trip: build a payload, then decode it with the EXACT read logic from the CLI
        // (`profile capture`: count at [2], records stride 7 from offset 3) and recover the stages.
        let stages = [
            DpiStage::symmetric(400),
            DpiStage::symmetric(3200),
            DpiStage::symmetric(6400),
        ];
        let p = build_dpi_stages_payload(&stages, 0, Store::Volatile).unwrap();
        let count = p[2] as usize;
        let mut recovered = Vec::new();
        for i in 0..count {
            let off = 3 + i * 7;
            let x = (u16::from(p[off + 1]) << 8) | u16::from(p[off + 2]);
            recovered.push(x);
        }
        assert_eq!(recovered, vec![400, 3200, 6400]);
    }

    #[test]
    fn dpi_stages_active_clamped_to_count() {
        let stages = [DpiStage::symmetric(800)];
        let p = build_dpi_stages_payload(&stages, 9, Store::Volatile).unwrap();
        assert_eq!(p[1], 1, "active clamps to the last valid stage (wire 1-based: stage 1)");
    }

    #[test]
    fn dpi_stages_rejects_empty() {
        assert!(build_dpi_stages_payload(&[], 0, Store::Volatile).is_err());
    }

    #[test]
    fn dpi_stages_rejects_overflow() {
        let many = vec![DpiStage::symmetric(800); 10]; // table holds (38-3)/7 = 5
        assert!(build_dpi_stages_payload(&many, 0, Store::Volatile).is_err());
    }

    #[test]
    fn scroll_stages_payload_layout() {
        // tactile (0x00) + free-spin (0x01), free active, volatile.
        let p = build_scroll_stages_payload(&[0x00, 0x01], 1, Store::Volatile).unwrap();
        assert_eq!(p[0], 0x00, "varstore volatile");
        assert_eq!(p[1], 1, "active = free-spin");
        assert_eq!(p[2], 2, "count");
        assert_eq!(&p[3..5], &[0x01, 0x00], "stage 1 = tactile");
        assert_eq!(&p[5..7], &[0x02, 0x01], "stage 2 = free-spin");
    }

    #[test]
    fn scroll_stages_rejects_empty() {
        assert!(build_scroll_stages_payload(&[], 0, Store::Volatile).is_err());
    }

    #[test]
    fn scroll_stage_cursor_cycles_and_wraps() {
        assert_eq!(cycle_scroll_stage(1, 1, 3), 2);
        assert_eq!(cycle_scroll_stage(2, 1, 3), 3);
        assert_eq!(cycle_scroll_stage(3, 1, 3), 1); // wrap up
        assert_eq!(cycle_scroll_stage(1, -1, 3), 3); // wrap down
        assert_eq!(cycle_scroll_stage(2, 1, 1), 1); // single stage stays put
        assert_eq!(cycle_scroll_stage(0, 1, 3), 2); // 0 is treated as stage 1
        assert_eq!(cycle_scroll_stage(1, 1, 0), 1); // 0 stages can't be invalid
    }

    #[test]
    fn scroll_getter_decodes_value_only_on_the_asked_plane() {
        // live Naga V2 Pro replies, 2026-09-29: 15/80 [00] -> [00 02], 15/80 [01] -> [01 02].
        assert_eq!(decode_scroll_getter(&[0x00, 0x02, 0x00], Store::Volatile), Some(2));
        assert_eq!(decode_scroll_getter(&[0x01, 0x02], Store::Persist), Some(2));
        assert_eq!(decode_scroll_getter(&[0x01, 0x02], Store::Volatile), None, "wrong plane echoed");
        assert_eq!(decode_scroll_getter(&[0x00, 0x00], Store::Volatile), None, "stages are 1-based");
        assert_eq!(decode_scroll_getter(&[0x00], Store::Volatile), None);
    }

    #[test]
    fn scroll_cycle_stays_inside_the_device_count() {
        // the dead-button shape: 2 enabled stages, stage 3 is rejected by the firmware.
        assert_eq!(cycle_scroll_stage(2, 1, 2), 1);
        assert_eq!(cycle_scroll_stage(1, 1, 2), 2);
    }

    #[test]
    fn scroll_stage_payload_is_store_then_stage() {
        // The wire-confirmed 0x15/0x00 layout: exactly [store, stage], 2 bytes. These are the
        // literal bytes captured off the wire as the user cycled stages (`01 01`, `01 02`).
        assert_eq!(build_scroll_stage_payload(1, Store::Persist), [0x01, 0x01]);
        assert_eq!(build_scroll_stage_payload(2, Store::Persist), [0x01, 0x02]);
        // Volatile sets the store byte to 0x00.
        assert_eq!(build_scroll_stage_payload(2, Store::Volatile), [0x00, 0x02]);
        // The stage byte passes through verbatim (no clamping — the device cycles enabled stages).
        assert_eq!(build_scroll_stage_payload(0xAB, Store::Volatile)[1], 0xAB);
    }

    #[test]
    fn store_byte_maps_volatile_zero_persist_one() {
        // The varstore byte is the single most-repeated field across every builder here; pin it.
        assert_eq!(Store::Volatile.byte(), 0x00);
        assert_eq!(Store::Persist.byte(), 0x01);
        assert_eq!(Store::from_persist(false), Store::Volatile);
        assert_eq!(Store::from_persist(true), Store::Persist);
        // Every builder threads it as byte 0; confirm consistency across them.
        assert_eq!(
            build_scroll_stage_payload(1, Store::Volatile)[0],
            Store::Volatile.byte()
        );
        let dpi = build_dpi_stages_payload(&[DpiStage::symmetric(800)], 0, Store::Persist).unwrap();
        assert_eq!(dpi[0], Store::Persist.byte());
    }

    #[test]
    fn dpi_stage_record_is_big_endian_for_asymmetric_xy() {
        // Asymmetric X != Y must serialise X then Y, each big-endian, in the {id,Xhi,Xlo,Yhi,Ylo,0,0}
        // record — the exact inverse of `capability::dpi`'s decode.
        let stages = [DpiStage { x: 1600, y: 800 }];
        let p = build_dpi_stages_payload(&stages, 0, Store::Volatile).unwrap();
        // id=1, X=1600 (0x0640), Y=800 (0x0320)
        assert_eq!(&p[3..10], &[0x01, 0x06, 0x40, 0x03, 0x20, 0x00, 0x00]);
        // Decode it back exactly as the wire-reader would and recover both axes.
        let x = (u16::from(p[4]) << 8) | u16::from(p[5]);
        let y = (u16::from(p[6]) << 8) | u16::from(p[7]);
        assert_eq!((x, y), (1600, 800));
    }

    #[test]
    fn dpi_stages_fills_max_table_exactly() {
        // The Naga table holds (0x26-3)/7 = 5 stages; exactly 5 must succeed and pack tightly.
        let five = [
            DpiStage::symmetric(400),
            DpiStage::symmetric(800),
            DpiStage::symmetric(1600),
            DpiStage::symmetric(3200),
            DpiStage::symmetric(6400),
        ];
        let p = build_dpi_stages_payload(&five, 4, Store::Volatile).unwrap();
        assert_eq!(p[2], 5, "count");
        assert_eq!(p[1], 5, "active = last (wire 1-based: stage 5)");
        // The 5th record's id is 5 and sits at offset 3 + 4*7 = 31.
        assert_eq!(p[31], 0x05);
        // 3 (header) + 5*7 (records) = 38 = the full buffer; nothing left over.
        assert_eq!(p.len(), 38);
    }

    #[test]
    fn button_remap_emits_input_to_action_rule() {
        let from = Trigger::Input {
            page: 0x09,
            usage: 0x05,
            pid: Some(crate::registry::CanonicalPid::of(0x00A8)),
        };
        let rule = button_remap(from.clone(), Action::Key { key: "f".into() }, false).unwrap();
        assert_eq!(rule.trigger, from);
        assert_eq!(rule.action, Action::Key { key: "f".into() });
    }

    #[test]
    fn button_remap_rejects_non_input_source() {
        let r = button_remap(Trigger::MicTap, Action::Noop, false);
        assert!(
            r.is_err(),
            "a remap source must be a physical Input, not MicTap"
        );
    }

    #[test]
    fn hypershift_write_shapes_layer_rules() {
        let remaps = vec![
            ButtonRemap::host(
                Trigger::Input {
                    page: 0x09,
                    usage: 0x01,
                    pid: None,
                },
                Action::Key { key: "1".into() },
                true,
            ),
            ButtonRemap::host(
                Trigger::Input {
                    page: 0x09,
                    usage: 0x02,
                    pid: None,
                },
                Action::Key { key: "2".into() },
                true,
            ),
        ];
        let rules = hypershift_write("sniper", &remaps).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].action, Action::Key { key: "1".into() });
        assert_eq!(
            rules[1].trigger,
            Trigger::Input {
                page: 0x09,
                usage: 0x02,
                pid: None
            }
        );
    }

    #[test]
    fn hypershift_write_rejects_non_input_source() {
        let bad = vec![ButtonRemap::host(Trigger::MicTap, Action::Noop, true)];
        assert!(hypershift_write("x", &bad).is_err());
    }

    #[test]
    fn host_button_remap_has_no_firmware_assignment() {
        let remap = ButtonRemap::host(
            Trigger::Input {
                page: 0x09,
                usage: 0x01,
                pid: None,
            },
            Action::Noop,
            false,
        );
        assert!(remap.assignment.is_empty());
    }

    #[test]
    fn idle_payload_is_big_endian_seconds() {
        assert_eq!(build_idle_payload(300), vec![0x01, 0x2C]); // 300 = 0x012C
        assert_eq!(build_idle_payload(120), vec![0x00, 0x78]); // 120 = 0x0078
        assert_eq!(build_idle_payload(0), vec![0x00, 0x00], "0 = never sleep");
        // Clamps to u16 max rather than wrapping.
        assert_eq!(build_idle_payload(1_000_000), vec![0xFF, 0xFF]);
    }

    #[test]
    fn polling_divisor_snaps_to_supported_rates() {
        assert_eq!(polling_divisor(1000), 1);
        assert_eq!(polling_divisor(8000), 1);
        assert_eq!(polling_divisor(500), 2);
        assert_eq!(polling_divisor(250), 4);
        assert_eq!(polling_divisor(125), 8);
        assert_eq!(polling_divisor(60), 8);
    }

    #[test]
    fn hyperpoll_bitmask_maps_extended_tiers() {
        // OpenRazer polling2 encoding: higher Hz = lower bit. Unrecognised rates snap DOWN.
        assert_eq!(hyperpoll_bitmask(8000), 0x01);
        assert_eq!(hyperpoll_bitmask(4000), 0x02);
        assert_eq!(hyperpoll_bitmask(2000), 0x04);
        assert_eq!(hyperpoll_bitmask(1000), 0x08);
        assert_eq!(hyperpoll_bitmask(500), 0x10);
        assert_eq!(hyperpoll_bitmask(250), 0x20);
        assert_eq!(hyperpoll_bitmask(125), 0x40);
        assert_eq!(hyperpoll_bitmask(60), 0x40, "below the floor snaps to 125Hz");
        assert_eq!(hyperpoll_bitmask(3000), 0x04, "between tiers snaps DOWN to 2000Hz");
    }

    #[test]
    fn in_game_polling_payload_is_extended_bitmask() {
        // The 0x00/0x40 command: [0x00, bitmask]. 8000Hz -> 0x01, 1000Hz -> 0x08.
        assert_eq!(build_in_game_polling_payload(8000), vec![0x00, 0x01]);
        assert_eq!(build_in_game_polling_payload(1000), vec![0x00, 0x08]);
        assert_eq!(build_in_game_polling_payload(125), vec![0x00, 0x40]);
    }

    #[test]
    fn in_game_polling_record_is_per_device_and_starts_unknown() {
        // PIDs no other test writes, so the process-global record can't be touched concurrently.
        assert_eq!(verified_in_game_polling(0xFEE1), None);
        record_in_game_polling(0xFEE1, 4000);
        record_in_game_polling(0xFEE2, 8000);
        assert_eq!(verified_in_game_polling(0xFEE1), Some(4000));
        assert_eq!(verified_in_game_polling(0xFEE2), Some(8000));
    }

    #[test]
    fn idle_and_ingame_writes_gated_off_by_default() {
        // Default build: neither env set -> both derived writes are gated off (the safe posture).
        std::env::remove_var("NEURON_IDLE_WRITE");
        std::env::remove_var("NEURON_INGAME_POLL_WRITE");
        #[cfg(not(feature = "idle-power-write"))]
        assert!(!idle_write_enabled());
        #[cfg(not(feature = "ingame-poll-write"))]
        assert!(!ingame_poll_write_enabled());
    }

    #[test]
    fn gaming_mode_suppresses_only_enabled_chords() {
        let gm = GamingMode::from_profile(true, false, true, false);
        assert!(gm.any());
        assert!(gm.suppresses(Chord::AltTab));
        assert!(!gm.suppresses(Chord::Win));
        assert!(gm.suppresses(Chord::AltF4));
        // An all-off policy installs no hook.
        let off = GamingMode::default();
        assert!(!off.any());
        assert!(!off.suppresses(Chord::AltTab));
    }

    #[test]
    fn hex_slice_formats_uppercase() {
        assert_eq!(hex_slice(&[0x0a, 0xff, 0x00]), "0A FF 00");
    }

    #[test]
    fn writes_pause_gate_defaults_off_and_toggles() {
        // Default posture: writes are NOT paused (the kill-switch is opt-in). Toggle round-trips.
        let _serial = crate::transport::mock::test_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _gate = crate::safety::GATE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let saved = writes_paused();
        set_writes_paused(false);
        assert!(!writes_paused(), "default/cleared = writes allowed");
        set_writes_paused(true);
        assert!(writes_paused(), "paused = the kill-switch is engaged");
        set_writes_paused(false);
        assert!(!writes_paused());
        set_writes_paused(saved);
    }

    #[test]
    fn snap_tap_payload_layout_default_ad_pair() {
        // OpenRazer #2754: [profile 0x01, reserved 0x00, enabled, {a, b, 0x00} * 4].
        let p = build_snap_tap_payload(&[SnapTapPair::ad()], true).unwrap();
        assert_eq!(p.len(), SNAP_TAP_SIZE as usize, "buffer is the full 0x0F report");
        assert_eq!(p[0], 0x01, "profile 1");
        assert_eq!(p[1], 0x00, "reserved");
        assert_eq!(p[2], 0x01, "enabled");
        assert_eq!(&p[3..6], &[SNAP_TAP_KEY_A, SNAP_TAP_KEY_D, 0x00], "A=0x04, D=0x07");
        assert!(p[6..].iter().all(|&b| b == 0), "remaining pair slots zeroed");
    }

    #[test]
    fn snap_tap_payload_disable_zeroes_pairs() {
        // enable=false (or an empty list) writes profile header [0x01, 0x00], enabled=0, zeroed slots.
        let off = build_snap_tap_payload(&[SnapTapPair::ad()], false).unwrap();
        assert_eq!(&off[0..3], &[0x01, 0x00, 0x00], "disabled");
        assert!(off[3..].iter().all(|&b| b == 0));
        let empty = build_snap_tap_payload(&[], true).unwrap();
        assert_eq!(&empty[0..3], &[0x01, 0x00, 0x00], "empty pair list disables");
        assert!(empty[3..].iter().all(|&b| b == 0));
    }

    #[test]
    fn snap_tap_payload_packs_multiple_pairs() {
        let pairs = [
            SnapTapPair { a: 0x04, b: 0x07 }, // A / D
            SnapTapPair { a: 0x1A, b: 0x16 }, // W / S
        ];
        let p = build_snap_tap_payload(&pairs, true).unwrap();
        assert_eq!(&p[0..3], &[0x01, 0x00, 0x01]);
        assert_eq!(&p[3..9], &[0x04, 0x07, 0x00, 0x1A, 0x16, 0x00]);
    }

    #[test]
    fn snap_tap_payload_rejects_overflow() {
        // The 0x0F report holds at most 4 pairs.
        let many = vec![SnapTapPair::ad(); 5];
        assert!(build_snap_tap_payload(&many, true).is_err());
    }

    #[test]
    fn snap_tap_write_gated_off_by_default() {
        // Default build: no env, no feature -> the device write is gated off (the safe posture). The
        // BUILDER above still works + is tested; only the device-write boundary is held.
        std::env::remove_var("NEURON_SNAP_TAP_WRITE");
        #[cfg(not(feature = "snap-tap-write"))]
        assert!(!snap_tap_write_enabled());
    }

    #[test]
    #[cfg(not(feature = "hyperscroll-write"))]
    fn scroll_write_gated_off_by_default() {
        // With neither gate set (the default build), the builder still works but the device-write
        // path is gated. This guards the *default* posture; the `hyperscroll-write` feature build
        // intentionally flips it on, so that build skips this assertion.
        // (We can't construct a Device here; this asserts the gate predicate, which is the guard.)
        std::env::remove_var("NEURON_HYPERSCROLL_WRITE");
        assert!(!hyperscroll_write_enabled());
    }

    // ── FAULT-INJECTION over a REAL verify-gated write ─────────────────────────────────────────
    // These are the first tests in which `verify_getter` actually EXECUTES (every earlier test in
    // this module stops at payload builders and gate booleans — the module used to admit "we can't
    // construct a Device here"). `Device::with_transport` + the phantom close that gap, and the
    // fault variants drive the exact firmware misbehaviours the mock was built to model.
    //
    // Target: `set_lift_off_distance` — a real, UNGATED verify-gated write (SET 0x0B/0x0B, then
    // `verify_getter` on 0x0B/0x85 expecting `[mode, level]` at offset 2), so the whole
    // conversation (ensure_custody → SET → verify read-back) runs with zero env/feature gating.

    use crate::transport::mock::{Fault, MockDevice};
    use std::sync::Arc;

    /// A phantom that answers the LOD conversation HONESTLY: the mode getter says the Naga is
    /// already in its custody mode (normal, so `ensure_custody` writes nothing), the SET ACKs, and
    /// the LOD getter reports the written level back at the layout `verify_getter` inspects.
    fn honest_lod_phantom(level: u8) -> Arc<MockDevice> {
        Arc::new(
            MockDevice::razer(0x00A8, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_SET, &[])
                // getter layout: [0x00, 0x04, mode, level] — expect is checked at offset 2.
                .answering(
                    CLASS_SENSOR,
                    ID_LOD_GET,
                    &[0x00, 0x04, LOD_MODE_SYMMETRIC, level],
                ),
        )
    }

    #[test]
    fn firmware_custody_returns_a_device_left_in_driver_mode_to_normal() {
        let phantom = Arc::new(
            MockDevice::razer(0x00A8, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[DRIVER_MODE])
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_SET, &[]),
        );
        assert_eq!(ensure_custody(&lod_device(&phantom)), DRIVER_MODE, "reports the prior mode");
        assert_eq!(
            phantom.asked(),
            vec![(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET), (CLASS_DEVICE_MODE, ID_DEVICE_MODE_SET)]
        );
    }

    #[test]
    fn driver_custody_still_takes_driver_mode() {
        let mut def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        def.custody = Some(crate::registry::Custody::Driver);
        let phantom = Arc::new(
            MockDevice::razer(0x00A8, "phantom driver-custody mouse")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_SET, &[]),
        );
        ensure_custody(&Device::with_transport(def, 0x00A8, Box::new(phantom.handle())));
        assert_eq!(
            phantom.asked(),
            vec![(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET), (CLASS_DEVICE_MODE, ID_DEVICE_MODE_SET)]
        );
    }

    fn lod_device(phantom: &Arc<MockDevice>) -> Device {
        let def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        Device::with_transport(def, 0x00A8, Box::new(phantom.handle()))
    }

    /// The control run: with an honest phantom the whole write+verify conversation succeeds. This
    /// is what gives the fault runs below their teeth — same plumbing, only the fault differs.
    #[test]
    fn lod_write_verifies_against_an_honest_read_back() {
        let _gate = crate::safety::GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _root = crate::authoring::test_run_root();
        let phantom = honest_lod_phantom(2);
        set_lift_off_distance(&lod_device(&phantom), 2).expect("honest echo must verify");
        // the conversation actually happened: mode getter, LOD set, LOD read-back — in order.
        assert_eq!(
            phantom.asked(),
            vec![
                (CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET),
                (CLASS_SENSOR, ID_LOD_SET),
                (CLASS_SENSOR, ID_LOD_GET),
            ]
        );
    }

    /// THE SHORT-READ PROPERTY: a device that can only ever deliver partial frames must NEVER
    /// produce a trusted write. Before `get_feature` returned a byte count, this test could not
    /// exist — a truncated reply was completed by the caller's zeroed buffer, and the razer
    /// dialect happily parsed the zero-fill. Now a short frame is treated as silence, the poll
    /// loop times out, and the write surfaces an error instead of a false "landed".
    #[test]
    fn a_short_reading_device_never_yields_a_trusted_write() {
        let mut phantom = MockDevice::razer(0x00A8, "phantom naga")
            .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
            .answering(CLASS_SENSOR, ID_LOD_SET, &[])
            .answering(
                CLASS_SENSOR,
                ID_LOD_GET,
                &[0x00, 0x04, LOD_MODE_SYMMETRIC, 2],
            );
        // Every conversation (including each poll-loop re-arm) consumes one fault: queue enough
        // that the device is short-read for the ENTIRE exchange, however many re-arms happen.
        for _ in 0..64 {
            phantom = phantom.faulting(Fault::ShortRead(12));
        }
        let phantom = Arc::new(phantom);
        let err = set_lift_off_distance(&lod_device(&phantom), 2)
            .expect_err("a 12-byte reply must never verify a write");
        // Pin the SHAPE, not just the failure: a partial frame is not a message, so the SET itself
        // is refused at the transport ("not accepted", from the timed-out poll loop) — the write is
        // never even provisionally believed, so no verify runs. Asserting the specific wording
        // stops a future regression from passing this test with the wrong failure (e.g. a verify
        // that ran against zero-fill and happened to mismatch).
        let msg = format!("{err}");
        assert!(
            msg.contains("was not accepted") && msg.contains("timed out"),
            "expected a transport-level refusal of the SET, got: {msg}"
        );
    }

    /// THE PARROT PROPERTY: firmware that ACKs SUCCESS with an EMPTY body (the Seiren's observed
    /// behaviour) must fail the verify — the read-back reports zeros where the written
    /// `[mode, level]` should re-appear, and `verify_getter` refuses to trust the write.
    #[test]
    fn a_parroting_device_fails_the_verify_instead_of_faking_success() {
        let phantom = Arc::new(
            MockDevice::razer(0x00A8, "phantom parrot")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .parroting(),
        );
        let err = set_lift_off_distance(&lod_device(&phantom), 2)
            .expect_err("an empty-body SUCCESS echo must not verify");
        assert!(
            format!("{err}").contains("VERIFY FAILED"),
            "the parrot must be caught BY THE VERIFY (not an I/O error): {err}"
        );
    }

    /// Mid-conversation unplug: `Fault::Yank` during the SET must surface as an error from the
    /// write — and the verify read-back must never run against a dead handle and "pass".
    #[test]
    fn a_yanked_device_surfaces_an_error_not_a_trusted_write() {
        let phantom = Arc::new(
            MockDevice::razer(0x00A8, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_SET, &[])
                .answering(
                    CLASS_SENSOR,
                    ID_LOD_GET,
                    &[0x00, 0x04, LOD_MODE_SYMMETRIC, 2],
                )
                .faulting(Fault::Yank),
        );
        set_lift_off_distance(&lod_device(&phantom), 2)
            .expect_err("an unplugged device must never yield a trusted write");
    }

    #[test]
    fn lod_getter_and_verify_fall_back_from_zero_0b85_to_0b8b() {
        struct EnvReset(&'static str);
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var(self.0);
            }
        }
        let _gate = crate::safety::GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _root = crate::authoring::test_run_root();
        const BASILISK_LOD_PID: u16 = 0xFE07;
        let _ = crate::feel_intent::clear(BASILISK_LOD_PID);

        let phantom = Arc::new(
            MockDevice::razer(BASILISK_LOD_PID, "phantom basilisk")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_SET, &[])
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x00, 0x00, 0x00])
                .answering(CLASS_SENSOR, ID_LOD_GET_ALT, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 2]),
        );
        let dev = dpi_device(&phantom, BASILISK_LOD_PID);
        std::env::remove_var("NEURON_LOD_WRITE");
        std::env::remove_var("NEURON_LOD_ASYNC_WRITE");
        assert!(set_lift_off_distance(&dev, 2).is_err(), "non-Focus-Pro LOD write stays gated by default");
        assert!(phantom.asked().is_empty(), "gated LOD write must emit zero reports");
        assert!(set_lift_off_asymmetric(&dev, 10, 4).is_err(), "non-Focus-Pro async LOD write stays gated");

        // Calibration bytes on 0x0B/0x85 without `[0x00, 0x04]` selector must not impersonate LOD or async LOD.
        let calib_noise = Arc::new(
            MockDevice::razer(BASILISK_LOD_PID, "phantom basilisk calib")
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x12, 0x34, LOD_MODE_ASYMMETRIC, 0x09, 0x05, 0x02])
                .answering(CLASS_SENSOR, ID_LOD_GET_ALT, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 1]),
        );
        let calib_dev = dpi_device(&calib_noise, BASILISK_LOD_PID);
        assert_eq!(lift_off_async(&calib_dev), None);
        assert_eq!(lift_off_distance(&calib_dev).unwrap(), 1);
        assert!(!supports_lod_async(&calib_dev));

        {
            std::env::set_var("NEURON_LOD_WRITE", "1");
            let _reset = EnvReset("NEURON_LOD_WRITE");
            set_lift_off_distance(&dev, 2).expect("0x0B/0x8B fallback verifies when NEURON_LOD_WRITE=1");
            assert_eq!(lift_off_distance(&dev).unwrap(), 2);
            assert!(phantom.asked().contains(&(CLASS_SENSOR, ID_LOD_GET_ALT)));
            assert_eq!(
                crate::feel_intent::get(BASILISK_LOD_PID).and_then(|i| i.lod),
                Some(crate::feel_intent::LodIntent::Symmetric { level: 2 })
            );
        }

        // Async opt-in on a device whose 0x0B/0x85 lacks `[0x00, 0x04]` selector must STILL refuse 0x0B/0x05 writes.
        {
            std::env::set_var("NEURON_LOD_ASYNC_WRITE", "1");
            let _reset = EnvReset("NEURON_LOD_ASYNC_WRITE");
            assert!(set_lift_off_asymmetric(&calib_dev, 10, 4).is_err());
        }

        let both_zero = Arc::new(
            MockDevice::razer(BASILISK_LOD_PID, "phantom dead sensor")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x00, 0x00, 0x00])
                .answering(CLASS_SENSOR, ID_LOD_GET_ALT, &[0x00, 0x04, 0x00, 0x00]),
        );
        assert!(
            lift_off_distance(&dpi_device(&both_zero, BASILISK_LOD_PID)).is_err(),
            "zero modes on both getters must error instead of faking level 0"
        );
        let _ = crate::feel_intent::clear(BASILISK_LOD_PID);
    }

    #[test]
    fn reassert_feel_restores_lod_only_when_it_disagrees() {
        let _gate = crate::safety::GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _root = crate::authoring::test_run_root();
        const LOD_REASSERT_PID: u16 = 0x00A8;
        const UNPROVEN_PID: u16 = 0xFE09;
        let _ = crate::feel_intent::clear(LOD_REASSERT_PID);
        let _ = crate::feel_intent::clear(UNPROVEN_PID);

        let matching = Arc::new(
            MockDevice::razer(LOD_REASSERT_PID, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 2]),
        );
        let intent = crate::feel_intent::FeelIntent {
            lod: Some(crate::feel_intent::LodIntent::Symmetric { level: 2 }),
            ..Default::default()
        };
        let healed = reassert_feel(&dpi_device(&matching, LOD_REASSERT_PID), &intent).unwrap();
        assert!(healed.is_empty(), "matching LOD skips SET write");
        assert!(!matching.asked().contains(&(CLASS_SENSOR, ID_LOD_SET)));

        // Asymmetric reassert must NEVER trigger 0x0B/0x05 writes on a non-Focus-Pro PID just because 0x0B/0x8B answered.
        let unproven_basilisk = Arc::new(
            MockDevice::razer(UNPROVEN_PID, "phantom basilisk")
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x00, 0x00, 0x00])
                .answering(CLASS_SENSOR, ID_LOD_GET_ALT, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 1]),
        );
        let async_intent = crate::feel_intent::FeelIntent {
            lod: Some(crate::feel_intent::LodIntent::Asymmetric { lift: 10, landing: 4 }),
            ..Default::default()
        };
        let healed_async = reassert_feel(&dpi_device(&unproven_basilisk, UNPROVEN_PID), &async_intent).unwrap();
        assert!(healed_async.is_empty());
        assert!(!unproven_basilisk.asked().iter().any(|(_, id)| *id == ID_LOD_ASYNC_SET || *id == ID_LOD_ASYNC_ENABLE));

        // A failed LOD write must not record any intent (post-verify recording).
        let fail_lod = Arc::new(
            MockDevice::razer(LOD_REASSERT_PID, "phantom fail lod")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_SET, &[])
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 0]),
        );
        assert!(set_lift_off_distance(&dpi_device(&fail_lod, LOD_REASSERT_PID), 2).is_err());
        assert!(crate::feel_intent::get(LOD_REASSERT_PID).is_none());

        struct StatefulLodTransport {
            inner: Box<dyn crate::transport::Transport>,
            level: std::sync::atomic::AtomicU8,
        }
        impl crate::transport::Transport for StatefulLodTransport {
            fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
                if buf.len() >= 13 && buf[7] == CLASS_SENSOR && buf[8] == ID_LOD_SET {
                    self.level.store(buf[12], std::sync::atomic::Ordering::SeqCst);
                }
                self.inner.set_feature(buf)
            }
            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                let n = self.inner.get_feature(buf)?;
                if n >= 90 && buf[7] == CLASS_SENSOR && buf[8] == ID_LOD_GET {
                    let lvl = self.level.load(std::sync::atomic::Ordering::SeqCst);
                    let delta = buf[12] ^ lvl;
                    buf[12] = lvl;
                    buf[89] ^= delta;
                }
                Ok(n)
            }
        }
        let drifted_mock = Arc::new(
            MockDevice::razer(LOD_REASSERT_PID, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_SENSOR, ID_LOD_SET, &[])
                .answering(CLASS_SENSOR, ID_LOD_GET, &[0x00, 0x04, LOD_MODE_SYMMETRIC, 0]),
        );
        let def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        let drifted_dev = Device::with_transport(
            def,
            LOD_REASSERT_PID,
            Box::new(StatefulLodTransport {
                inner: Box::new(drifted_mock.handle()),
                level: std::sync::atomic::AtomicU8::new(0),
            }),
        );
        let healed = reassert_feel(&drifted_dev, &intent).unwrap();
        assert_eq!(healed, vec!["lod 2".to_string()]);
        assert!(drifted_mock.asked().contains(&(CLASS_SENSOR, ID_LOD_SET)));
        let _ = crate::feel_intent::clear(LOD_REASSERT_PID);
    }
    // ── PROVENANCE: a claim only stands if the write did ───────────────────────────────────────
    // `capability::set_dpi` records the value in `dpi_origin` (and, for a durable cause, in
    // `feel_intent`) BEFORE the bytes go out, because the device can announce faster than the
    // setter returns. The rollback is what keeps that honest. These drive the real funnel against a
    // phantom that refuses the write, so a regression that deleted the rollback would fail here —
    // the `dpi_origin` unit tests only pin the ledger's own bookkeeping, not its call sites.

    // Pids with no entry in any real `feel-intent.toml`, so these judge the ledger alone — and ONE
    // EACH, because the ledger is process-global and cargo runs these two in parallel: sharing a pid
    // let one test's cleanup erase the other's stamp mid-assertion.
    const REFUSED_PID: u16 = 0xFE03;
    const LANDED_PID: u16 = 0xFE04;

    fn dpi_device(phantom: &Arc<MockDevice>, pid: u16) -> Device {
        let def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        Device::with_transport(def, pid, Box::new(phantom.handle()))
    }

    #[test]
    fn a_refused_dpi_write_does_not_leave_a_claim_behind() {
        use crate::dpi_origin::{classify, expect, forget, Cause, Origin};
        let phantom = Arc::new(
            MockDevice::razer(REFUSED_PID, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .faulting(Fault::Yank),
        );
        let d = dpi_device(&phantom, REFUSED_PID);

        forget(REFUSED_PID, &d.dpi_unit);
        let _ = expect(REFUSED_PID, &d.dpi_unit, 30000, Cause::Momentary); // a write that DID land, earlier

        crate::capability::set_dpi(&d, 800, 800, Store::Volatile, Cause::Momentary)
            .expect_err("a yanked device must not yield a trusted write");

        assert_ne!(
            classify(REFUSED_PID, &d.dpi_unit, 800),
            Origin::Echo(Cause::Momentary),
            "the ledger claimed a value the device never took, so a later drift to it would be waved through as our own echo"
        );
        assert_eq!(
            classify(REFUSED_PID, &d.dpi_unit, 30000),
            Origin::Echo(Cause::Momentary),
            "rolling back the failed write must not also erase the last one that succeeded"
        );
        forget(REFUSED_PID, &d.dpi_unit);
    }

    #[test]
    fn a_dpi_write_that_lands_keeps_its_claim() {
        use crate::dpi_origin::{classify, forget, Cause, Origin};
        // The control run: same plumbing, no fault. Without this, the test above would pass just as
        // well against a funnel that never stamped anything at all.
        let phantom = Arc::new(
            MockDevice::razer(LANDED_PID, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .answering(CLASS_DPI, 0x05, &[]) // set_dpi, per the Naga def
                .answering(CLASS_DPI, 0x85, &[0, 0x03, 0x20, 0x03, 0x20]),
        );
        let d = dpi_device(&phantom, LANDED_PID);

        forget(LANDED_PID, &d.dpi_unit);
        crate::capability::set_dpi(&d, 800, 800, Store::Volatile, Cause::Momentary)
            .expect("the honest phantom accepts the write");
        assert_eq!(classify(LANDED_PID, &d.dpi_unit, 800), Origin::Echo(Cause::Momentary));
        forget(LANDED_PID, &d.dpi_unit);
    }

    #[test]
    fn a_profile_dpi_for_a_sleeping_mouse_waits_for_its_wake() {
        use crate::dpi_origin::Cause;
        const ASLEEP_PID: u16 = 0xFE05;
        const YANKED_PID: u16 = 0xFE06;
        let _gate = crate::safety::GATE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // feel-intent.toml lives in the run root, which other tests repoint while they run.
        let _root = crate::authoring::test_run_root();
        let _ = crate::feel_intent::clear(ASLEEP_PID);
        let _ = crate::feel_intent::clear(YANKED_PID);

        // Asleep: every request goes unanswered, the dialect's resends included.
        let asleep = Arc::new(
            (0..16).fold(
                MockDevice::razer(ASLEEP_PID, "phantom naga")
                    .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE]),
                |m, _| m.faulting(Fault::Silence),
            ),
        );
        crate::capability::set_dpi(&dpi_device(&asleep, ASLEEP_PID), 1600, 1600, Store::Volatile, Cause::UserApplied)
            .expect_err("a silent device yields no trusted write");
        assert_eq!(
            crate::feel_intent::get(ASLEEP_PID).and_then(|i| i.dpi),
            Some((1600, 1600)),
            "a device that never answered keeps the intent its wake reassert heals from"
        );

        let yanked = Arc::new(
            MockDevice::razer(YANKED_PID, "phantom naga")
                .answering(CLASS_DEVICE_MODE, ID_DEVICE_MODE_GET, &[NORMAL_MODE])
                .faulting(Fault::Yank),
        );
        crate::capability::set_dpi(&dpi_device(&yanked, YANKED_PID), 1600, 1600, Store::Volatile, Cause::UserApplied)
            .expect_err("a yanked device yields no trusted write");
        assert!(crate::feel_intent::get(YANKED_PID).is_none(), "a write that failed outright leaves no claim");

        let _ = crate::feel_intent::clear(ASLEEP_PID);
        let _ = crate::feel_intent::clear(YANKED_PID);
    }

    #[test]
    fn cooling_pad_fan_payload_validates_bounds_and_snaps_50rpm_steps() {
        let zero_err = build_cooling_pad_fan_rpm_payload(0).unwrap_err().to_string();
        assert!(zero_err.contains("--off"), "expected --off hint for rpm=0, got: {zero_err}");
        assert!(build_cooling_pad_fan_rpm_payload(499).is_err());
        assert!(build_cooling_pad_fan_rpm_payload(3201).is_err());

        assert_eq!(build_cooling_pad_fan_rpm_payload(500).unwrap(), ([0x01, 0x05, 10, 0], 500));
        assert_eq!(build_cooling_pad_fan_rpm_payload(1500).unwrap(), ([0x01, 0x05, 30, 0], 1500));
        assert_eq!(build_cooling_pad_fan_rpm_payload(1525).unwrap(), ([0x01, 0x05, 31, 0], 1550));
        assert_eq!(build_cooling_pad_fan_rpm_payload(3200).unwrap(), ([0x01, 0x05, 64, 0], 3200));
    }

    #[test]
    fn cooling_pad_fan_wire_bytes_crc_and_gates_match_verified_spec() {
        let _lock = crate::safety::GATE_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        struct ResetGate;
        impl Drop for ResetGate {
            fn drop(&mut self) {
                set_writes_paused(false);
                std::env::remove_var("NEURON_COOLING_PAD_FAN_WRITE");
            }
        }
        let _reset = ResetGate;
        let def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-laptop-cooling-pad.toml")).unwrap();
        let mock = Arc::new(
            MockDevice::razer(COOLING_PAD_PID, "Razer Laptop Cooling Pad")
                .answering(CLASS_COOLING, ID_COOLING_FAN_RPM_SET, &[0x01, 0x05, 30, 0x00])
                .answering(CLASS_COOLING, ID_COOLING_FAN_OFF, &[0x00, 0x06, 0x00, 0x00]),
        );
        let dev = Device::with_transport(def.clone(), COOLING_PAD_PID, Box::new(mock.handle()));

        // Refused when writes are paused, even with NEURON_COOLING_PAD_FAN_WRITE=1
        std::env::set_var("NEURON_COOLING_PAD_FAN_WRITE", "1");
        set_writes_paused(true);
        assert!(set_cooling_pad_fan_rpm(&dev, 1500).is_err());
        assert!(set_cooling_pad_fan_off(&dev).is_err());
        set_writes_paused(false);
        assert!(mock.log().is_empty());

        // Refused without NEURON_COOLING_PAD_FAN_WRITE=1
        std::env::remove_var("NEURON_COOLING_PAD_FAN_WRITE");
        assert!(set_cooling_pad_fan_rpm(&dev, 1500).is_err());
        assert!(set_cooling_pad_fan_off(&dev).is_err());
        assert!(mock.log().is_empty());

        // Refused on wrong PID even when gate is enabled
        std::env::set_var("NEURON_COOLING_PAD_FAN_WRITE", "1");
        let wrong_dev = Device::with_transport(def, 0x00A8, Box::new(mock.handle()));
        assert!(set_cooling_pad_fan_rpm(&wrong_dev, 1500).is_err());
        assert!(set_cooling_pad_fan_off(&wrong_dev).is_err());

        // Exact wire bytes + CRC on PID 0x0F43
        let applied = set_cooling_pad_fan_rpm(&dev, 1500).unwrap();
        assert_eq!(applied, 1500);
        set_cooling_pad_fan_off(&dev).unwrap();

        let sent = mock.log();
        assert_eq!(sent.len(), 2);
        // 0x0D/0x01 1500 RPM: report[2]=tx=0x02, report[6]=size=0x03, report[7..9]=0D 01,
        // report[9..13]=01 05 1E 00, report[89]=CRC=30 ^ 0x0B = 0x15
        assert_eq!(sent[0][2], 0x02);
        assert_eq!(sent[0][6], 0x03);
        assert_eq!(&sent[0][7..13], &[0x0D, 0x01, 0x01, 0x05, 30, 0x00]);
        assert_eq!(sent[0][89], 30 ^ 0x0B);

        // 0x0D/0x10 fan off: report[2]=tx=0x02, report[6]=size=0x03, report[7..13]=0D 10 00 06 00 00,
        // report[89]=CRC=0x18
        assert_eq!(sent[1][2], 0x02);
        assert_eq!(sent[1][6], 0x03);
        assert_eq!(&sent[1][7..13], &[0x0D, 0x10, 0x00, 0x06, 0x00, 0x00]);
        assert_eq!(sent[1][89], 0x18);

        // Refused on wrong VID even when PID matches 0x0F43
        let mut wrong_vid_def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-laptop-cooling-pad.toml")).unwrap();
        wrong_vid_def.vendor_id = 0x046D;
        let wrong_vid_dev = Device::with_transport(wrong_vid_def, COOLING_PAD_PID, Box::new(mock.handle()));
        assert!(set_cooling_pad_fan_rpm(&wrong_vid_dev, 1500).is_err());
        assert!(set_cooling_pad_fan_off(&wrong_vid_dev).is_err());

        std::env::remove_var("NEURON_COOLING_PAD_FAN_WRITE");
    }

    #[test]
    fn cooling_pad_custody_is_firmware_and_brightness_targets_led_zero() {
        let def: crate::registry::DeviceDef =
            toml::from_str(include_str!("../devices/razer-laptop-cooling-pad.toml")).unwrap();
        assert_eq!(def.custody(), crate::registry::Custody::Firmware);
        assert!(
            !crate::registry::Registry::load().unwrap().razer_macro_key_pids().contains(&COOLING_PAD_PID),
            "cooling pad must never be classified as a driver-custody Razer macro-key keyboard"
        );

        // Verify capability::set_brightness uses [0x01, 0x00, level] (NOT Naga's hardcoded 0x04)
        // and reads back [0x01, 0x00, level] without flipping device_mode.
        let mock = Arc::new(
            MockDevice::razer(COOLING_PAD_PID, "Razer Laptop Cooling Pad")
                .answering(0x0F, 0x04, &[0x01, 0x00, 127])
                .answering(0x0F, 0x84, &[0x01, 0x00, 127]),
        );
        let dev = Device::with_transport(def, COOLING_PAD_PID, Box::new(mock.handle()));
        crate::capability::set_brightness(&dev, 50, Store::Persist).unwrap();
        let sent = mock.log();
        assert_eq!(sent.len(), 2);
        // Set brightness: tx=0x02, 0x0F/0x04, args=[0x01, 0x00, 127]
        assert_eq!(sent[0][2], 0x02);
        assert_eq!(&sent[0][7..12], &[0x0F, 0x04, 0x01, 0x00, 127]);
        // Read-back brightness: 0x0F/0x84, args=[0x01, 0x00]
        assert_eq!(&sent[1][7..11], &[0x0F, 0x84, 0x01, 0x00]);
    }
}
