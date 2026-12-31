// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Automatic device synthesis — the generalization of the hand-written `devices/*.toml`s.
//!
//! The two builtin defs were reverse-engineered by probing the `razer_report` getter space
//! and watching the device answer SUCCESS / UNSUPPORTED per command. That loop is mechanical,
//! so this module runs it automatically: probe an unknown Razer control pipe against the
//! UNIVERSAL COMMAND CATALOG (the union of the proven builtin specs — cross-checked with `OpenRazer`,
//! hardware-verified on the Naga V2 Pro + `BlackWidow` Chroma V2), keep exactly the commands the
//! device says yes to, detect the lighting dialect from which lighting getters answer, measure
//! the link's real round-trip to pick `stream_wait_us`, and assemble a complete [`DeviceDef`].
//!
//! The synthesized def is then written to `devices/auto/razer-<pid>.toml` — from that moment
//! it is ORDINARY CONFIG, loaded by [`crate::registry::Registry::load`] like any other file,
//! editable and (by copying into `devices/`) promotable to a curated def that shadows it.
//! Discovery happens once per device; the file is the memo.
//!
//! What synthesis intentionally does NOT do:
//! * no writes — the probe is getter-only (ids ≥ 0x80 / documented read opcodes). Setters are
//!   emitted only when their PAIRED getter answered, mirroring how the builtins were proven.
//! * no capture-only commands — `set_scroll_stage` (wire-captured) and `[side_plates]`
//!   (push-report map) can't be discovered by asking; they stay per-device curated config.
//! * no write-side transaction-id search — writes don't echo honesty (the Chroma V2's wrong-tx
//!   lighting writes ACK'd then no-op'd). Getters are retried across the tx cohorts, because a
//!   board that holds lighting reads to one cohort answers only there; the tx a keyboard's
//!   backlight read answers at becomes its lighting tx, and the first-light heal verifies writes.
//!
//! Priors come from the keyboard atlas ([`crate::atlas`]): which tx and collection to try first,
//! the LED a keyboard's effects address, and the matrix size no getter reveals.

use crate::lighting::{LightingDef, Protocol};
use crate::registry::{CommandSpec, ControlInterface, DefOrigin, DeviceDef, Mode, Registry};
use crate::transport::{self, HidDeviceInfo, Transport};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The `razer_report` bus signature — now OWNED by the dialect that defines the family
/// ([`crate::dialect`], `RazerDialect::claims`); re-exported here so the `neuron::synth::RAZER_VID`
/// / `RAZER_FEATURE_LEN` paths the app/CLI already resolve through keep compiling unchanged, and
/// synth's own probe filters below stay one edit from the signature's single home.
pub use crate::dialect::{RAZER_FEATURE_LEN, RAZER_VID};

/// The dialect registry: adoption below routes pipes to families by CLAIMING (the
/// generalization of the old hardcoded razer signature test). The trait itself needs no
/// import — its methods resolve directly on the registry's `dyn Dialect` handles.
use crate::dialect::dialects;

/// Evidence-carrying wrappers (DIALECT-RND "provenance as types", phase 1). A `Proven<T>` can
/// only be minted by the probe loop that OBSERVED the device answer; `Heuristic<T>` is era
/// inference. `emit_toml` derives its heuristic-warning comments MECHANICALLY from which fields
/// wear which wrapper — the file's honesty is a property of the types, not hand-maintained
/// prose. Phase 2 (future) pushes `Proven` outward through registry/write seams.
pub struct Proven<T>(T);
impl<T> Proven<T> {
    /// Private: only this module's probe path mints a `Proven` — downstream code cannot forge one
    /// (there is no public constructor). That privacy IS the compile-time honesty guarantee.
    fn mint(v: T) -> Self {
        Proven(v)
    }
    pub fn get(&self) -> &T {
        &self.0
    }
    pub fn into_inner(self) -> T {
        self.0
    }
}
/// Era-inference, freely constructible (`Heuristic(x)`) — the opposite of `Proven`: a value that
/// reached the def by reasoning about the device class, not by watching the device answer.
pub struct Heuristic<T>(pub T);

/// The Razer transaction-id cohorts, tried in this order after any the keyboard atlas names
/// (ledger `razer/tx/keyboard-cohorts`). The Chroma V2 answers getters at all four; the Naga's
/// receiver only at 0x1F and 0x3F (live 2026-11-16); openrazer reads the BlackWidow V3 at 0x3F.
const COHORTS: [u8; 4] = crate::dialect::RAZER_COHORTS;

/// The first cohort, which `discover` also uses.
#[cfg(test)]
const PROBE_TX: u8 = COHORTS[0];

/// `first` followed by every [`COHORTS`] entry it lacks.
fn cohort_order(first: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for &tx in first.iter().chain(COHORTS.iter()) {
        if !out.contains(&tx) {
            out.push(tx);
        }
    }
    out
}

/// A setter emitted alongside its proven getter (never probed — writes are not probes).
struct Setter {
    name: &'static str,
    class: u8,
    id: u8,
    size: u8,
}

/// One universal-catalog getter: probed read-only; if the device answers SUCCESS the getter
/// (with `args` baked in, exactly as the builtins bake them) and its paired setters join the
/// synthesized command map. Specs are byte-identical to the hand-verified builtin TOMLs.
struct CatalogEntry {
    name: &'static str,
    class: u8,
    id: u8,
    size: u8,
    args: &'static [u8],
    setters: &'static [Setter],
    /// Does an answer here prove the board has ADDRESSABLE LIGHTING?
    ///
    /// Class alone does not. The legacy-era lighting getters live in class 0x03 — but so does
    /// `game_mode` (0x03/0x80), which is a keyboard POLICY read about the Win-key kill and says
    /// nothing whatsoever about LEDs. Inferring "legacy lighting" from `class == 0x03` therefore
    /// grew a full lighting block, with unprobed 0x03/0x0A + 0x03/0x0B writes at tx 0x3F, on any
    /// board that merely answered the game-mode getter. Evidence is per-COMMAND, so it is recorded
    /// per-command.
    proves_lighting: bool,
}

/// The universal command catalog — the union of the builtin defs' command maps.
const CATALOG: &[CatalogEntry] = &[
    CatalogEntry { name: "firmware_version", class: 0x00, id: 0x81, size: 0x02, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "serial", class: 0x00, id: 0x82, size: 0x16, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "device_mode", class: 0x00, id: 0x84, size: 0x02, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry {
        name: "polling_rate", class: 0x00, id: 0x85, size: 0x01, args: &[],
        setters: &[Setter { name: "set_polling", class: 0x00, id: 0x05, size: 0x01 }], proves_lighting: false,
    },
    CatalogEntry {
        name: "polling2", class: 0x00, id: 0xC0, size: 0x01, args: &[],
        setters: &[Setter { name: "set_polling2", class: 0x00, id: 0x40, size: 0x02 }], proves_lighting: false,
    },
    CatalogEntry {
        name: "dpi", class: 0x04, id: 0x85, size: 0x07, args: &[],
        setters: &[Setter { name: "set_dpi", class: 0x04, id: 0x05, size: 0x07 }], proves_lighting: false,
    },
    CatalogEntry {
        name: "dpi_stages", class: 0x04, id: 0x83, size: 0x26, args: &[],
        setters: &[Setter { name: "set_dpi_stages", class: 0x04, id: 0x06, size: 0x26 }], proves_lighting: false,
    },
    CatalogEntry { name: "dpi_stages_active", class: 0x04, id: 0x86, size: 0x26, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "battery_level", class: 0x07, id: 0x80, size: 0x02, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "charging_status", class: 0x07, id: 0x84, size: 0x02, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "storage_info", class: 0x06, id: 0x8E, size: 0x20, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "storage_counts", class: 0x06, id: 0x80, size: 0x20, args: &[], setters: &[], proves_lighting: false },
    CatalogEntry { name: "storage_directory", class: 0x06, id: 0x8D, size: 0x20, args: &[], setters: &[], proves_lighting: false },
    // Matrix-era lighting getters (class 0x0F). brightness reads the VISIBLE region 0x04 —
    // the same region set_brightness writes (the read/write-region mismatch was a live bug).
    CatalogEntry {
        name: "brightness", class: 0x0F, id: 0x84, size: 0x03, args: &[0x00, 0x04],
        setters: &[Setter { name: "set_brightness", class: 0x0F, id: 0x04, size: 0x03 }], proves_lighting: true,
    },
    CatalogEntry { name: "lighting_state", class: 0x0F, id: 0x82, size: 0x20, args: &[], setters: &[], proves_lighting: true },
    // FIRMWARE GAME MODE (legacy-era, class 0x03) — the keyboard's own FN+F10 Win-key kill
    // (GAME_LED state). CONFIRMED on the BlackWidow Chroma V2 (2026-07-07). The getter probe is
    // READ-ONLY (args [varstore, GAME_LED]), and ONLY legacy-era boards answer class 0x03, so a
    // matrix-era mouse never grows a fake game-mode from this probe. Its paired setter joins the map
    // when the getter answers. Names are UNIQUE (unlike the two eras' shared "lighting_state"), so
    // the catalog's first-answering-wins name-collision rule does NOT apply here.
    CatalogEntry {
        name: "game_mode", class: 0x03, id: 0x80, size: 0x03, args: &[0x00, 0x08],
        setters: &[Setter { name: "set_game_mode", class: 0x03, id: 0x00, size: 0x03 }], proves_lighting: false,
    },
    // Legacy-era lighting getters (class 0x03). `brightness` and `lighting_state` intentionally
    // reuse the matrix names; the first answering dialect wins each slot (matrix is probed first).
    // The brightness write lives in the legacy lighting block because its fixed BACKLIGHT_LED
    // prefix differs from the matrix setter's visible-region prefix.
    CatalogEntry {
        name: "brightness", class: 0x03, id: 0x83, size: 0x03, args: &[0x01, 0x05],
        setters: &[], proves_lighting: true,
    },
    CatalogEntry { name: "lighting_state", class: 0x03, id: 0x88, size: 0x06, args: &[], setters: &[], proves_lighting: true },
    CatalogEntry { name: "lighting_caps", class: 0x03, id: 0x89, size: 0x07, args: &[], setters: &[], proves_lighting: true },
];

/// `OpenRazer`'s per-receiver SET→GET wait for "new mouse receiver" wireless dongles (µs).
const WIRELESS_STREAM_WAIT_US: u64 = 31_000;
/// Round-trips at/above this are a slow (wireless) link that needs the stream wait.
const WIRELESS_ROUNDTRIP_MS: u64 = 15;
/// An atlas reply wait at or below this is a wired link's (openrazer waits 600 µs on wired
/// keyboards and 4900 µs on wireless ones).
const WIRED_REPLY_WAIT_US: u32 = 1_000;

/// `stream_wait_us` for the synthesized def. A wireless link overruns without pacing —
/// streamed lighting writes outrun the host→dongle→device round-trip and DROP frames (the
/// FLICKER) — so it gets `OpenRazer`'s receiver wait. Wirelessness is detected two ways,
/// either sufficing, because the LIVE-VERIFIED failure mode of latency alone is a dongle
/// that ACKs getters in ~6ms yet still needs the write pacing (the Naga's receiver did
/// exactly that):
///   * a slow measured round-trip (the direct evidence), or
///   * a battery (`wireless_capable`) — a battery-bearing board is built to run wireless,
///     and the wait on a wired link only lowers the stream fps ceiling, never corrupts;
///     flicker-by-default on a real dongle would be the dishonest failure mode.
///
/// A device the atlas knows carries openrazer's per-PID reply wait instead of the battery guess:
/// Razer gives each link its own PID, so a wired PID needs no pacing and a wireless one gets its
/// own wait (4.9 ms for a keyboard, 59.9 ms for a Viper receiver). The two pieces of evidence
/// combine by the larger, capped where a definition may ask: a slow measured link is never paced
/// below the receiver wait, and a receiver openrazer waits longer on is never paced shorter.
#[must_use]
pub fn stream_wait_for(roundtrip_ms: u64, wireless_capable: bool, atlas_wait_us: Option<u32>) -> u64 {
    let measured = if roundtrip_ms >= WIRELESS_ROUNDTRIP_MS { WIRELESS_STREAM_WAIT_US } else { 0 };
    let known = match atlas_wait_us {
        Some(w) if w > WIRED_REPLY_WAIT_US => u64::from(w),
        Some(_) => 0,
        None if wireless_capable => WIRELESS_STREAM_WAIT_US,
        None => 0,
    };
    measured.max(known).min(crate::defcheck::MAX_STREAM_WAIT_US)
}

/// The parrot canary: a (class, id, size) triple no Razer device implements. Class 0xFE is outside
/// every documented command class and the id is getter-shaped, so a well-behaved board answers
/// UNSUPPORTED (or nothing at all) and only a pipe that rubber-stamps everything answers SUCCESS.
/// Kept next to the probe window because it shares the probe's discipline: read-only, one round-trip.
const CANARY: (u8, u8, u8) = (0xFE, 0xFE, 0x02);

/// Per-command probe window (2ms polls): ~320ms covers the slowest awake wireless round-trip.
const PROBE_POLLS: usize = 160;
/// Qualify window: the FIRST command to the device also has to wake a parked wireless radio,
/// which takes host traffic on the order of seconds — give it ~2s of re-armed polling. (A
/// DEEP-asleep mouse only wakes on user input; no window fixes that — the retry paths do.)
const QUALIFY_POLLS: usize = 1000;

/// Send one getter and poll (2ms grain, up to `max_polls`) for its echoed reply. Returns the
/// args and how long the round-trip took. Finer-grained than `discover::exec` because the
/// measured latency FEEDS `stream_wait_us` — 8ms polling would read every wired board as ~8ms.
#[allow(clippy::too_many_arguments)]
fn timed_exec(
    t: &dyn Transport,
    tx: u8,
    class: u8,
    id: u8,
    size: u8,
    args: &[u8],
    max_polls: usize,
) -> Option<([u8; 80], Duration)> {
    use crate::protocol::{razer_reply_status, Report, Status, BUF_LEN};

    // Hold the pipe's wire lock for this ONE request/reply conversation only — not the whole probe
    // sweep. A sweep touches dozens of commands; locking per-pair (not per-sweep) is what lets a
    // 30fps lighting writer interleave between pairs instead of starving for the sweep's duration.
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());

    let mut stale = [0u8; BUF_LEN];
    let stale_len = t.get_feature(&mut stale).unwrap_or(0);
    let mut req = Report::command(tx, class, id, size);
    for (i, b) in args.iter().enumerate() {
        if i < req.args.len() {
            req.args[i] = *b;
        }
    }
    let out = req.to_buf();
    let start = Instant::now();
    t.set_feature(&out).ok()?;
    let mut foreign = false;
    let sync = t.is_synchronous();
    let polls = if sync { max_polls.min(2) } else { max_polls };
    for i in 0..polls {
        if !sync {
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut b = [0u8; BUF_LEN];
        if t.get_feature(&mut b).ok() == Some(BUF_LEN) {
            if stale_len == BUF_LEN
                && b == stale
                && (razer_reply_status(&b, tx, class, id) != Some(Status::Success)
                    || (!args.is_empty() && b[9..9 + args.len().min(80)] != args[..args.len().min(80)]))
            {
                continue;
            }
            if let Some(status) = razer_reply_status(&b, tx, class, id) {
                match status {
                    Status::Success => return Some((Report::from_buf(&b).args, start.elapsed())),
                    Status::Fail | Status::Unsupported => return None,
                    _ => {}
                }
            } else if b[1] != 0x00 && (b[7], b[8]) != (0, 0) && (b[7], b[8]) != (class, id) {
                foreign = true;
            }
        }
        if (foreign && i % 8 == 7) || i % 48 == 47 {
            let _ = t.set_feature(&out); // re-arm a busy/slow/waking wireless link
        }
    }
    None
}

/// Everything synthesis needs to know about the pipe besides the transport itself.
pub struct SynthCtx {
    pub vid: u16,
    pub pid: u16,
    pub usage_page: u16,
    pub usage: u16,
    /// The pipe's `FeatureReportByteLength`. Razer synthesis ignores it (its control interface is the
    /// fixed [`RAZER_FEATURE_LEN`]); it is carried for dialects whose def wants the enumerated value —
    /// e.g. hidpp stores it as `control_interface.feature_report_len` even though HID++ MATCHING rides
    /// `claims()`, not the feature length (HID++ uses output/input reports, not feature reports).
    pub feature_len: u16,
    /// USB product string (may be empty) — becomes the def's honest name.
    pub product: String,
    /// The unit also enumerates a boot-keyboard collection (usage 0x01/0x06). With the keyboard
    /// atlas, the only signal that a DPI-less matrix device is a keyboard rather than a mat, dock
    /// or stand.
    pub keyboard: bool,
}

impl SynthCtx {
    #[must_use]
    pub fn from_info(i: &HidDeviceInfo) -> Self {
        SynthCtx {
            vid: i.vid,
            pid: i.pid,
            usage_page: i.usage_page,
            usage: i.usage,
            feature_len: i.feature_len,
            product: i.product.clone(),
            keyboard: false,
        }
    }
}

/// A synthesized device: the def (plain registry data, what the registry consumes) PLUS the typed
/// record of HOW it was built. The wrapped fields DUPLICATE values that also live in `def` — that
/// duplication is the point: `def` is data, the wrappers are EVIDENCE. `emit_toml` reads the
/// wrappers (not the def) to decide which honesty comments the file carries, so the file's
/// warnings track the types automatically (DIALECT-RND "provenance as types", phase 1).
pub struct Synthesis {
    pub def: DeviceDef,
    /// Device serial (when the serial getter answered) — file-comment provenance.
    pub serial: String,
    /// Median measured command round-trip (ms) — the basis of `stream_wait_us`. `None` when the
    /// dialect timed no command (nothing measured, so the file must not claim a measurement).
    pub roundtrip_ms: Option<u64>,
    /// The transaction id — ALWAYS era-inference (writes don't echo honesty, so tx can't be
    /// probe-proven), hence `Heuristic`. Duplicates `def.transaction_id`.
    pub tx: Heuristic<u8>,
    /// Lighting matrix dimensions — a GUESS a getter can't reveal. `None` when the def has no
    /// lighting block (nothing to warn about). Duplicates `def.lighting`'s rows/cols when `Some`.
    pub dims: Option<Heuristic<(u8, u8)>>,
    /// The streamed-write pacing — link/battery inference, hence `Heuristic`. Duplicates
    /// `def.stream_wait_us`.
    pub stream_wait: Heuristic<u64>,
    /// The catalog command names the device actually answered SUCCESS for (plus the setters those
    /// answers unlock) — minted inside the probe loop, so a `Proven` here is by construction the
    /// OBSERVED result. Equals `def.commands`' keys.
    pub proven_commands: Proven<Vec<String>>,
    /// How the lighting tx, LED and matrix size were chosen: one `#   - …` comment line each,
    /// carried into the emitted file's header.
    pub provenance: Vec<String>,
}

impl Synthesis {
    /// The cross-dialect mint seam (pub(crate)): a Dialect's probe hands over WHAT IT OBSERVED
    /// (the command names whose getters answered) and WHAT IT INFERRED, and this constructor —
    /// not the caller — mints the Proven wrapper. Keeps Proven un-forgeable outside synth while
    /// letting sibling dialect modules synthesize: the evidence contract travels through the
    /// signature, not through access to the wrapper's internals.
    ///
    /// Razer's own [`synthesize`] does NOT route through here — it lives in this module and mints
    /// its Proven directly. This seam exists for the OTHER dialects (hidpp, …) whose probe code
    /// lives in a sibling module and therefore cannot reach [`Proven::mint`]; the signature is the
    /// contract they satisfy in lieu of that access.
    pub(crate) fn from_probe(
        def: DeviceDef,
        answered_commands: Vec<String>,
        tx: Heuristic<u8>,
        dims: Option<Heuristic<(u8, u8)>>,
        stream_wait: Heuristic<u64>,
        serial: String,
        roundtrip_ms: Option<u64>,
    ) -> Self {
        // A probe may not claim evidence for a command it did not EMIT: every answered name must be
        // a key in the def's command map, or the mint would be laundering an unobserved name into
        // `Proven`. debug_assert (not a hard error) because a release build trusts its own dialects
        // — this catches a dialect wiring its answered-set and its command map out of agreement.
        debug_assert!(
            answered_commands.iter().all(|c| def.commands.contains_key(c)),
            "from_probe: answered_commands must be a subset of def.commands keys"
        );
        Synthesis {
            def,
            serial,
            roundtrip_ms,
            tx,
            dims,
            stream_wait,
            proven_commands: Proven::mint(answered_commands),
            provenance: Vec::new(),
        }
    }
}

fn cmd(class: u8, id: u8, size: u8, args: &[u8]) -> CommandSpec {
    CommandSpec {
        class,
        id,
        size,
        args: args.to_vec(),
        transaction_id: None,
    }
}

fn cmd_tx(class: u8, id: u8, size: u8, args: &[u8], tx: u8) -> CommandSpec {
    CommandSpec {
        transaction_id: Some(tx),
        ..cmd(class, id, size, args)
    }
}

/// The matrix (extended, class 0x0F) lighting block for mice and other non-keyboard matrix
/// devices: the Naga-proven values, LED 0x04 (logo region) unless the mouse atlas names another,
/// and its effect-id table. `custom_id` MUST be 0x08 on this era (0x05 is a real native effect
/// there — REACTIVE on the Naga — and using it as the display id painted-then-un-painted every
/// streamed frame).
fn matrix_lighting(rows: u8, cols: u8, led: u8, brightness_proven: bool) -> LightingDef {
    matrix_lighting_with_leds(rows, cols, led, led, brightness_proven)
}

fn matrix_lighting_with_leds(
    rows: u8,
    cols: u8,
    effect_led: u8,
    brightness_led: u8,
    brightness_proven: bool,
) -> LightingDef {
    let effect_pairs = if effect_led == 0x00 {
        [
            ("off", 0x00u8),
            ("static", 0x01),
            ("breathing", 0x02),
            ("spectrum", 0x03),
            ("wave", 0x04),
            ("reactive", 0x05),
        ]
    } else {
        [
            ("off", 0x00u8),
            ("static", 0x01),
            ("breathing", 0x02),
            ("wave", 0x03),
            ("spectrum", 0x04),
            ("reactive", 0x05),
        ]
    };
    LightingDef {
        protocol: Protocol::Matrix,
        rows,
        cols,
        varstore: 0x00,
        led_id: effect_led,
        effects: effect_pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        custom_id: 0x08,
        effect: cmd(0x0F, 0x02, 0x0C, &[0x00, effect_led]),
        custom_frame: Some(cmd(0x0F, 0x03, 0x40, &[0x00, effect_led])),
        // The matrix dialect HAS a brightness getter (0x0F/0x84 — the same probe that gates the
        // top-level `set_brightness` command), so the block's brightness rides that SAME evidence:
        // emit it only when the getter answered. `lighting.brightness` is now a WRITE path
        // (`DeviceDef::supports(SetBrightness)` reads it), so an unanswered getter must mean NO
        // brightness write anywhere in the def — leave it `None` and `supports(SetBrightness)`
        // honestly reads false rather than promising an unproven write.
        brightness: brightness_proven.then(|| cmd(0x0F, 0x04, 0x03, &[0x00, brightness_led])),
        framing: crate::lighting::Framing::Compact,
        display_args: None,
        channel: None,
        leds: Vec::new(),
    }
}

/// The matrix lighting block for keyboards, as openrazer and OpenRGB drive them
/// (ledger `razer/enum/synth-lighting-blocks`): effects and brightness on the backlight LED
/// (0x05, or the atlas's LED), NOSTORE, openrazer's fixed effect sizes, frame rows `[00, 00, …]`
/// and the custom display `[00, 00, 08]` at size 0x0C. Brightness is written where it is read.
fn keyboard_lighting(rows: u8, cols: u8, led: u8, brightness_proven: bool) -> LightingDef {
    LightingDef {
        protocol: Protocol::Matrix,
        rows,
        cols,
        varstore: 0x00,
        led_id: led,
        effects: [
            ("off", 0x00u8),
            ("static", 0x01),
            ("breathing", 0x02),
            ("spectrum", 0x03),
            ("wave", 0x04),
            ("reactive", 0x05),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        custom_id: 0x08,
        effect: cmd(0x0F, 0x02, 0x0C, &[0x00, led]),
        custom_frame: Some(cmd(0x0F, 0x03, 0x47, &[0x00, 0x00])),
        brightness: brightness_proven.then(|| cmd(0x0F, 0x04, 0x03, &[0x00, led])),
        framing: crate::lighting::Framing::Fixed,
        display_args: Some(vec![0x00, 0x00, 0x08]),
        channel: None,
        leds: Vec::new(),
    }
}

/// The legacy (standard, class 0x03) lighting block — Chroma-V2-proven values, including the
/// split-brain tx: getters ride the device default while EFFECT and CUSTOM-FRAME writes need
/// `lighting_tx` (0x3F on the Chroma family; at the default they ACK and silently no-op).
fn legacy_lighting(rows: u8, cols: u8, brightness_proven: bool, lighting_tx: u8) -> LightingDef {
    LightingDef {
        protocol: Protocol::Legacy,
        rows,
        cols,
        varstore: 0x00,
        led_id: 0x00,
        effects: [
            ("off", 0x00u8),
            ("wave", 0x01),
            ("reactive", 0x02),
            ("breathing", 0x03),
            ("spectrum", 0x04),
            ("static", 0x06),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        custom_id: 0x05,
        effect: cmd_tx(0x03, 0x0A, 0x08, &[], lighting_tx),
        custom_frame: Some(cmd_tx(0x03, 0x0B, 0x46, &[0xFF], lighting_tx)),
        // The paired 0x03/0x83 getter proves the standard 0x03/0x03 setter and its persistent
        // BACKLIGHT_LED prefix. If that getter does not answer, synthesis emits no write path.
        brightness: brightness_proven.then(|| cmd(0x03, 0x03, 0x03, &[0x01, 0x05])),
        framing: crate::lighting::Framing::Compact,
        display_args: None,
        channel: None,
        leds: Vec::new(),
    }
}

/// Every `(command name, class, id)` synthesis can emit for a Razer device: catalog getters and
/// their paired setters, plus the keyboard backlight getter. Device files are checked against
/// this, so it grows with the catalog rather than with a list of devices.
pub(crate) fn known_commands() -> Vec<(&'static str, u8, u8)> {
    let mut out = vec![("brightness", 0x0F, 0x84)];
    for e in CATALOG {
        out.push((e.name, e.class, e.id));
        out.extend(e.setters.iter().map(|s| (s.name, s.class, s.id)));
    }
    out
}

/// Every `(class, id)` a synthesized lighting block writes (effect, custom frame, brightness)
/// across the matrix mouse, matrix keyboard and legacy shapes.
pub(crate) fn lighting_opcodes() -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    for l in [matrix_lighting(1, 2, 0x04, true), keyboard_lighting(6, 22, 0x05, true), legacy_lighting(6, 22, true, 0x3F)] {
        out.push((l.effect.class, l.effect.id));
        out.extend(l.custom_frame.iter().map(|c| (c.class, c.id)));
        out.extend(l.brightness.iter().map(|c| (c.class, c.id)));
    }
    out
}

/// Probe one Razer control pipe and synthesize its complete [`DeviceDef`]. Read-only.
/// `None` when the pipe never answers the firmware getter (not a talking `razer_report` pipe —
/// e.g. a secondary collection that enumerates with the right shape but stays mute).
pub fn synthesize(t: &dyn Transport, ctx: &SynthCtx) -> Option<Synthesis> {
    synthesize_explained(t, ctx).ok()
}

/// [`synthesize`], saying why a pipe was refused.
pub fn synthesize_explained(t: &dyn Transport, ctx: &SynthCtx) -> Result<Synthesis, Refusal> {
    use crate::atlas::Class;

    let atlas = crate::atlas::lookup(ctx.vid, ctx.pid);
    let mouse_atlas = crate::atlas::lookup_mouse(ctx.vid, ctx.pid).filter(|_| atlas.is_none());
    let atlas_tx = atlas
        .map(crate::atlas::Keyboard::tx_candidates)
        .or_else(|| mouse_atlas.map(|m| m.tx().candidates()))
        .unwrap_or_default();

    // Wake + qualify: the first command to a sleeping wireless device can take an outlier
    // round-trip (it also has to wake the radio — the long QUALIFY window), so it qualifies
    // the pipe but doesn't count toward the latency sample. A board that holds every request to
    // its tx cohort answers only one of the cohorts; the radio is awake after the first window,
    // so the rest take the short one.
    let probe_tx = cohort_order(&atlas_tx).into_iter().enumerate().find_map(|(i, tx)| {
        let polls = if i == 0 { QUALIFY_POLLS } else { PROBE_POLLS };
        timed_exec(t, tx, 0x00, 0x81, 0x02, &[], polls).map(|_| tx)
    })
    .ok_or(Refusal::Silent)?;

    // PARROT CANARY. `timed_exec` believes the reply's STATUS byte, which is the only signal the
    // wire gives — but a board that answers SUCCESS-with-an-empty-body to *everything* (observed;
    // see dialect.rs's razer-audio notes) turns that belief into a fully forged capability map,
    // setters included. So ask it something no device implements. A real board replies UNSUPPORTED
    // or stays mute; a parrot says SUCCESS, and one SUCCESS here invalidates every other answer
    // this pipe could give.
    //
    // Getter-shaped (id >= 0x80) so the canary itself honours the module's no-writes rule.
    if timed_exec(t, probe_tx, CANARY.0, CANARY.1, CANARY.2, &[], PROBE_POLLS).is_some() {
        return Err(Refusal::Parrot);
    }

    // Measure the link: median of three firmware round-trips.
    let mut samples: Vec<u64> = (0..3)
        .filter_map(|_| {
            timed_exec(t, probe_tx, 0x00, 0x81, 0x02, &[], PROBE_POLLS).map(|(_, d)| d.as_millis() as u64)
        })
        .collect();
    samples.sort_unstable();
    let roundtrip_ms = samples.get(samples.len() / 2).copied();

    // Catalog probe: keep what answers. First-wins on name collisions (the two eras' state
    // getters share "lighting_state"; matrix precedes legacy in the catalog).
    let mut commands: BTreeMap<String, CommandSpec> = BTreeMap::new();
    let mut serial = String::new();
    let mut matrix = false;
    let mut legacy = false;
    for e in CATALOG {
        let Some((args, _)) = timed_exec(t, probe_tx, e.class, e.id, e.size, e.args, PROBE_POLLS) else {
            continue;
        };
        if e.name == "brightness" && args.get(..e.args.len()) != Some(e.args) {
            continue;
        }
        if e.name == "serial" {
            serial = args
                .iter()
                .take_while(|&&b| (0x20..0x7F).contains(&b))
                .map(|&b| b as char)
                .collect();
        }
        // LIGHTING EVIDENCE IS PER-COMMAND. Keying this on `class` alone was the defect: the
        // game-mode getter is class 0x03, so any board that answered it — a keyboard with no
        // addressable LEDs at all — grew a full legacy lighting block carrying unprobed
        // 0x03/0x0A + 0x03/0x0B writes. Only a getter that actually reads LIGHTING counts.
        if e.proves_lighting {
            match e.class {
                0x0F => matrix = true,
                0x03 => legacy = true,
                _ => {}
            }
        }
        commands
            .entry(e.name.to_string())
            .or_insert_with(|| cmd(e.class, e.id, e.size, e.args));
        for s in e.setters {
            commands
                .entry(s.name.to_string())
                .or_insert_with(|| cmd(s.class, s.id, s.size, &[]));
        }
    }

    // Lighting dialect: matrix getters answering ⇒ extended matrix; else legacy getters ⇒
    // standard/legacy. Matrix wins when both answer (never observed; 0x0F supersedes 0x03).
    // rows×cols is the one thing a getter can't reveal — HEURISTIC (a DPI class = a mouse),
    // flagged loudly in the emitted file. Wrong dims degrade custom frames (partial paint),
    // never native effects, which are whole-device.
    let has_dpi = commands.contains_key("dpi");
    let atlas_class = atlas.and_then(|k| k.class().preferred());
    let extended_hint = atlas_class == Some(Class::Extended);
    let standard_hint = matches!(atlas_class, Some(Class::Standard | Class::Linear));
    let mut provenance: Vec<String> = Vec::new();

    // KEYBOARD BACKLIGHT. A keyboard's lighting reads 0F/84 at its backlight LED (0x05, or the
    // atlas's), not the Naga's logo region 0x04 the catalog asks about. Boards of the 2018-2021
    // cohort hold lighting requests to tx 0x3F (openrazer reads the V3 there), so the read is
    // retried at each cohort until one answers; the answering tx carries the board's lighting.
    // Skipped for mice, for boards the atlas names legacy, and for boards that answered legacy
    // lighting getters unless the atlas names them extended. Read-only.
    // Where the sources disagree on the backlight LED, the board is asked about each.
    let leds = atlas.map(|k| k.led().candidates()).filter(|l| !l.is_empty()).unwrap_or_else(|| vec![0x05]);
    let mut led = leds[0];
    let mut keyboard_tx: Option<u8> = None;
    let mut backlight = false;
    let is_keyboard = atlas.is_some() || ctx.keyboard;
    if !has_dpi && is_keyboard && !standard_hint && (!legacy || extended_hint) {
        let mut refused = Vec::new();
        'probe: for tx in cohort_order(&[&atlas_tx[..], &[probe_tx]].concat()) {
            for &candidate in &leds {
                if timed_exec(t, tx, 0x0F, 0x84, 0x03, &[0x00, candidate], PROBE_POLLS)
                    .is_some_and(|(reply, _)| reply[..2] == [0x00, candidate])
                {
                    keyboard_tx = Some(tx);
                    led = candidate;
                    backlight = true;
                    break 'probe;
                }
            }
            refused.push(tx);
        }
        if let Some(tx) = keyboard_tx {
            let how = if refused.is_empty() {
                "answered at the first tx asked".to_string()
            } else {
                let r: Vec<String> = refused.iter().map(|x| format!("0x{x:02X}")).collect();
                format!("unanswered at {}", r.join(", "))
            };
            provenance.push(format!(
                "#   - lighting tx 0x{tx:02X}: the backlight read 0F/84 [00, {led:02X}] answered there ({how})."
            ));
        }
    }
    // Atlas-extended keyboards whose only matrix evidence is the catalog's state read still get
    // the keyboard block, at the atlas's lighting tx, without a brightness write.
    if keyboard_tx.is_none() && !has_dpi && extended_hint && matrix {
        if let Some(k) = atlas {
            keyboard_tx = k.lighting_tx().preferred();
            if let Some(tx) = keyboard_tx {
                provenance.push(format!(
                    "#   - lighting tx 0x{tx:02X}: keyboard atlas, {}; the backlight read answered at no tx.",
                    k.lighting_tx().grade()
                ));
            }
        }
    }
    let keyboard = keyboard_tx.is_some();
    if keyboard {
        matrix = true;
        legacy = false;
        let tx = keyboard_tx.unwrap_or(probe_tx);
        if backlight {
            commands.insert("brightness".to_string(), cmd(0x0F, 0x84, 0x03, &[0x00, led]));
        } else if commands.get("brightness").is_some_and(|c| c.class != 0x0F) {
            commands.remove("brightness");
        }
        // The top-level setter writes the Naga's region 0x04 (capability::set_brightness), which
        // is a keyboard's logo; keyboard brightness goes through the lighting block instead.
        commands.remove("set_brightness");
        // The landing check reads lighting_state in the block's own dialect, at the lighting tx.
        if timed_exec(t, tx, 0x0F, 0x82, 0x20, &[], PROBE_POLLS).is_some() {
            commands.insert("lighting_state".to_string(), cmd(0x0F, 0x82, 0x20, &[]));
        } else if commands.get("lighting_state").is_some_and(|c| c.class != 0x0F) {
            commands.remove("lighting_state");
        }
    }

    // rows×cols is the one thing a getter can't reveal: the atlas's value when it has one, else a
    // HEURISTIC (a DPI class = a mouse). Wrong dims degrade custom frames (partial paint), never
    // native effects, which are whole-device.
    let atlas_dims = atlas.and_then(|k| k.dims().preferred()).filter(|&(r, c)| r > 0 && c > 0);
    if let (Some((r, c)), Some(k)) = (atlas_dims, atlas) {
        if keyboard || (legacy && !has_dpi) {
            provenance.push(format!("#   - [lighting] {r}x{c}: keyboard atlas, {}.", k.dims().grade()));
        }
    }
    let lighting = if keyboard {
        let (rows, cols) = atlas_dims.unwrap_or((6, 22));
        if let Some(k) = atlas {
            let how = if backlight && leds.len() > 1 { "answered the backlight read; " } else { "" };
            provenance.push(format!("#   - [lighting] led 0x{led:02X}: {how}keyboard atlas, {}.", k.led().grade()));
        }
        Some(keyboard_lighting(rows, cols, led, backlight))
    } else if matrix {
        let mouse_dims = mouse_atlas.and_then(|m| m.dims().preferred()).filter(|&(r, c)| r > 0 && c > 0);
        let (rows, cols) = match (has_dpi, mouse_dims) {
            (true, Some(d)) => d,
            (true, None) => (1, 2),
            (false, _) => (6, 22),
        };
        if let (true, Some((r, c)), Some(m)) = (has_dpi, mouse_dims, mouse_atlas) {
            provenance.push(format!("#   - [lighting] {r}x{c}: mouse atlas, {}.", m.dims().grade()));
        }
        let mut led = 0x04;
        let mut brightness_proven = commands.get("brightness").is_some_and(|c| {
            c.class == 0x0F && c.id == 0x84 && c.size == 0x03 && c.args == [0x00, 0x04]
        });
        // A mouse whose logo-region read never answered is asked at the LED the mouse atlas
        // drives it at (OpenRGB: 0x00 whole device, or 0x05). Read-only. With no answer, the
        // atlas LED still beats a region the mouse may not have.
        let atlas_leds = mouse_atlas.filter(|_| has_dpi).map(|m| m.led().candidates()).unwrap_or_default();
        if !brightness_proven && !atlas_leds.is_empty() {
            let answered = atlas_leds
                .iter()
                .copied()
                .filter(|&c| c != 0x04)
                .find(|&c| {
                    timed_exec(t, probe_tx, 0x0F, 0x84, 0x03, &[0x00, c], PROBE_POLLS)
                        .is_some_and(|(reply, _)| reply[..2] == [0x00, c])
                });
            led = answered.unwrap_or(atlas_leds[0]);
            if let Some(c) = answered {
                brightness_proven = true;
                commands.insert("brightness".to_string(), cmd(0x0F, 0x84, 0x03, &[0x00, c]));
                provenance.push(format!("#   - [lighting] led 0x{c:02X}: the logo-region read went unanswered; 0F/84 [00, {c:02X}] answered (mouse atlas LED)."));
            } else {
                provenance.push(format!("#   - [lighting] led 0x{led:02X}: mouse atlas; no brightness read answered."));
            }
            if led != 0x04 {
                // The top-level setter writes region 0x04 (capability::set_brightness); this
                // mouse's brightness goes through the lighting block instead.
                commands.remove("set_brightness");
                if !brightness_proven {
                    commands.remove("brightness");
                }
            }
        } else if !brightness_proven && !has_dpi {
            // Non-keyboard, non-mouse matrix peripheral (cooling pad, stand, dock, light strip):
            // logo region 0x04 went unanswered, so probe whole-device 0x00 first and then
            // backlight 0x05 (read-only 0x0F/0x84). Only adopt a candidate that actually answers
            // with an echoed [0x00, c] reply.
            let answered = [0x00_u8, 0x05_u8].into_iter().find(|&c| {
                timed_exec(t, probe_tx, 0x0F, 0x84, 0x03, &[0x00, c], PROBE_POLLS)
                    .is_some_and(|(reply, _)| reply[..2] == [0x00, c])
            });
            if let Some(c) = answered {
                led = c;
                brightness_proven = true;
                commands.insert("brightness".to_string(), cmd(0x0F, 0x84, 0x03, &[0x00, c]));
                // Top-level set_brightness writes region 0x04 (capability::set_brightness);
                // brightness writes route through the lighting block on LED `c` instead.
                commands.remove("set_brightness");
                provenance.push(format!(
                    "#   - [lighting] led 0x{c:02X}: the logo-region read went unanswered; 0F/84 [00, {c:02X}] answered (non-mouse peripheral LED)."
                ));
            }
        }
        // Multi-zone mice (Basilisk V3 1x11, Basilisk V3 Pro 1x13, etc.) may answer brightness
        // only on the logo region 0x04 while whole-device effects and custom frames address 0x00
        // (wheel + logo + underglow strip). Keep brightness on the proven answering LED so
        // read-back stays valid, while targeting effects/frames at 0x00.
        let multizone_all = has_dpi
            && led == 0x04
            && u16::from(rows) * u16::from(cols) > 2
            && mouse_atlas.and_then(|m| m.led().preferred()) == Some(0x00);
        let effect_led = if multizone_all {
            provenance.push("#   - [lighting] led 0x00: multi-zone mouse atlas LED for effects/frames; brightness kept on proven 0x04.".into());
            0x00
        } else {
            led
        };
        Some(matrix_lighting_with_leds(rows, cols, effect_led, led, brightness_proven))
    } else if legacy {
        let brightness_proven = commands.get("brightness").is_some_and(|c| {
            c.class == 0x03 && c.id == 0x83 && c.size == 0x03 && c.args == [0x01, 0x05]
        });
        let (rows, cols) = atlas_dims.unwrap_or((6, 22));
        let lighting_tx = atlas
            .filter(|_| standard_hint)
            .and_then(|k| k.lighting_tx().preferred())
            .unwrap_or(0x3F);
        Some(legacy_lighting(rows, cols, brightness_proven, lighting_tx))
    } else {
        None
    };
    if lighting.is_none() && atlas.is_some() {
        provenance.push("#   - lighting: the atlas lists this keyboard with lighting, but no lighting read answered.".into());
    }

    // Device tx: a keyboard runs at the tx its lighting answered at; other matrix-era devices at
    // the tx the pipe qualified at (0x1F on the Naga); legacy-only boards default 0xFF with the
    // lighting tx baked into the lighting block (Chroma-V2-proven split brain).
    let transaction_id = match keyboard_tx {
        Some(tx) => tx,
        None if matrix || !legacy => probe_tx,
        None => 0xFF,
    };

    // The name mirrors the emitted file, which is the source of truth: a TOML basic string can't
    // carry control bytes, so `emit_toml` maps them to spaces — strip them here too (via the same
    // control→space rule) so the in-memory def equals what a reload of its own file would yield.
    // Quotes/backslashes are KEPT (they round-trip losslessly through `toml_escape`).
    let name = if ctx.product.trim().is_empty() {
        format!("Razer device {:04x} (auto)", ctx.pid)
    } else {
        comment_safe(ctx.product.trim())
    };
    let wireless_capable = commands.contains_key("battery_level");
    let (atlas_wait, which) = match (atlas, mouse_atlas) {
        (Some(k), _) => (k.reply_wait_us(), "keyboard"),
        (None, Some(m)) => (m.reply_wait_us(), "mouse"),
        (None, None) => (None, ""),
    };
    let stream_wait_us = stream_wait_for(roundtrip_ms.unwrap_or(0), wireless_capable, atlas_wait);
    if let Some(w) = atlas_wait.filter(|&w| u64::from(w) == stream_wait_us || stream_wait_us == 0) {
        provenance.push(format!(
            "#   - stream_wait_us {stream_wait_us}: {which} atlas, openrazer's {w} µs reply wait for this PID."
        ));
    }
    // The evidence twins, captured at the SAME points the def's data is computed: dims mirror the
    // lighting block's guessed rows/cols (None when there's no block — nothing to warn about),
    // proven_commands mirror the answered command map. Both DUPLICATE what lands in the def; the
    // duplication is deliberate (def = data, wrappers = provenance) and `emit_toml` reads these.
    let dims = lighting.as_ref().map(|l| Heuristic((l.rows, l.cols)));
    let proven_commands = Proven::mint(commands.keys().cloned().collect());
    let def = DeviceDef {
        name,
        codename: format!("auto-{:04x}", ctx.pid),
        // Synthesis only ever probes razer_report pipes (RAZER_VID + 91-byte feature report), so
        // an auto def is razer by construction — matches the serde default a reload would apply.
        dialect: "razer".into(),
        // A synthesized def IS auto by construction — it lands in devices/auto/ and a reload
        // stamps it Auto anyway; setting it here keeps the in-memory def equal to a reloaded one
        // (so the first-light heal, which gates on origin == Auto, works on the fresh synth too).
        origin: DefOrigin::Auto,
        vendor_id: ctx.vid,
        transaction_id,
        stream_wait_us,
        modes: vec![Mode {
            name: "default".into(),
            product_id: ctx.pid,
        }],
        event_alias_pids: Vec::new(),
        control_interface: ControlInterface {
            usage_page: ctx.usage_page,
            usage: ctx.usage,
            feature_report_len: RAZER_FEATURE_LEN,
            // Adoption pins the interface when the unit exposes this collection shape twice.
            interface: None,
        },
        commands,
        lighting,
        side_plates: None,
        side_plate_binds: std::collections::BTreeMap::new(),
        fn_binds: std::collections::BTreeMap::new(),
        // Synthesis never probes push-only report vocabularies (no HID reader in this pass) —
        // an auto def carries no `[events]` block; hidwatch's collection-shape arming is unaffected.
        events: None,
        // Button functions are a write surface; synthesis never adopts writes it hasn't proven.
        buttons: Vec::new(),
        custody: None,
        lit_by_lamparray: false,
    };
    // A wireless device that dozed off partway through answered only the getters before it, and a
    // file written from that sweep would lack the rest for good (a mouse without `dpi` never gets
    // its event reader). Trust the sweep only if the device still answers at the end of it; if not,
    // this is "not answering yet" and the next adoption pass probes it afresh.
    if timed_exec(t, probe_tx, 0x00, 0x81, 0x02, &[], PROBE_POLLS).is_none() {
        return Err(Refusal::Silent);
    }
    Ok(Synthesis {
        def,
        serial,
        roundtrip_ms,
        tx: Heuristic(transaction_id),
        dims,
        stream_wait: Heuristic(stream_wait_us),
        proven_commands,
        provenance,
    })
}

/// A learned Razer keyboard the atlas lists with lighting, whose def has no lighting block because
/// no lighting read answered while it was learned. The row points at the device check.
#[must_use]
pub fn lighting_went_unanswered(def: &DeviceDef) -> bool {
    def.origin == DefOrigin::Auto
        && def.dialect == "razer"
        && def.lighting.is_none()
        && def.modes.iter().any(|m| crate::atlas::lookup(def.vendor_id, m.product_id).is_some())
}

/// Escape a string for a TOML basic-string value (`"..."`). Backslash and quote get their
/// TOML escapes; every ASCII control byte (`c < 0x20` or DEL) becomes a single space.
///
/// A USB product string is attacker-adjacent junk — a device is free to report a name carrying
/// a quote, a backslash, or raw control bytes, and interpolating that raw into `name = "{}"`
/// emits INVALID TOML. That is the worst failure this module has: [`Registry::load`] silently
/// skips the unparseable file, yet [`adopt_unknown`] sees `auto_def_path().exists()` and refuses
/// to clobber it — so the device is PERMANENTLY un-adopted until the user hand-edits the file.
/// A control byte in a name is garbage regardless, so a space keeps the file readable rather
/// than round-tripping junk; the FILE is the source of truth and must stay valid.
fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if (c as u32) < 0x20 || c == '\u{7F}' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Make a string safe to interpolate INTO a `# ...` header comment line. A `\r`/`\n` here would
/// break out of the comment and turn the remainder of the product string (or serial) into stray
/// top-level TOML — corrupting the file exactly like an unescaped value does. Every control byte
/// collapses to a space (same reasoning as [`toml_escape`]: it stays a comment, stays readable).
fn comment_safe(s: &str) -> String {
    s.chars()
        .map(|c| if (c as u32) < 0x20 || c == '\u{7F}' { ' ' } else { c })
        .collect()
}

fn emit_cmd(out: &mut String, table: &str, c: &CommandSpec) {
    out.push_str(&format!("[{table}]\nclass = 0x{:02X}\nid = 0x{:02X}\nsize = 0x{:02X}\n", c.class, c.id, c.size));
    if !c.args.is_empty() {
        let args: Vec<String> = c.args.iter().map(|b| format!("0x{b:02X}")).collect();
        out.push_str(&format!("args = [{}]\n", args.join(", ")));
    }
    if let Some(tx) = c.transaction_id {
        out.push_str(&format!("transaction_id = 0x{tx:02X}\n"));
    }
    out.push('\n');
}

/// The provenance NOTES that head an emitted auto file — the human "how each field was decided"
/// block that rides above the data. Split out from the file BODY so ONE emitter ([`emit`]) serves
/// both writers without duplicating the file shape: [`emit_toml`] fills these from the `Synthesis`
/// evidence wrappers (era-inference caveats), while [`heal_auto_tx`] fills the SAME struct with a
/// different `transaction_id` line — one that says the tx was hardware-proven, not guessed.
struct EmitNotes {
    /// Probed unit serial (empty ⇒ the serial comment line is omitted). A heal has no re-probe,
    /// so it passes empty — the tx line carries the proof instead.
    serial: String,
    /// Measured command round-trip (ms) for the header's `~Nms -> stream_wait_us` line; `None`
    /// (no measurement this pass) omits the claim.
    roundtrip_ms: Option<u64>,
    /// The "HEURISTIC fields worth checking" caveat lines, in order — each a full `#   - …`
    /// comment (already control-safe). The `transaction_id` line is the one the heal rewrites.
    heuristic_lines: Vec<String>,
    /// How the lighting tx, LED and matrix size were chosen (see [`Synthesis::provenance`]).
    provenance: Vec<String>,
}

/// Serialize a synthesized def to the same commented-TOML shape as the curated files. The
/// output parses back into an identical [`DeviceDef`] (round-trip tested) — from here on
/// it's plain config the user owns.
#[must_use]
pub fn emit_toml(s: &Synthesis) -> String {
    let d = &s.def;
    // The warning block is DERIVED from which synthesis fields wear a wrapper, not hand-written:
    // one Heuristic → one caveat line, in the original order. `tx` and `stream_wait` are ALWAYS
    // heuristic, so their lines always appear; `dims` exists (and can only mislead) only when
    // there's a lighting block; the brightness caveat rides the same lighting-block condition
    // (whether a brightness write was actually proven lives in `def.lighting.brightness` and
    // gates the [lighting.brightness] table below).
    let mut heuristic_lines: Vec<String> = Vec::new();
    // tx: Heuristic<u8> — always present.
    heuristic_lines
        .push("#   - transaction_id: era-derived, not probe-proven (writes don't echo honesty).".into());
    if s.dims.is_some() {
        // dims: Some only when there's a lighting block.
        heuristic_lines
            .push("#   - [lighting] rows/cols: a GUESS — native effects don't need it, custom frames do.".into());
    }
    if d.lighting.is_some() {
        heuristic_lines.push(
            "#   - [lighting.brightness]: emitted only when the matching dialect getter answered.".into(),
        );
    }
    // stream_wait: Heuristic<u64> — always present.
    heuristic_lines.push(
        "#   - stream_wait_us: battery-bearing boards get the wireless write pacing even on a\n\
         #     fast link (a dongle ACKs getters quickly yet still drops streamed frames without\n\
         #     it); set it to 0 for a permanently-wired board to raise the stream fps ceiling.".into(),
    );
    emit(
        d,
        &EmitNotes {
            serial: s.serial.clone(),
            roundtrip_ms: s.roundtrip_ms,
            heuristic_lines,
            provenance: s.provenance.clone(),
        },
    )
}

/// The shared file BODY: render `def` + `notes` to the commented-TOML shape. Both [`emit_toml`]
/// (fresh synthesis) and [`heal_auto_tx`] (tx rewrite) route through here, so a healed file is
/// byte-shaped identically to a synthesized one — only the notes differ. Producing the file from
/// the def means the healed tx (already set on `def`) appears in the `transaction_id = …` line.
fn emit(d: &DeviceDef, notes: &EmitNotes) -> String {
    let mut out = String::new();
    if d.commands.is_empty() {
        out.push_str(&format!(
            "# Device definition — {} (AUTO-SYNTHESIZED through its wire dialect; no commands\n\
             # are known for it, so none are declared).\n",
            comment_safe(&d.name)
        ));
    } else {
        out.push_str(&format!(
            "# Device definition — {} (AUTO-SYNTHESIZED by probing the device's getter space\n\
             # through its wire dialect; every getter below answered on the real hardware, and\n\
             # each setter is paired with an answering getter but was never sent).\n",
            comment_safe(&d.name)
        ));
    }
    out.push_str(&format!("{VERSION_MARK}{SYNTH_VERSION}\n"));
    if !notes.serial.is_empty() {
        out.push_str(&format!("# Probed unit serial: {}\n", comment_safe(&notes.serial)));
    }
    match notes.roundtrip_ms {
        Some(ms) => out.push_str(&format!(
            "# Measured command round-trip: ~{ms}ms -> stream_wait_us = {}.\n",
            d.stream_wait_us
        )),
        None => out.push_str(&format!("# stream_wait_us = {} (not measured).\n", d.stream_wait_us)),
    }
    out.push_str(
        "# This file is CONFIG, not discovery: edit freely, or copy it into devices/ to promote it\n\
         # to a curated def that shadows this one. Neuron rewrites it only to record a\n\
         # hardware-verified correction, and never once it has been edited by hand.\n\
         # HEURISTIC fields worth checking on a new board:\n",
    );
    for line in &notes.heuristic_lines {
        out.push_str(line);
        out.push('\n');
    }
    if !notes.provenance.is_empty() {
        out.push_str("# How the lighting bytes were chosen:\n");
        for line in &notes.provenance {
            out.push_str(&comment_safe(line));
            out.push('\n');
        }
    }
    out.push('\n');
    out.push_str(&format!("name = \"{}\"\n", toml_escape(&d.name)));
    out.push_str(&format!("codename = \"{}\"\n", toml_escape(&d.codename)));
    // `dialect` serde-defaults to "razer" on load, so razer auto files OMIT it (zero on-disk churn —
    // the generalization renames nothing and rewrites no bytes for the existing family). A non-razer
    // def MUST emit it: without the tag a reload would default it to "razer" and route the device's
    // bytes through the wrong exec loop. ("razer" is the serde default in `registry::default_dialect`.)
    if d.dialect != "razer" {
        out.push_str(&format!("dialect = \"{}\"\n", toml_escape(&d.dialect)));
    }
    out.push_str(&format!("vendor_id = 0x{:04X}\n", d.vendor_id));
    out.push_str(&format!("transaction_id = 0x{:02X}\n", d.transaction_id));
    if d.stream_wait_us > 0 {
        out.push_str(&format!("stream_wait_us = {}\n", d.stream_wait_us));
    }
    out.push('\n');
    for m in &d.modes {
        out.push_str(&format!(
            "[[modes]]\nname = \"{}\"\nproduct_id = 0x{:04X}\n\n",
            toml_escape(&m.name), m.product_id
        ));
    }
    out.push_str(&format!(
        "[control_interface]\nusage_page = 0x{:04X}\nusage = 0x{:04X}\nfeature_report_len = {}\n",
        d.control_interface.usage_page, d.control_interface.usage, d.control_interface.feature_report_len
    ));
    if let Some(i) = d.control_interface.interface {
        out.push_str(&format!("interface = {i}   # the unit exposes this collection on more than one interface\n"));
    }
    out.push('\n');
    if d.commands.is_empty() {
        // `commands` has no `#[serde(default)]` (a load-time typo'd/truncated table should fail
        // loudly, not silently deserialize to empty) — so a genuinely EMPTY map (e.g. razer-audio's
        // synthesized def, which probes none) still needs the key to be PRESENT on disk, exactly the
        // convention the curated Seiren TOML used by hand before it was deleted.
        out.push_str("# No commands known — an honest empty table, not invented opcodes.\n[commands]\n\n");
    }
    for (name, c) in &d.commands {
        emit_cmd(&mut out, &format!("commands.{name}"), c);
    }
    if let Some(l) = d.lighting.as_ref().filter(|l| !l.protocol.is_razer()) {
        out.push_str(&family_lighting_toml(l));
    }
    if let Some(l) = d.lighting.as_ref().filter(|l| l.protocol.is_razer()) {
        let proto = match l.protocol {
            Protocol::Legacy => "legacy",
            _ => "matrix",
        };
        let pid = d.modes.first().map_or(0, |m| m.product_id);
        let dims_note = match crate::atlas::lookup(d.vendor_id, pid).map(crate::atlas::Keyboard::dims) {
            Some(dims) if dims.preferred() == Some((l.rows, l.cols)) => format!("keyboard atlas: {}", dims.grade()),
            _ => match crate::atlas::lookup_mouse(d.vendor_id, pid).map(crate::atlas::Mouse::dims) {
                Some(dims) if dims.preferred() == Some((l.rows, l.cols)) => format!("mouse atlas: {}", dims.grade()),
                _ => "HEURISTIC guess — refine for full custom-frame coverage".to_string(),
            },
        };
        out.push_str(&format!(
            "[lighting]\nprotocol = \"{proto}\"\nrows = {}\ncols = {}   # {dims_note}\nvarstore = 0x{:02X}\nled_id = 0x{:02X}\ncustom_id = 0x{:02X}\n",
            l.rows, l.cols, l.varstore, l.led_id, l.custom_id
        ));
        if l.framing == crate::lighting::Framing::Fixed {
            out.push_str("framing = \"fixed\"\n");
        }
        if let Some(a) = &l.display_args {
            let a: Vec<String> = a.iter().map(|b| format!("0x{b:02X}")).collect();
            out.push_str(&format!("display_args = [{}]\n", a.join(", ")));
        }
        out.push('\n');
        out.push_str("[lighting.effects]\n");
        for (k, v) in &l.effects {
            out.push_str(&format!("{k} = 0x{v:02X}\n"));
        }
        out.push('\n');
        emit_cmd(&mut out, "lighting.effect", &l.effect);
        if let Some(cf) = &l.custom_frame {
            emit_cmd(&mut out, "lighting.custom_frame", cf);
        }
        if let Some(b) = &l.brightness {
            emit_cmd(&mut out, "lighting.brightness", b);
        }
    }
    with_digest(&out)
}

/// A VIA, Vial or HID++ lighting block: its protocol, frame size, channel and LED map. These carry
/// no command specs; their family's code frames every write.
fn family_lighting_toml(l: &crate::lighting::LightingDef) -> String {
    let proto = match l.protocol {
        Protocol::Via => "via",
        Protocol::Vialrgb => "vialrgb",
        Protocol::Lamparray => "lamparray",
        _ => "hidpp",
    };
    let mut out = format!("[lighting]\nprotocol = \"{proto}\"\nrows = {}\ncols = {}\n", l.rows, l.cols);
    if let Some(c) = l.channel {
        out.push_str(&format!("channel = {c}\n"));
    }
    if !l.leds.is_empty() {
        let leds: Vec<String> = l.leds.iter().map(|[id, r, c]| format!("[{id}, {r}, {c}]")).collect();
        out.push_str("leds = [\n");
        for chunk in leds.chunks(8) {
            out.push_str(&format!("  {},\n", chunk.join(", ")));
        }
        out.push_str("]\n");
    }
    out.push('\n');
    out
}

/// `def` with its lighting effects and frame rows at `tx`, as overrides on those two commands.
/// The device default keeps serving getters (where reads answered) and brightness keeps its own
/// tx, so proving one path never moves another. No override is added when `tx` already is the
/// device default and the block had none.
#[must_use]
pub fn with_lighting_tx(def: &DeviceDef, tx: u8) -> DeviceDef {
    let mut healed = def.clone();
    let device_tx = healed.transaction_id;
    if let Some(l) = healed.lighting.as_mut() {
        let overridden = l.effect.transaction_id.is_some();
        let value = (overridden || tx != device_tx).then_some(tx);
        l.effect.transaction_id = value;
        if let Some(cf) = l.custom_frame.as_mut() {
            cf.transaction_id = value;
        }
    }
    healed
}

/// The digest line every emitted file carries, so a hand edit can be told from Neuron's own output.
const DIGEST_MARK: &str = "# synth-digest: ";

/// FNV-1a over the file text without its digest line.
fn digest_of(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for line in text.lines().filter(|l| !l.starts_with(DIGEST_MARK)) {
        for b in line.bytes().chain([b'\n']) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// Stamp `text` with its digest, right after the version line.
fn with_digest(text: &str) -> String {
    let digest = digest_of(text);
    let mut out = String::with_capacity(text.len() + 40);
    let mut stamped = false;
    for line in text.lines() {
        out.push_str(line);
        out.push('\n');
        if !stamped && line.starts_with(VERSION_MARK) {
            out.push_str(&format!("{DIGEST_MARK}{digest}\n"));
            stamped = true;
        }
    }
    out
}

/// Has a generated file been edited since Neuron wrote it? `None` when it predates the digest.
#[must_use]
pub fn hand_edited(text: &str) -> Option<bool> {
    let stamp = text.lines().find_map(|l| l.strip_prefix(DIGEST_MARK))?;
    Some(stamp.trim() != digest_of(text))
}

/// Write `text` to `file` through a temporary sibling, so a crash never leaves a half file that
/// the registry skips and adoption refuses to replace.
fn write_atomic(file: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(file.parent().expect("auto path has a parent"))?;
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

/// The provenance lines an existing file carries: its "how the lighting bytes were chosen" notes
/// and every hardware-verified line, oldest first.
fn kept_provenance(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        if line.starts_with("# How the lighting bytes were chosen:") {
            in_block = true;
            continue;
        }
        let note = line.starts_with("#   - ");
        if note && (in_block || line.contains("HARDWARE-VERIFIED")) {
            out.push(line.to_string());
        } else if !line.starts_with("#     ") {
            in_block = false;
        }
    }
    out
}

/// Rewrite an AUTO def's file from `def`, adding `verified` (one `#   - …` line per hardware-verified
/// change) to the provenance the file already carries. Only [`auto_def_path`] is ever written, so
/// a curated or builtin def can never be clobbered here. A file edited by hand since Neuron wrote
/// it is left alone (`Err`), so a person's change and comments are never overwritten. The serial
/// and measured round-trip were probe facts, not stored fields, so the header omits them.
pub fn rewrite_auto(dialect_id: &str, pid: u16, def: &DeviceDef, verified: &[String]) -> Result<()> {
    anyhow::ensure!(!def.lit_by_lamparray, "its lighting is borrowed from its LampArray and never written into its file");
    let file = auto_def_path(dialect_id, pid);
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    if hand_edited(&existing) == Some(true) {
        anyhow::bail!("{} was edited by hand; not rewritten", file.display());
    }
    let mut provenance = kept_provenance(&existing);
    for line in verified {
        if !provenance.contains(line) {
            provenance.push(line.clone());
        }
    }
    let mut heuristic_lines: Vec<String> = Vec::new();
    if def.lighting.is_some() {
        heuristic_lines
            .push("#   - [lighting] rows/cols: a GUESS — native effects don't need it, custom frames do.".into());
        heuristic_lines.push(
            "#   - [lighting.brightness]: emitted only when the matching dialect getter answered.".into(),
        );
    }
    heuristic_lines.push(
        "#   - stream_wait_us: battery-bearing boards get the wireless write pacing even on a\n\
         #     fast link (a dongle ACKs getters quickly yet still drops streamed frames without\n\
         #     it); set it to 0 for a permanently-wired board to raise the stream fps ceiling.".into(),
    );
    let text = emit(
        def,
        &EmitNotes {
            serial: String::new(),
            roundtrip_ms: None,
            heuristic_lines,
            provenance,
        },
    );
    write_atomic(&file, &text).with_context(|| format!("rewriting {} failed", file.display()))?;
    crate::registry::invalidate();
    Ok(())
}

/// Rewrite an AUTO def's file with a HARDWARE-VERIFIED lighting transaction id (the first-light
/// heal's result), returning the def the file now holds.
pub fn heal_auto_tx(dialect_id: &str, pid: u16, def: &DeviceDef, verified_tx: u8) -> Result<DeviceDef> {
    let healed = with_lighting_tx(def, verified_tx);
    rewrite_auto(
        dialect_id,
        pid,
        &healed,
        &[format!(
            "#   - lighting effect tx 0x{verified_tx:02X}: HARDWARE-VERIFIED by first-light heal (state moved to the custom frame after off + display at that tx)."
        )],
    )?;
    Ok(healed)
}

/// The collision-free adoption identity: a pid is only unique WITHIN a wire family (two
/// families can share one — the reason auto files are named <dialect>-<pid>). Everything that
/// tracks adoption lifecycle (worker scope, retry ledger, inflight rows) keys on this pair,
/// never bare pid. Dialect ids are &'static str from the registry, so the pair is Copy.
pub type AdoptKey = (&'static str, u16);

/// The adoption key for an enumerated pipe, when some family claims it.
#[must_use]
pub fn adopt_key(info: &HidDeviceInfo) -> Option<AdoptKey> {
    crate::dialect::claimed_by(info).map(|d| (d.id(), info.pid))
}

/// One device adopted by [`adopt_unknown`].
pub struct Adopted {
    pub pid: u16,
    /// The wire family that claimed and synthesized this pipe (the `dialect` id half of its
    /// [`AdoptKey`]). Callers can report the family alongside the pid; the pid alone is ambiguous
    /// across families, so this is the disambiguator when two share one.
    pub dialect: &'static str,
    pub name: String,
    pub path: PathBuf,
}

/// The outcome of one [`adopt_unknown`] pass. Per-device problems land in `skipped` (with the
/// reason) instead of aborting the pass — one broken file or unwritable path must never stop a
/// DIFFERENT new device from being adopted.
#[derive(Default)]
pub struct Adoption {
    pub adopted: Vec<Adopted>,
    pub skipped: Vec<String>,
    /// Why each key this pass tried was not adopted, one per key.
    pub refused: Vec<(AdoptKey, Refusal)>,
    /// Outdated generated files moved aside (their backup paths) so this pass could rebuild them.
    pub retired: Vec<PathBuf>,
}

/// Why a pipe was not adopted, in words its device row can show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing answered the identity read: asleep, out of range, or busy with another app.
    Silent,
    /// It answered a command no device implements, so none of its answers can be trusted.
    Parrot,
    /// A learned file for it exists but does not load.
    BrokenFile(PathBuf),
    /// The collection could not be opened.
    OpenFailed(String),
    /// The learned file could not be written.
    WriteFailed(String),
    /// A raw HID collection that is not on a keyboard; VIA questions go only to keyboards.
    NotKeyboard,
}

impl Refusal {
    /// Could asking again change the answer?
    #[must_use]
    pub fn transient(&self) -> bool {
        matches!(self, Refusal::Silent | Refusal::OpenFailed(_) | Refusal::WriteFailed(_))
    }

    /// Which of two reasons for the same key says more.
    fn rank(&self) -> u8 {
        match self {
            Refusal::Silent => 0,
            Refusal::OpenFailed(_) => 1,
            Refusal::NotKeyboard => 2,
            Refusal::WriteFailed(_) => 3,
            Refusal::Parrot => 4,
            Refusal::BrokenFile(_) => 5,
        }
    }

    /// The reason as a device row says it.
    #[must_use]
    pub fn words(&self) -> String {
        match self {
            Refusal::Silent => "not answering yet".into(),
            Refusal::Parrot => "answers everything the same, so neuron can't tell what it does".into(),
            Refusal::BrokenFile(_) => "its learned file doesn't load".into(),
            Refusal::OpenFailed(_) => "couldn't be opened; another app may be holding it".into(),
            Refusal::WriteFailed(_) => "learned, but its file couldn't be saved".into(),
            Refusal::NotKeyboard => "not a keyboard".into(),
        }
    }
}

/// Keep one refusal per key, the most telling, and none for a key the pass adopted.
fn settle_refusals(out: &mut Adoption) {
    let adopted: Vec<AdoptKey> = out.adopted.iter().map(|a| (a.dialect, a.pid)).collect();
    let mut best: Vec<(AdoptKey, Refusal)> = Vec::new();
    for (k, r) in out.refused.drain(..) {
        if adopted.contains(&k) {
            continue;
        }
        match best.iter_mut().find(|(bk, _)| *bk == k) {
            Some(slot) if r.rank() > slot.1.rank() => slot.1 = r,
            Some(_) => {}
            None => best.push((k, r)),
        }
    }
    out.refused = best;
}

/// Bumped when synthesis changes the bytes it emits for hardware it may already have adopted.
/// 2: keyboard lighting left the Naga logo region. 3: keyboard lighting reads retried across tx
/// cohorts, effects on the backlight LED at openrazer's sizes, atlas matrix sizes. 4: mice take
/// their matrix size and reply wait from the mouse atlas. 5: VIA and HID++ devices learn colour
/// lighting, and VIA reads tell an answer from an echo. 6: a mouse whose logo-region read went
/// 6: a mouse whose logo-region read went unanswered takes the mouse atlas's LED.
/// 7: a multi-zone mouse (rows * cols > 2) whose atlas specifies whole-device LED 0x00 uses 0x00
/// for effects and custom frames even when logo brightness 0x04 answered.
/// 8: whole-device Razer matrix mice (`led_id = 0x00`) align extended effect ids (`spectrum = 0x03`,
/// `wave = 0x04`); unedited HID++ defs rebuild for empirical battery curves and unified probes.
pub const SYNTH_VERSION: u32 = 8;
/// Razer files from before this version are checked for the razer changes above.
const RAZER_RETIRE_BELOW: u32 = 4;
/// VIA and HID++ files from before this version are checked for the version-5 colour change.
const FAMILY_LIGHTING_RETIRE_BELOW: u32 = 5;
/// Razer mouse files from before this version are checked for the version-6 LED change.
const MOUSE_LED_RETIRE_BELOW: u32 = 6;
/// Multi-zone Razer mouse files from before this version are rebuilt when stuck on logo LED 0x04.
const MULTIZONE_MOUSE_LED_RETIRE_BELOW: u32 = 7;
/// Whole-device Razer mouse & HID++ battery updates retire unedited files older than v8.
const MULTIZONE_EFFECT_RETIRE_BELOW: u32 = 8;
const HIDPP_BATTERY_RETIRE_BELOW: u32 = 8;

/// The emitted header line carrying [`SYNTH_VERSION`].
const VERSION_MARK: &str = "# synth-version: ";

/// The synthesis version an auto file was written by; files without the mark predate it (1).
fn synth_version(text: &str) -> u32 {
    text.lines()
        .find_map(|l| l.strip_prefix(VERSION_MARK))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1)
}

/// Where [`retire_stale_auto_def`] keeps a set-aside file written by synthesis `version`.
fn stale_backup_path(path: &Path, version: u32) -> PathBuf {
    path.with_extension(format!("toml.v{version}.bak"))
}

/// Is this auto def an earlier synthesis that the current version builds differently? For a
/// keyboard (no DPI command): a file with no lighting block, or one whose lighting is exactly what
/// version 1 (6x22 matrix on the logo LED 0x04) or version 2 (6x22 matrix on LED 0x00, compact
/// framing) emitted. For a mouse: the generated 1x2 logo block, when the mouse atlas gives this PID
/// another matrix size or reply wait. Legacy lighting, lighting edited away from those shapes and
/// files whose backup already exists (a deliberately restored copy) are kept. Other edits are not
/// detectable; they survive in the backup. Pure: touches nothing.
pub(crate) fn is_stale_auto_def(path: &Path, text: &str, def: &DeviceDef) -> bool {
    if hand_edited(text) == Some(true) {
        return false;
    }
    let version = synth_version(text);
    if stale_backup_path(path, version).exists() {
        return false;
    }
    if def.dialect == "hidpp" {
        return version < HIDPP_BATTERY_RETIRE_BELOW
            || (version < FAMILY_LIGHTING_RETIRE_BELOW && def.lighting.is_none());
    }
    if def.dialect == "via" {
        return version < FAMILY_LIGHTING_RETIRE_BELOW && def.lighting.is_none();
    }
    if def.dialect == "razer" && version < MOUSE_LED_RETIRE_BELOW && is_unanswered_logo_mouse(def) {
        return true;
    }
    if def.dialect == "razer" && version < MULTIZONE_MOUSE_LED_RETIRE_BELOW && is_logo_multizone_mouse(def) {
        return true;
    }
    if def.dialect == "razer" && version < MULTIZONE_EFFECT_RETIRE_BELOW && is_swapped_whole_mouse_effects(def) {
        return true;
    }
    if version >= RAZER_RETIRE_BELOW || def.dialect != "razer" {
        return false;
    }
    if def.commands.contains_key("dpi") {
        return is_stale_mouse(def);
    }
    let Some(l) = def.lighting.as_ref() else {
        return true;
    };
    let generated_matrix = l.protocol == Protocol::Matrix
        && (l.rows, l.cols) == (6, 22)
        && l.framing == crate::lighting::Framing::Compact
        && l.display_args.is_none();
    let v1 = l.led_id == 0x04 && l.effect.args == [0x00, 0x04];
    let v2 = version == 2 && l.led_id == 0x00 && l.effect.args == [0x00, 0x00];
    generated_matrix && (v1 || v2)
}

/// A generated mouse block on the logo region 0x04 whose brightness read never answered, for a
/// mouse the atlas drives at another LED: version 6 asks that LED instead.
fn is_unanswered_logo_mouse(def: &DeviceDef) -> bool {
    if !def.commands.contains_key("dpi") {
        return false;
    }
    let Some(l) = def.lighting.as_ref() else {
        return false;
    };
    let generated = l.protocol == Protocol::Matrix
        && l.framing == crate::lighting::Framing::Compact
        && l.led_id == 0x04
        && l.effect.args == [0x00, 0x04]
        && l.display_args.is_none()
        && l.brightness.is_none();
    generated
        && def.modes.iter().filter_map(|md| crate::atlas::lookup_mouse(def.vendor_id, md.product_id)).any(|m| {
            m.led().preferred().is_some_and(|led| led != 0x04)
        })
}

/// A generated multi-zone mouse block stuck on logo LED 0x04 when the mouse atlas targets whole
/// device LED 0x00: version 7 separates effects/frames (0x00) from proven brightness (0x04).
fn is_logo_multizone_mouse(def: &DeviceDef) -> bool {
    if !def.commands.contains_key("dpi") {
        return false;
    }
    let Some(l) = def.lighting.as_ref() else {
        return false;
    };
    let generated = l.protocol == Protocol::Matrix
        && l.framing == crate::lighting::Framing::Compact
        && l.led_id == 0x04
        && l.effect.args == [0x00, 0x04]
        && l.custom_frame.as_ref().is_some_and(|cf| cf.args == [0x00, 0x04])
        && l.display_args.is_none()
        && u16::from(l.rows) * u16::from(l.cols) > 2;
    generated
        && def.modes.iter().filter_map(|md| crate::atlas::lookup_mouse(def.vendor_id, md.product_id)).any(|m| {
            m.led().preferred() == Some(0x00)
                && m.dims().preferred().is_none_or(|d| d == (l.rows, l.cols))
        })
}

fn is_swapped_whole_mouse_effects(def: &DeviceDef) -> bool {
    if !def.commands.contains_key("dpi") {
        return false;
    }
    let Some(l) = def.lighting.as_ref() else {
        return false;
    };
    l.protocol == Protocol::Matrix
        && l.framing == crate::lighting::Framing::Compact
        && l.display_args.is_none()
        && l.led_id == 0x00
        && l.effect.args == [0x00, 0x00]
        && l.effects.get("wave") == Some(&0x03)
        && l.effects.get("spectrum") == Some(&0x04)
}

pub(crate) fn is_auto_def_stale_on_disk(def: &DeviceDef, vid: u16, pid: u16) -> bool {
    let primary = auto_def_path_for(&def.dialect, vid, pid);
    let path = if primary.exists() {
        primary
    } else if let Some(found) = find_auto_def(&def.dialect, pid) {
        found
    } else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(disk_def) = toml::from_str::<DeviceDef>(&text) else {
        return false;
    };
    is_stale_auto_def(&path, &text, &disk_def)
}

fn is_stale_mouse(def: &DeviceDef) -> bool {
    let Some(m) = def.modes.iter().find_map(|md| crate::atlas::lookup_mouse(def.vendor_id, md.product_id)) else {
        return false;
    };
    let Some(l) = def.lighting.as_ref() else {
        return false;
    };
    let generated = l.protocol == Protocol::Matrix
        && (l.rows, l.cols) == (1, 2)
        && l.framing == crate::lighting::Framing::Compact
        && l.led_id == 0x04
        && l.display_args.is_none();
    let dims = m.dims().preferred().is_some_and(|d| d != (1, 2));
    let wait = m.reply_wait_us().is_some_and(|w| stream_wait_for(0, true, Some(w)) != def.stream_wait_us);
    generated && (dims || wait)
}

/// Move a stale auto def (see [`is_stale_auto_def`]) to `<name>.toml.v<N>.bak` so adoption can
/// rebuild it. Never replaces an existing backup. `Ok(None)` when the file is not stale.
#[cfg(test)]
fn retire_stale_auto_def(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let text = std::fs::read_to_string(path)?;
    let Ok(def) = toml::from_str::<DeviceDef>(&text) else {
        return Ok(None);
    };
    if !is_stale_auto_def(path, &text, &def) {
        return Ok(None);
    }
    let backup = stale_backup_path(path, synth_version(&text));
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&backup)?;
        f.write_all(text.as_bytes())?;
    }
    std::fs::remove_file(path)?;
    crate::registry::invalidate();
    Ok(Some(backup))
}

/// Where an auto-synthesized def lives (in the run root, like every other config path). Keyed by
/// the synthesizing DIALECT's id so two families that share a pid can't collide on one filename:
/// `devices/auto/<dialect_id>-<pid>.toml`. Razer's id is literally "razer", so every existing
/// auto file name (`razer-<pid>.toml`) is IDENTICAL — the generalization renames nothing on disk.
#[must_use]
pub fn auto_def_path(dialect_id: &str, pid: u16) -> PathBuf {
    crate::runroot::run_root()
        .join("devices")
        .join("auto")
        .join(format!("{dialect_id}-{pid:04x}.toml"))
}

/// Where a pipe's learned file goes. VIA and LampArray claim every vendor, and QMK boards reuse
/// default pids, so their files carry the vendor id too; the single-vendor dialects keep
/// [`auto_def_path`].
#[must_use]
pub fn auto_def_path_for(dialect_id: &str, vid: u16, pid: u16) -> PathBuf {
    if matches!(dialect_id, "via" | "lamparray") {
        auto_def_path(dialect_id, pid).with_file_name(format!("{dialect_id}-{vid:04x}-{pid:04x}.toml"))
    } else {
        auto_def_path(dialect_id, pid)
    }
}

/// The learned file for `dialect_id` and `pid`, whichever vendor's it is.
#[must_use]
pub fn find_auto_def(dialect_id: &str, pid: u16) -> Option<PathBuf> {
    let plain = auto_def_path(dialect_id, pid);
    if plain.exists() {
        return Some(plain);
    }
    let suffix = format!("-{pid:04x}.toml");
    let prefix = format!("{dialect_id}-");
    std::fs::read_dir(plain.parent()?).ok()?.flatten().map(|e| e.path()).find(|p| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&prefix) && n.ends_with(&suffix))
    })
}

/// Find every connected Razer `razer_report` pipe the registry does NOT recognize, synthesize
/// a def for it, and write `devices/auto/razer-<pid>.toml`. Existing files are never
/// overwritten (they are the user's config now — a present-but-unloadable one is reported in
/// `skipped` instead). Per-device failures skip that device only; `Err` is reserved for HID
/// enumeration itself failing. Reload the registry to pick the new files up.
pub fn adopt_unknown(reg: &Registry) -> Result<Adoption> {
    adopt_filtered(reg, None)
}

/// Like [`adopt_unknown`], but adopt ONLY the given [`AdoptKey`]s — any other unknown pipe seen in
/// enumeration is left untouched. The app's background workers use this: a worker spawned for
/// one key must not also probe a DIFFERENT key that another worker is already adopting, or the
/// two race the `auto_def_path().exists()` check and double-write the same file. Constraining
/// each worker to its own keys is the single-writer half of the auto-file ownership rule (the
/// single-probe half is the caller's spawn guard). Keying on `(dialect, pid)` — not bare pid —
/// is what keeps that scope tight when two families share a pid: worker A's key never matches
/// worker B's same-pid pipe, so the two can't overlap on the other family's control pipe.
pub fn adopt_keys(reg: &Registry, keys: &[AdoptKey]) -> Result<Adoption> {
    adopt_filtered(reg, Some(keys))
}

/// Shared adoption pass. `only = None` adopts every unrecognized claimed pipe; `only = Some(keys)`
/// restricts the pass to those [`AdoptKey`]s (skipping any enumerated pipe whose key isn't in the
/// slice) so concurrent callers never overlap on a family+pid. Logic is otherwise identical for
/// both wrappers.
fn adopt_filtered(reg: &Registry, only: Option<&[AdoptKey]>) -> Result<Adoption> {
    let infos = transport::enumerate().context("HID enumeration failed")?;
    let mut out = Adoption::default();
    // The dedupe ledger keys on the FULL adoption identity, not bare pid: two families sharing a
    // pid each get their own probe (marking one tried must not veto the other's sibling pipe).
    let mut tried: Vec<AdoptKey> = Vec::new();
    let mut probe_after: Vec<u16> = Vec::new();
    for i in &infos {
        // Route by CLAIMING, not a hardcoded razer signature: the first dialect whose `claims()`
        // is true owns this pipe and will `probe()` it. A pipe no family claims is not ours to
        // synthesize (it may still be interested-but-unclaimed — that's the ledger's job, not
        // adoption's). This is the generalization: adding a dialect makes its pipes adoptable here.
        let Some(d) = dialects().iter().copied().find(|d| d.claims(i)) else {
            continue;
        };
        // The adoption identity of THIS pipe. `d` is the claiming dialect the loop just resolved —
        // identical to what `adopt_key(i)` would recompute (both use the first claiming dialect),
        // so we reuse it rather than re-run `claimed_by`. A pipe no family claims already skipped
        // above, so it can never match a caller's key — the unchanged "not ours" skip.
        let key: AdoptKey = (d.id(), i.pid);
        // Filtered pass: leave keys this caller wasn't asked to adopt to whoever owns them.
        if only.is_some_and(|keys| !keys.contains(&key)) {
            continue;
        }
        // Already-known is a FAMILY question, not a pid one: this pipe is covered only when ITS
        // claiming family (`d.id()` = key.0) already has a loaded def. A razer def on this pid must
        // NOT suppress adopting the same physical unit's second-family pipe (the review-blocking
        // suppression `find_by_pid(...).is_some()` caused). `knows_family` restores that.
        if !reg.needs_adoption(i.vid, i.pid, d.id()) || tried.contains(&key) {
            continue;
        }
        let file = auto_def_path_for(d.id(), i.vid, i.pid);
        let existing_path = if file.exists() { Some(file.clone()) } else { find_auto_def(d.id(), i.pid) };
        let mut stale_existing: Option<(PathBuf, String, u32)> = None;
        if let Some(ref existing) = existing_path {
            match std::fs::read_to_string(existing).ok().and_then(|txt| {
                toml::from_str::<DeviceDef>(&txt)
                    .ok()
                    .map(|def| (txt, def))
            }) {
                Some((old_text, old_def)) if is_stale_auto_def(existing, &old_text, &old_def) => {
                    let old_ver = synth_version(&old_text);
                    stale_existing = Some((existing.clone(), old_text, old_ver));
                }
                _ if reg.knows_family(i.vid, i.pid, d.id()) => continue,
                _ => {
                    tried.push(key);
                    out.skipped.push(format!(
                        "pid {:04x}: {} exists but the registry does not resolve it — fix or delete that file",
                        i.pid,
                        existing.display()
                    ));
                    out.refused.push((key, Refusal::BrokenFile(existing.clone())));
                    continue;
                }
            }
        }
        // Several collections share one pid; probe pipes until one talks. Only a talking
        // pipe marks the pid tried — a mute vendor collection must not veto its sibling.
        let synth = if d.id() == "razer" {
            // Every collection of this unit was just probed; another pass would repeat it.
            tried.push(key);
            razer_best_pipe(&infos, i)
        } else {
            let mut ctx = SynthCtx::from_info(i);
            let unit = transport::unit_key(i);
            ctx.keyboard = infos.iter().any(|s| {
                s.pid == i.pid && (s.usage_page, s.usage) == (0x0001, 0x0006) && transport::unit_key(s) == unit
            });
            if d.id() == "via" && !ctx.keyboard {
                Err(Refusal::NotKeyboard)
            } else {
                match transport::open_path(&i.path) {
                    Ok(t) => d.probe(&*t, &ctx).ok_or(Refusal::Silent),
                    Err(e) => Err(Refusal::OpenFailed(e.to_string())),
                }
            }
        };
        let mut synth = match synth {
            Ok(s) => s,
            Err(r) => {
                out.refused.push((key, r));
                continue;
            }
        };
        // Family identity is OWNED by this loop, not trusted from the probe: the file name and
        // the def's `dialect` field both derive from the claiming dialect's `d.id()`, so they
        // can never disagree — in any build profile.
        synth.def.dialect = d.id().to_string();
        tried.push(key);
        if let Some((old_path, old_text, old_ver)) = stale_existing {
            let backup = stale_backup_path(&old_path, old_ver);
            let backup_res = (|| -> std::io::Result<()> {
                use std::io::Write as _;
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&backup)?;
                f.write_all(old_text.as_bytes())?;
                if old_path != file {
                    let _ = std::fs::remove_file(&old_path);
                }
                Ok(())
            })();
            if let Err(e) = backup_res {
                out.skipped.push(format!(
                    "pid {:04x}: setting aside the outdated {} failed: {e}",
                    i.pid,
                    old_path.display()
                ));
                out.refused.push((key, Refusal::WriteFailed(e.to_string())));
                continue;
            }
            out.retired.push(backup);
        }
        let write = write_atomic(&file, &emit_toml(&synth));
        crate::registry::invalidate();
        if write.is_ok() && d.id() == "razer" && !synth.def.commands.contains_key("dpi") {
            probe_after.push(i.pid);
        }
        match write {
            Ok(()) => out.adopted.push(Adopted {
                pid: i.pid,
                dialect: d.id(),
                name: synth.def.name.clone(),
                path: file,
            }),
            Err(e) => {
                out.skipped.push(format!("pid {:04x}: writing {} failed: {e}", i.pid, file.display()));
                out.refused.push((key, Refusal::WriteFailed(e.to_string())));
            }
        }
    }
    settle_refusals(&mut out);
    // A learned keyboard keeps a read-only lighting probe beside its file, so a device report can
    // carry what the board answered without anyone running a command. After the pass, so the probe
    // never delays another device's adoption.
    for pid in probe_after {
        let _ = crate::lightprobe::record(pid);
    }
    Ok(out)
}

/// Synthesize one Razer unit from the collection that carries its lighting.
///
/// A keyboard can expose the 91-byte control shape on several interfaces, and a collection that
/// answers the identity getters is not necessarily the one that answers lighting (OpenRGB moved
/// the BlackWidow V3 to interface 3, usage 0x0C/0x01, for exactly this). So every claimed
/// collection of the unit is probed, the atlas's collections first, and the first whose synthesis
/// carries lighting wins; otherwise the first that talks. When the chosen collection's shape
/// repeats on another interface, the def pins its interface so the device opens the same one.
fn razer_best_pipe(infos: &[HidDeviceInfo], first: &HidDeviceInfo) -> Result<Synthesis, Refusal> {
    let d = crate::dialect::by_id("razer").ok_or(Refusal::Silent)?;
    let has_group = transport::physical_group(first).is_some();
    let unit = transport::unit_key(first);
    let duplicate_ungrouped_shape = !has_group && {
        type SeenShapeUnit = ((u16, u16, Option<u8>), String);
        let mut seen: Vec<SeenShapeUnit> = Vec::new();
        infos
            .iter()
            .filter(|i| i.vid == first.vid && i.pid == first.pid && transport::physical_group(i).is_none())
            .any(|i| {
                let shape = (i.usage_page, i.usage, i.interface());
                let uk = transport::unit_key(i);
                if let Some((_, prev_unit)) = seen.iter().find(|(s, _)| *s == shape) {
                    *prev_unit != uk
                } else {
                    seen.push((shape, uk));
                    false
                }
            })
    };
    let restrict_unit = has_group || duplicate_ungrouped_shape;
    let siblings: Vec<&HidDeviceInfo> = infos
        .iter()
        .filter(|i| {
            i.vid == first.vid
                && i.pid == first.pid
                && (!restrict_unit || transport::unit_key(i) == unit)
        })
        .collect();
    // The unit enumerates a boot-keyboard collection: a keyboard, not a mat, dock or stand.
    let keyboard = siblings.iter().any(|i| (i.usage_page, i.usage) == (0x0001, 0x0006));
    let mut pipes: Vec<&HidDeviceInfo> = siblings.into_iter().filter(|i| d.claims(i)).collect();
    let (shapes, iface) = if let Some(k) = crate::atlas::lookup(first.vid, first.pid) {
        (k.collections(), k.interface().preferred())
    } else if let Some(m) = crate::atlas::lookup_mouse(first.vid, first.pid) {
        (m.collections(), m.interface().preferred())
    } else {
        (Vec::new(), None)
    };
    if !shapes.is_empty() || iface.is_some() {
        pipes.sort_by_key(|i| {
            let best_shape = shapes
                .iter()
                .enumerate()
                .filter(|(_, c)| (c.usage_page, c.usage) == (i.usage_page, i.usage))
                .filter_map(|(pos, c)| match (c.interface, i.interface()) {
                    (Some(ci), Some(ii)) if ci == ii => Some((0u8, pos)),
                    (Some(_), Some(_)) => None,
                    (None, _) | (_, None) => Some((1u8, pos)),
                })
                .min()
                .unwrap_or((2u8, shapes.len()));
            let on_iface = iface.is_some() && i.interface() == iface;
            (best_shape, !on_iface)
        });
    }
    let mut fallback: Option<(Synthesis, &HidDeviceInfo)> = None;
    let mut chosen: Option<(Synthesis, &HidDeviceInfo)> = None;
    let mut why = Refusal::Silent;
    let mut opened = false;
    for &i in &pipes {
        let t = match transport::open_path(&i.path) {
            Ok(t) => t,
            Err(e) => {
                if !opened {
                    why = Refusal::OpenFailed(e.to_string());
                }
                continue;
            }
        };
        opened = true;
        let ctx = SynthCtx { keyboard, ..SynthCtx::from_info(i) };
        let s = match synthesize_explained(&*t, &ctx) {
            Ok(s) => s,
            Err(r) => {
                if r.rank() > why.rank() {
                    why = r;
                }
                continue;
            }
        };
        if s.def.lighting.is_some() {
            chosen = Some((s, i));
            break;
        }
        if fallback.is_none() {
            fallback = Some((s, i));
        }
    }

    let (mut s, info) = chosen.or(fallback).ok_or(why)?;
    let twins = pipes.iter().filter(|p| {
        (p.usage_page, p.usage, p.feature_len) == (info.usage_page, info.usage, info.feature_len)
    });
    let atlas_pinned = info.interface().is_some()
        && (shapes
            .iter()
            .any(|c| (c.usage_page, c.usage) == (info.usage_page, info.usage) && c.interface == info.interface())
            || iface == info.interface());
    if twins.count() > 1 || atlas_pinned {
        s.def.control_interface.interface = info.interface();
    }
    Ok(s)
}

/// Are there connected control pipes SOME dialect claims but the registry doesn't recognize?
/// Cheap (one HID enumeration, no device I/O) — the app's scan tick uses this to decide whether
/// adoption is worth spawning at all. Generalized the same way as [`adopt_filtered`]: a pipe is
/// adoptable iff a dialect claims it (was: the hardcoded razer signature), so a new dialect's
/// unknown pipes light this up with no change here.
#[must_use]
pub fn unknown_present(reg: &Registry) -> Vec<u16> {
    let Ok(infos) = transport::enumerate() else {
        return Vec::new();
    };
    let mut pids: Vec<u16> = infos
        .iter()
        // A pipe is adoptable iff a family claims it AND that CLAIMING family isn't yet loaded.
        // Family-scoped (not `find_by_pid(...).is_none()`): a second family on an already-known pid
        // must still light up the "adoption worth spawning" signal, or it could never be adopted.
        .filter_map(|i| crate::dialect::claimed_by(i).map(|d| (i, d)))
        .filter(|(i, d)| reg.needs_adoption(i.vid, i.pid, d.id()))
        .map(|(i, _)| i.pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// One pipe that some dialect is INTERESTED in (our vendor's hardware) but NONE claims (no
/// protocol we speak) and the registry can't resolve — the raw enumeration facts, no device I/O.
pub struct UnclaimedPipe {
    pub vid: u16,
    pub pid: u16,
    pub product: String,
    pub feature_len: u16,
    pub usage_page: u16,
    pub usage: u16,
}

/// The UNCLAIMED LEDGER: every connected pipe a dialect is `interested` in but none `claims`,
/// and which the registry doesn't resolve. This is the data source for the failed-adoption
/// surface (wave 2b — the dim "our vendor's hardware, no protocol we speak" row) and the parking
/// spot the audio-sidecar recon (DIALECT-RND §audio: the 41-byte sound card, the 64-byte Seiren)
/// reads from. Pure enumeration — dedupe by (pid, `usage_page`, usage), no probing (you cannot
/// safely sweep a framing you don't know).
#[must_use]
pub fn unclaimed_pipes(reg: &Registry) -> Vec<UnclaimedPipe> {
    let Ok(infos) = transport::enumerate() else {
        return Vec::new();
    };
    unclaimed_from(reg, &infos)
}

/// The ledger computed over an ENUMERATION the caller already has — the no-double-enumerate half of
/// [`unclaimed_pipes`] (which delegates here after enumerating). The app's `scan_devices` is already
/// holding its HID enumeration when it wants the failed-adoption rows, so it calls THIS and avoids a
/// second `transport::enumerate()` per scan tick. Pure over the slice; same keep/dedupe rule.
#[must_use]
pub fn unclaimed_from(reg: &Registry, infos: &[HidDeviceInfo]) -> Vec<UnclaimedPipe> {
    // The DRIVEN-UNIT shield, unit-identity edition (Ruling C.2). The old `find_by_pid(...).is_some()`
    // suppression kept a RECOGNIZED device's sibling collections (the Naga alone has ~11 non-control
    // pipes, all interested-but-unclaimed) out of the footnote — but that shield is dialect-blind and
    // would wrongly veto a genuine second-family pipe. The physically true rule is UNIT identity: a
    // pipe is a driven unit's own sibling (not inventory) iff its `path_instance` matches a collection
    // that some loaded def RESOLVES as a control pipe. Precompute that instance set ONCE — O(n)
    // find_for_pipe calls over the enumeration — instead of resolving per pipe (which would be O(n²)
    // resolver calls). ACCEPTED EDGE: a second-family pipe on an already-DRIVEN unit stays OFF the
    // ledger; that's fine — it is adoptable via `knows_family` once its dialect exists (the ledger is
    // for hardware with NO path forward, e.g. the Seiren / sound card — their own units, no resolvable
    // control pipe — which correctly stay listed).
    let driven: std::collections::HashSet<String> = infos
        .iter()
        .filter(|c| reg.find_for_pipe(c).is_some())
        .map(super::transport::HidDeviceInfo::instance)
        .collect();
    let mut out: Vec<UnclaimedPipe> = Vec::new();
    for i in infos {
        // Kept iff SOME dialect is curious (our vendor) but NONE can frame it, and the pipe isn't a
        // sibling of a driven unit. A pipe no family is even interested in is simply not ours.
        let interested = dialects().iter().any(|d| d.interested(i));
        let claimed = dialects().iter().any(|d| d.claims(i));
        if !interested || claimed || driven.contains(&i.instance()) {
            continue;
        }
        // ONE row per pid, pointing at the pipe worth reconning: the row's byte-size is a recon hint,
        // so keep the LARGEST feature_len (the vendor-protocol candidate). The old keep-first rule
        // labeled the user's sound card by its 0-byte consumer-control pipe — which enumerated ahead
        // of the interesting 41-byte vendor pipe on the same pid.
        if let Some(existing) = out.iter_mut().find(|u| u.pid == i.pid) {
            if i.feature_len > existing.feature_len {
                *existing = UnclaimedPipe {
                    vid: i.vid,
                    pid: i.pid,
                    product: i.product.clone(),
                    feature_len: i.feature_len,
                    usage_page: i.usage_page,
                    usage: i.usage,
                };
            }
            continue; // dedupe sibling collections of the same pipe (keep the fattest)
        }
        out.push(UnclaimedPipe {
            vid: i.vid,
            pid: i.pid,
            product: i.product.clone(),
            feature_len: i.feature_len,
            usage_page: i.usage_page,
            usage: i.usage,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Report, BUF_LEN};
    use std::sync::Mutex;

    /// The pending request: (class, id, data size, first two args).
    type Pending = (u8, u8, u8, [u8; 2]);

    /// A scripted `razer_report` device: answers SUCCESS (with canned args) for the (class, id)
    /// pairs it "supports", UNSUPPORTED for everything else — the same yes/no contract the
    /// real firmware gives the probe.
    struct MockDevice {
        supports: Vec<(u8, u8, [u8; 80])>,
        /// (class, id, first two args) requests refused even though the opcode is supported.
        refused: Vec<(u8, u8, [u8; 2])>,
        last: Mutex<Option<Pending>>,
        /// The pending request's tx, echoed in the reply as firmware does.
        tx: Mutex<u8>,
    }

    impl MockDevice {
        fn new(cmds: &[(u8, u8)]) -> Self {
            MockDevice {
                supports: cmds.iter().map(|&(c, i)| (c, i, [0u8; 80])).collect(),
                refused: Vec::new(),
                last: Mutex::new(None),
                tx: Mutex::new(PROBE_TX),
            }
        }
        fn refusing_args(mut self, class: u8, id: u8, args: [u8; 2]) -> Self {
            self.refused.push((class, id, args));
            self
        }
        fn with_args(mut self, class: u8, id: u8, args: &[u8]) -> Self {
            for (c, i, a) in &mut self.supports {
                if *c == class && *i == id {
                    a[..args.len()].copy_from_slice(args);
                }
            }
            self
        }
    }

    impl Transport for MockDevice {
        fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
            *self.last.lock().unwrap() = Some((buf[7], buf[8], buf[6], [buf[9], buf[10]]));
            *self.tx.lock().unwrap() = buf[2];
            Ok(())
        }
        fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
            let Some((class, id, size, head)) = *self.last.lock().unwrap() else {
                anyhow::bail!("no pending command");
            };
            let mut rep = Report::command(*self.tx.lock().unwrap(), class, id, size);
            let refused = self.refused.contains(&(class, id, head));
            match self.supports.iter().find(|(c, i, _)| *c == class && *i == id && !refused) {
                Some((_, _, args)) => {
                    rep.status = 0x02; // SUCCESS
                    rep.args = *args;
                    if matches!((class, id), (0x0F, 0x84) | (0x03, 0x83)) && args[..2] == [0, 0] {
                        rep.args[..2].copy_from_slice(&head);
                    }
                }
                None => rep.status = 0x05, // UNSUPPORTED
            }
            let out = rep.to_buf();
            let n = buf.len().min(BUF_LEN);
            buf[..n].copy_from_slice(&out[..n]);
            Ok(n)
        }
    }

    fn ctx(pid: u16, product: &str) -> SynthCtx {
        SynthCtx {
            vid: RAZER_VID,
            pid,
            usage_page: 0x0001,
            usage: 0x0002,
            feature_len: RAZER_FEATURE_LEN,
            product: product.into(),
            keyboard: false,
        }
    }

    #[test]
    fn probe_rejects_short_or_invalid_razer_replies() {
        struct Reply {
            bytes: [u8; BUF_LEN],
            reported: usize,
        }
        impl Transport for Reply {
            fn set_feature(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                let n = self.reported.min(buf.len());
                buf[..n].copy_from_slice(&self.bytes[..n]);
                Ok(n)
            }
        }
        let mut report = Report::command(PROBE_TX, 0x00, 0x81, 2);
        report.status = 2;
        report.args[..2].copy_from_slice(&[1, 2]);
        let good = report.to_buf();
        assert!(timed_exec(&Reply { bytes: good, reported: BUF_LEN }, PROBE_TX, 0x00, 0x81, 2, &[], 1).is_some());
        let mut with_reserved = good;
        with_reserved[90] = 0x5A;
        assert!(
            timed_exec(&Reply { bytes: with_reserved, reported: BUF_LEN }, PROBE_TX, 0x00, 0x81, 2, &[], 1).is_some(),
            "trailing un-CRC'd reserved byte must not hide a valid reply"
        );
        // Synthetic variable-length reply: request capacity is not a reply-length contract.
        report.class = 0x04;
        report.id = 0x86;
        report.data_size = 10;
        report.args[..10].copy_from_slice(&[0, 1, 1, 1, 0x03, 0x20, 0x03, 0x20, 0, 0]);
        assert!(timed_exec(&Reply { bytes: report.to_buf(), reported: BUF_LEN }, PROBE_TX, 0x04, 0x86, 0x26, &[], 1).is_some());
        for (name, bytes, reported) in [
            ("short read", good, 9),
            ("wrong transaction", { let mut b = good; b[2] ^= 1; b }, BUF_LEN),
            ("bad checksum", { let mut b = good; b[9] ^= 1; b }, BUF_LEN),
            ("nonzero report id", { let mut b = good; b[0] = 1; b }, BUF_LEN),
            ("invalid payload size", { let mut b = good; b[6] = 81; b[89] = crate::protocol::crc(&b); b }, BUF_LEN),
        ] {
            assert!(timed_exec(&Reply { bytes, reported }, PROBE_TX, 0x00, 0x81, 2, &[], 1).is_none(), "{name}");
        }
    }

    /// A matrix-era wireless mouse shaped like the Naga V2 Pro (getter space only). 0x00/0xC0 is
    /// absent: the live Naga dongle answered it UNSUPPORTED (ledger `razer/00/c0`).
    fn mock_matrix_mouse() -> MockDevice {
        MockDevice::new(&[
            (0x00, 0x81), (0x00, 0x82), (0x00, 0x84), (0x00, 0x85),
            (0x04, 0x85), (0x04, 0x83), (0x04, 0x86),
            (0x07, 0x80), (0x07, 0x84),
            (0x06, 0x8E), (0x06, 0x80), (0x06, 0x8D),
            (0x0F, 0x84), (0x0F, 0x82),
        ])
        .with_args(0x00, 0x82, b"UNIT12345SERIAL")
    }

    /// A legacy-era wired keyboard shaped like the `BlackWidow` Chroma V2. Answers the FIRMWARE
    /// GAME MODE getter (0x03/0x80) too — the Win-key-kill probe legacy boards respond to.
    fn mock_legacy_keyboard() -> MockDevice {
        MockDevice::new(&[
            (0x00, 0x81), (0x00, 0x82), (0x00, 0x84),
            (0x03, 0x80), (0x03, 0x83), (0x03, 0x88), (0x03, 0x89),
        ])
        .with_args(0x03, 0x83, &[0x01, 0x05, 0x66])
    }

    #[test]
    fn a_mouse_that_dozes_off_mid_sweep_is_not_written_down() {
        /// Answers like `inner` for its first `awake` requests, then never again.
        struct Dozing {
            inner: MockDevice,
            sent: std::sync::atomic::AtomicUsize,
            awake: usize,
        }
        impl Transport for Dozing {
            fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
                self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.inner.set_feature(buf)
            }
            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                if self.sent.load(std::sync::atomic::Ordering::Relaxed) > self.awake {
                    return Ok(0);
                }
                self.inner.get_feature(buf)
            }
        }
        let c = ctx(0x0099, "Razer Basilisk V3");
        let awake = Dozing { inner: mock_matrix_mouse(), sent: 0.into(), awake: usize::MAX };
        assert!(synthesize_explained(&awake, &c).is_ok());
        let sweep = awake.sent.load(std::sync::atomic::Ordering::Relaxed);
        // Asleep before the sweep's last request: what answered before then is not the device.
        let dozed = Dozing { inner: mock_matrix_mouse(), sent: 0.into(), awake: sweep - 1 };
        assert!(matches!(synthesize_explained(&dozed, &c), Err(Refusal::Silent)));
    }

    #[test]
    fn a_mouse_the_atlas_knows_gets_its_strip_and_its_receiver_wait() {
        // Basilisk V3: an 11-LED strip, wired (openrazer waits 600 µs), so no pacing despite a battery
        // getter answering.
        let s = synthesize(&mock_matrix_mouse(), &ctx(0x0099, "Razer Basilisk V3")).unwrap();
        let l = s.def.lighting.as_ref().unwrap();
        assert_eq!((l.rows, l.cols), (1, 11));
        assert_eq!(l.led_id, 0x00, "multi-zone Basilisk V3 routes effects/frames to all zones");
        assert_eq!(l.effect.args, [0x00, 0x00]);
        assert_eq!(l.custom_frame.as_ref().unwrap().args, [0x00, 0x00]);
        assert_eq!(l.brightness.as_ref().unwrap().args, [0x00, 0x04], "brightness stays on proven 0x04");
        assert!(s.def.commands.contains_key("set_brightness"));
        // the atlas adds no wait; only the measured round trip can, and a busy test host can be slow
        assert_eq!(s.def.stream_wait_us, stream_wait_for(s.roundtrip_ms.unwrap_or(0), false, None));
        assert!(s.provenance.iter().any(|p| p.contains("1x11: mouse atlas")), "{:?}", s.provenance);
        let text = emit_toml(&s);
        assert!(text.contains("mouse atlas:"), "{text}");
        // Viper Ultimate on its receiver: openrazer waits 59.9 ms there.
        let s = synthesize(&mock_matrix_mouse(), &ctx(0x007A, "Razer Viper Ultimate")).unwrap();
        assert_eq!(s.def.stream_wait_us, 59_900);
        assert_eq!(s.def.lighting.as_ref().map(|l| (l.rows, l.cols)), Some((1, 1)));
    }

    #[test]
    fn basilisk_v3_0099_prefers_if3_000c_0001_and_retires_v6_logo_only() {
        use crate::transport::mock::{MockBackend, MockDevice as BusDevice};
        let _serial = crate::transport::mock::test_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut backend = MockBackend::new();
        let decoy = backend.with(BusDevice::new(HidDeviceInfo {
            vid: RAZER_VID,
            pid: 0x0099,
            usage_page: 0x0001,
            usage: 0x0002,
            feature_len: BUF_LEN as u16,
            input_len: 0,
            output_len: 0,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_0099&mi_00#7&decoy&0&0000"),
            product: "Razer Basilisk V3".into(),
        }));
        backend.with(
            BusDevice::new(HidDeviceInfo {
                vid: RAZER_VID,
                pid: 0x0099,
                usage_page: 0x000C,
                usage: 0x0001,
                feature_len: BUF_LEN as u16,
                input_len: 0,
                output_len: 0,
                input_reports: std::collections::BTreeMap::new(),
                output_reports: std::collections::BTreeMap::new(),
                feature_reports: std::collections::BTreeMap::new(),
                path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_0099&mi_03#8&ctrl&0&0000"),
                product: "Razer Basilisk V3".into(),
            })
            .answering(0x00, 0x81, &[0x01, 0x00])
            .answering(0x00, 0x84, &[0x00, 0x00])
            .answering(0x04, 0x85, &[0x00, 0x03, 0x20, 0x03, 0x20])
            .answering(0x0F, 0x84, &[0x00, 0x04, 0xFF])
            .answering(0x0F, 0x82, &[0x00, 0x01, 0x08]),
        );
        let _bus = crate::transport::install_backend(std::sync::Arc::new(backend));
        let infos = crate::transport::enumerate().unwrap();
        let first = infos.iter().find(|i| i.pid == 0x0099).unwrap();
        let s = razer_best_pipe(&infos, first).expect("if3 000C/0001 adopted over mute if0");
        assert_eq!(s.def.control_interface.usage_page, 0x000C);
        assert_eq!(s.def.control_interface.usage, 0x0001);
        assert_eq!(s.def.control_interface.interface, Some(3), "pinned to atlas interface 3");
        // Atlas put if3 first, so the mute if0 decoy was not even needed once if3 succeeded.
        assert!(decoy.asked().is_empty(), "mouse atlas sorted if3 000C/0001 first");
        let l = s.def.lighting.as_ref().unwrap();
        assert_eq!((l.rows, l.cols, l.led_id), (1, 11, 0x00));
        assert_eq!(l.effects.get("spectrum"), Some(&0x03));
        assert_eq!(l.effects.get("wave"), Some(&0x04));
        assert_eq!(l.brightness.as_ref().unwrap().args, [0x00, 0x04]);

        let mut old_v6 = s.def.clone();
        let ol = old_v6.lighting.as_mut().unwrap();
        ol.led_id = 0x04;
        ol.effect.args = vec![0x00, 0x04];
        ol.custom_frame.as_mut().unwrap().args = vec![0x00, 0x04];
        let v6_text = restamp_version(&emit_toml(&s), Some(6));
        let path = std::env::temp_dir().join("neuron-v6-multizone-0099.toml");
        assert!(is_stale_auto_def(&path, &v6_text, &old_v6), "v6 logo-only 0099 rebuilds as v8 whole-mouse");
        let edited_v6_text = v6_text.replacen("cols = 11", "cols = 5", 1);
        old_v6.lighting.as_mut().unwrap().cols = 5;
        assert!(!is_stale_auto_def(&path, &edited_v6_text, &old_v6), "hand-edited dims stay intact");

        let mut old_v7 = s.def.clone();
        let ol7 = old_v7.lighting.as_mut().unwrap();
        ol7.effects.insert("wave".into(), 0x03);
        ol7.effects.insert("spectrum".into(), 0x04);
        let v7_text = restamp_version(&emit_toml(&s), Some(7));
        assert!(is_stale_auto_def(&path, &v7_text, &old_v7), "unedited v7 whole-mouse swapped effect ids rebuild to v8");
    }

    #[test]
    fn synthesizes_matrix_mouse_matching_the_curated_naga_def() {
        let s = synthesize(&mock_matrix_mouse(), &ctx(0x00A8, "Razer Naga V2 Pro")).unwrap();
        let d = &s.def;
        // The curated Naga def is the ground truth this synthesis must reproduce.
        let naga: DeviceDef =
            toml::from_str(include_str!("../devices/razer-naga-v2-pro.toml")).unwrap();
        for name in [
            "firmware_version", "serial", "device_mode", "polling_rate", "set_polling",
            "dpi", "set_dpi", "dpi_stages", "set_dpi_stages",
            "dpi_stages_active", "battery_level", "charging_status", "storage_info",
            "brightness", "set_brightness", "lighting_state",
        ] {
            let (a, b) = (d.command(name), naga.command(name));
            let a = a.unwrap_or_else(|| panic!("synth missing '{name}'"));
            let b = b.unwrap_or_else(|| panic!("curated missing '{name}'"));
            assert_eq!(
                (a.class, a.id, a.size, &a.args),
                (b.class, b.id, b.size, &b.args),
                "spec mismatch for '{name}'"
            );
        }
        assert_eq!(d.transaction_id, naga.transaction_id, "matrix era tx");
        // The curated def declares polling2 despite that UNSUPPORTED reply (a recorded ledger
        // conflict); synthesis follows the reply and emits neither the getter nor its setter.
        assert!(d.command("polling2").is_none());
        assert!(d.command("set_polling2").is_none());
        let (l, nl) = (d.lighting.as_ref().unwrap(), naga.lighting.as_ref().unwrap());
        assert_eq!(l.protocol, Protocol::Matrix);
        assert_eq!((l.led_id, l.custom_id, l.varstore), (nl.led_id, nl.custom_id, nl.varstore));
        assert_eq!(l.effects, nl.effects);
        assert_eq!(l.effect, nl.effect);
        assert_eq!(l.custom_frame, nl.custom_frame);
        assert_eq!(l.brightness, nl.brightness);
        assert_eq!((l.rows, l.cols), (nl.rows, nl.cols), "dpi-present heuristic = mouse dims");
        assert_eq!(d.name, "Razer Naga V2 Pro");
        assert_eq!(s.serial, "UNIT12345SERIAL");
        // Battery-bearing = wireless-capable -> gets the receiver pacing even though the mock
        // answers instantly (the live Naga dongle ACKs getters in ~6ms yet still flickers
        // without it). Must equal the curated def's hardware-calibrated value.
        assert_eq!(d.stream_wait_us, naga.stream_wait_us);
        // Capture-only knowledge is NOT synthesized — it stays curated config.
        assert!(d.command("set_scroll_stage").is_none());
        assert!(d.side_plates.is_none());
        // No firmware game mode on a matrix mouse: it never answers the legacy class-0x03 getter,
        // so the probe grows neither the getter nor its setter (no fake Win-key kill on a mouse).
        assert!(d.command("game_mode").is_none());
        assert!(d.command("set_game_mode").is_none());
    }

    #[test]
    fn synthesizes_legacy_keyboard_matching_the_curated_blackwidow_def() {
        use crate::registry::Capability;
        let s = synthesize(&mock_legacy_keyboard(), &ctx(0x0221, "")).unwrap();
        let d = &s.def;
        let bw: DeviceDef =
            toml::from_str(include_str!("../devices/razer-blackwidow-chroma-v2.toml")).unwrap();
        assert_eq!(d.transaction_id, bw.transaction_id, "legacy default tx 0xFF");
        let (l, bl) = (d.lighting.as_ref().unwrap(), bw.lighting.as_ref().unwrap());
        assert_eq!(l.protocol, Protocol::Legacy);
        assert_eq!(l.effects, bl.effects);
        assert_eq!(l.effect, bl.effect, "split-brain 0x3F lighting tx");
        assert_eq!(l.custom_frame, bl.custom_frame);
        assert_eq!(l.brightness, bl.brightness, "legacy getter proves the paired setter");
        let br = d.command("brightness").expect("legacy brightness getter was probed");
        assert_eq!((br.class, br.id, br.size, &br.args[..]),
            (0x03, 0x83, 0x03, &[0x01u8, 0x05][..]));
        assert!(d.supports(Capability::Brightness));
        assert!(d.supports(Capability::SetBrightness));
        // legacy lighting_state resolves to the class-0x03 getter (no matrix on this board)
        let st = d.command("lighting_state").unwrap();
        assert_eq!((st.class, st.id), (0x03, 0x88));
        // FIRMWARE GAME MODE — the board answered the 0x03/0x80 getter, so the synthesized def gains
        // the getter (with its baked [varstore, GAME_LED] args) AND its paired setter, and supports
        // BOTH new capabilities (the Win-key-kill surface a legacy keyboard exposes, a mouse can't).
        let gm = d.command("game_mode").unwrap();
        assert_eq!(
            (gm.class, gm.id, gm.size, &gm.args[..]),
            (0x03, 0x80, 0x03, &[0x00u8, 0x08][..])
        );
        let sgm = d.command("set_game_mode").unwrap();
        assert_eq!((sgm.class, sgm.id, sgm.size), (0x03, 0x00, 0x03));
        assert!(d.supports(Capability::GameMode));
        assert!(d.supports(Capability::SetGameMode));
        // no product string -> honest placeholder name
        assert_eq!(d.name, "Razer device 0221 (auto)");
        // nothing mouse-shaped leaked in
        assert!(d.command("dpi").is_none());
        assert!(d.command("battery_level").is_none());
    }

    #[test]
    fn matrix_without_brightness_getter_gets_no_brightness_write() {
        // The exact review scenario: a matrix board whose lighting_state getter (0x0F/0x82)
        // answers — so the dialect is Matrix and there IS a lighting block — but whose brightness
        // getter (0x0F/0x84) does NOT. The brightness getter gates the top-level `set_brightness`
        // command AND (now) the block's brightness write, so an unproven getter must leave BOTH
        // absent, and `supports(SetBrightness)` must read false. Emitting the block's brightness
        // on era-inference alone (the old behaviour) put unproven bytes behind that capability.
        use crate::registry::Capability;
        let mock = MockDevice::new(&[(0x00, 0x81), (0x0F, 0x82)]);
        let s = synthesize(&mock, &ctx(0x1234, "Razer matrix (no brightness getter)")).unwrap();
        let d = &s.def;
        let l = d.lighting.as_ref().expect("lighting_state answered -> a matrix block");
        assert_eq!(l.protocol, Protocol::Matrix);
        assert!(d.command("set_brightness").is_none(), "unproven getter -> no setter");
        assert!(l.brightness.is_none(), "unproven getter -> no block brightness write");
        assert!(
            !d.supports(Capability::SetBrightness),
            "no brightness write path anywhere -> supports(SetBrightness) is false"
        );
    }

    #[test]
    fn matrix_dialect_does_not_treat_a_legacy_brightness_reply_as_matrix_evidence() {
        use crate::registry::Capability;

        let mock = MockDevice::new(&[(0x00, 0x81), (0x0F, 0x82), (0x03, 0x83)]);
        let s = synthesize(&mock, &ctx(0x1234, "Razer mixed probe replies")).unwrap();
        let d = &s.def;
        let l = d.lighting.as_ref().expect("matrix lighting_state selects the matrix dialect");
        assert_eq!(l.protocol, Protocol::Matrix);
        let getter = d.command("brightness").expect("the answered legacy getter remains readable");
        assert_eq!(
            (getter.class, getter.id, &getter.args[..]),
            (0x03, 0x83, &[0x01u8, 0x05][..])
        );
        assert!(d.command("set_brightness").is_none());
        assert!(l.brightness.is_none(), "legacy evidence must not authorize a matrix write");
        assert!(!d.supports(Capability::SetBrightness));
    }

    #[test]
    fn mute_pipe_synthesizes_nothing() {
        let mock = MockDevice::new(&[]); // answers UNSUPPORTED to everything
        assert!(synthesize(&mock, &ctx(0x9999, "x")).is_none());
    }

    #[test]
    fn emitted_toml_round_trips_to_the_same_def() {
        for (mock, pid, product) in [
            (mock_matrix_mouse(), 0x00A8u16, "Razer Naga V2 Pro"),
            (mock_legacy_keyboard(), 0x0221, ""),
        ] {
            let s = synthesize(&mock, &ctx(pid, product)).unwrap();
            let text = emit_toml(&s);
            let mut parsed: DeviceDef = toml::from_str(&text)
                .unwrap_or_else(|e| panic!("emitted TOML must parse: {e}\n---\n{text}"));
            // `origin` is a LOAD fact, never file content (serde skip) — the synth stamps Auto,
            // a bare parse defaults Builtin. Reconcile it before the equality: this test pins
            // FILE-content losslessness, and origin is precisely the field the file doesn't carry.
            parsed.origin = s.def.origin.clone();
            assert_eq!(parsed, s.def, "emit → parse must be lossless");
        }
    }

    #[test]
    fn toml_escape_neutralizes_toml_metacharacters() {
        // quote and backslash get their TOML escapes (they round-trip losslessly)…
        assert_eq!(toml_escape("a\"b"), "a\\\"b");
        assert_eq!(toml_escape("a\\b"), "a\\\\b");
        // …control bytes become a space (a name carrying them is garbage — keep the file readable).
        assert_eq!(toml_escape("a\nb"), "a b");
        assert_eq!(toml_escape("a\tb"), "a b");
        assert_eq!(toml_escape("a\u{7F}b"), "a b");
        // the escaped body must actually parse as a TOML basic string.
        let v: toml::Value = format!("k = \"{}\"", toml_escape("x\"y\\z\nw")).parse().unwrap();
        assert_eq!(v["k"].as_str().unwrap(), "x\"y\\z w");
    }

    #[test]
    fn emitted_toml_survives_a_hostile_product_string() {
        // A device is free to report a name carrying quotes, a backslash, and raw control bytes.
        // Interpolated raw, that name emits INVALID TOML — Registry::load then silently skips the
        // file while adopt_unknown refuses to clobber it, leaving the device permanently
        // un-adopted. The emitted file must PARSE, and the parsed def must equal the synthesized
        // one: the name's control byte is space-replaced in BOTH (the file is the source of truth,
        // and synthesize already mirrors what a reload of the file yields).
        let s = synthesize(
            &mock_matrix_mouse(),
            &ctx(0x00A8, "Weird \"Product\" \\ v2\nrev"),
        )
        .unwrap();
        assert_eq!(s.def.name, "Weird \"Product\" \\ v2 rev", "control byte → space, quotes/\\ kept");
        let text = emit_toml(&s);
        let mut parsed: DeviceDef = toml::from_str(&text)
            .unwrap_or_else(|e| panic!("hostile product must still emit valid TOML: {e}\n---\n{text}"));
        // origin is serde-skipped (a load fact) — reconcile it; the file-content is what's lossless.
        parsed.origin = s.def.origin.clone();
        assert_eq!(parsed, s.def, "emit → parse must be lossless even for a hostile name");
        // The `name = "…"` line must be whole — a raw newline in the value would split it, so a
        // found line that stops before its closing quote is the bug this fix prevents.
        let name_line = text
            .lines()
            .find(|l| l.starts_with("name = "))
            .expect("emitted file has a name line");
        assert!(name_line.ends_with('"'), "name value split by a raw newline: {name_line:?}");
    }

    #[test]
    fn stream_wait_tracks_link_and_wireless_capability() {
        assert_eq!(stream_wait_for(1, false, None), 0, "wired-class round-trip, no battery");
        assert_eq!(stream_wait_for(8, false, None), 0);
        assert_eq!(stream_wait_for(15, false, None), WIRELESS_STREAM_WAIT_US, "slow link alone");
        assert_eq!(stream_wait_for(32, false, None), WIRELESS_STREAM_WAIT_US);
        // battery-bearing board on a FAST link still gets the pacing (the live Naga case)
        assert_eq!(stream_wait_for(1, true, None), WIRELESS_STREAM_WAIT_US);
        // A known keyboard PID's own wait replaces the battery guess; a slow link still wins.
        assert_eq!(stream_wait_for(1, true, Some(600)), 0, "a wired PID with a battery");
        assert_eq!(stream_wait_for(1, true, Some(4900)), 4900, "a wireless keyboard PID");
        assert_eq!(stream_wait_for(40, true, Some(4900)), WIRELESS_STREAM_WAIT_US);
        assert_eq!(stream_wait_for(40, true, Some(59_900)), 59_900, "a Viper receiver outwaits the measured link");
        assert_eq!(stream_wait_for(1, true, Some(400_000)), 250_000, "capped where a definition may ask");
    }

    #[test]
    fn synthesized_commands_satisfy_the_capability_map() {
        // Every capability the mock mouse's getter space implies must resolve through the
        // SAME registry-driven gate the GUI/CLI use — synthesis feeds that gate, so the
        // names must line up exactly (a typo here would silently grey-out real features).
        use crate::registry::Capability;
        // A HyperPolling-capable mouse (answers 0x00/0xC0, unlike the Naga dongle).
        let mouse = MockDevice::new(&[
            (0x00, 0x81), (0x00, 0x82), (0x00, 0x84), (0x00, 0x85), (0x00, 0xC0),
            (0x04, 0x85), (0x04, 0x83), (0x04, 0x86),
            (0x07, 0x80), (0x07, 0x84),
            (0x06, 0x8E), (0x06, 0x80), (0x06, 0x8D),
            (0x0F, 0x84), (0x0F, 0x82),
        ]);
        let s = synthesize(&mouse, &ctx(0x00B3, "n")).unwrap();
        for cap in [
            Capability::Dpi, Capability::SetDpi, Capability::DpiStages,
            Capability::SetDpiStages, Capability::Polling, Capability::SetPolling,
            Capability::Polling2, Capability::SetPolling2, Capability::Brightness,
            Capability::SetBrightness, Capability::Battery, Capability::Storage,
            Capability::Lighting,
        ] {
            assert!(s.def.supports(cap), "synthesized def must support {cap:?}");
        }
        // and the one capability synthesis can't discover stays absent
        assert!(!s.def.supports(Capability::SetScrollStage));
    }

    #[test]
    fn proven_commands_are_exactly_the_answered_catalog_result() {
        // `proven_commands` is a `Proven<Vec<String>>` minted INSIDE `synthesize` — the only place
        // holding a probe answer. `Proven::mint` is PRIVATE to the synth module, so no downstream
        // code can forge one (there is no public constructor; try to write `Proven::mint(vec![])`
        // from a test in another crate and it won't compile). That privacy is the compile-time
        // honesty property; here we assert the mint PATH produces the right set.
        let s = synthesize(&mock_matrix_mouse(), &ctx(0x00A8, "n")).unwrap();
        let proven = s.proven_commands.get();
        // (a) it carries the getters the mock answered SUCCESS for, plus the setters they unlock…
        for name in ["dpi", "set_dpi", "battery_level", "brightness", "set_brightness", "lighting_state"] {
            assert!(proven.iter().any(|c| c == name), "proven_commands missing answered '{name}'");
        }
        // …and NOT the catalog names the mock never answered (legacy-only class-0x03 lighting).
        {
            let name = "lighting_caps";
            assert!(!proven.iter().any(|c| c == name), "proven_commands has unanswered '{name}'");
        }
        // (b) the mint path: proven_commands is EXACTLY the def's command map keys (the def is the
        // data, this is the evidence of how it was built — same set, two representations).
        use std::collections::BTreeSet;
        let keys: BTreeSet<&str> = s.def.commands.keys().map(String::as_str).collect();
        let proven_set: BTreeSet<&str> = proven.iter().map(String::as_str).collect();
        assert_eq!(proven_set, keys, "proven_commands must equal def.commands keys");
    }

    /// A matrix-era keyboard (no DPI) shaped like the `BlackWidow` V3 gets the bytes openrazer and
    /// OpenRGB send those boards, not the Naga's logo-region values. A board that answers at any
    /// tx runs at the atlas's (0x3F for the V3).
    #[test]
    fn matrix_keyboard_targets_the_whole_board_not_the_logo() {
        let kbd = MockDevice::new(&[
            (0x00, 0x81), (0x00, 0x82), (0x00, 0x84), (0x0F, 0x84), (0x0F, 0x82),
        ]);
        let s = synthesize(&kbd, &ctx(0x024E, "Razer BlackWidow V3")).unwrap();
        let d = &s.def;
        assert_eq!(d.transaction_id, 0x3F, "the atlas's lighting tx, tried first");
        let l = d.lighting.as_ref().unwrap();
        assert_eq!(l.protocol, Protocol::Matrix);
        assert_eq!((l.rows, l.cols, l.varstore, l.led_id), (6, 22, 0x00, 0x05));
        assert_eq!(l.effect.args, [0x00, 0x05], "effects on the backlight LED");
        assert_eq!(l.framing, crate::lighting::Framing::Fixed);
        assert_eq!(l.custom_frame.as_ref().unwrap().args, [0x00, 0x00]);
        let display = l.custom_display_report();
        assert_eq!((display.args, display.size), (vec![0x00, 0x00, 0x08], Some(0x0C)));
        assert_eq!(l.effects["spectrum"], 0x03);
        assert_eq!(l.effects["wave"], 0x04);
        assert_eq!(l.brightness.as_ref().unwrap().args, [0x00, 0x05], "write the backlight");
        let get = d.command("brightness").unwrap();
        assert_eq!((get.class, get.id, &get.args[..]), (0x0F, 0x84, &[0x00u8, 0x05][..]), "read the backlight");
        assert!(d.command("set_brightness").is_none(), "the top-level setter writes the logo region");
        assert!(d.supports(crate::registry::Capability::SetBrightness));
        let text = emit_toml(&s);
        assert!(text.contains("keyboard atlas: OpenRGB, SignalRGB, openrazer agree independently"), "{text}");
        assert_eq!(d.stream_wait_us, 0, "openrazer's wired V3 PID needs no pacing");
        assert!(text.contains("lighting tx 0x3F"), "{text}");
    }

    /// The V3 failure as reported: lighting reads at 0x1F go unanswered. Retrying the cohorts finds
    /// the board at 0x3F; without a PID the atlas knows, the retry alone still finds it.
    #[test]
    fn a_keyboard_that_reads_lighting_only_at_0x3f_is_found() {
        use crate::transport::firmware::{control, Behaviour, Board};
        for pid in [0x024E, 0x7E57] {
            let board = std::sync::Arc::new(Board::new(pid, Behaviour::extended(&[0x3F], 6, 22)));
            let s = synthesize(&*control(&board), &SynthCtx { keyboard: true, ..ctx(pid, "kbd") }).expect("adopted");
            assert_eq!(s.def.transaction_id, 0x3F, "{pid:04x}");
            assert!(s.def.lighting.as_ref().is_some_and(|l| l.brightness.is_some()), "{pid:04x}");
            assert_eq!(s.def.command("lighting_state").map(|c| (c.class, c.id)), Some((0x0F, 0x82)));
        }
    }

    /// A DPI-less matrix device whose backlight getter refuses (a dock, mat or stand) is not a
    /// keyboard: it keeps the logo-region effects and brightness setter it had before.
    #[test]
    fn dpi_less_matrix_device_without_a_backlight_keeps_the_logo_region() {
        let dock = MockDevice::new(&[(0x00, 0x81), (0x00, 0x82), (0x0F, 0x84), (0x0F, 0x82)])
            .refusing_args(0x0F, 0x84, [0x00, 0x05]);
        let d = synthesize(&dock, &ctx(0x007E, "Razer Mouse Dock")).unwrap().def;
        let l = d.lighting.as_ref().unwrap();
        assert_eq!((l.protocol, l.led_id), (Protocol::Matrix, 0x04));
        assert_eq!(l.effect.args, [0x00, 0x04]);
        assert_eq!((l.effects["wave"], l.effects["spectrum"]), (0x03, 0x04));
        assert_eq!(d.command("brightness").unwrap().args, [0x00, 0x04]);
        assert_eq!(l.brightness.as_ref().unwrap().args, [0x00, 0x04]);
        assert!(d.command("set_brightness").is_some(), "the logo setter is this device's brightness");
    }

    /// The brightness write a synthesized keyboard actually takes, through the same entry point
    /// the slider and `neuron brightness` use: backlight region 0x05, NOSTORE, read back there.
    #[test]
    fn keyboard_brightness_writes_and_verifies_the_backlight() {
        use crate::transport::mock::MockDevice as Phantom;
        let kbd = MockDevice::new(&[(0x00, 0x81), (0x00, 0x84), (0x0F, 0x84), (0x0F, 0x82)]);
        let def = synthesize(&kbd, &ctx(0x024E, "Razer BlackWidow V3")).unwrap().def;
        let phantom = std::sync::Arc::new(
            Phantom::razer(0x024E, "Razer BlackWidow V3")
                .answering(0x0F, 0x04, &[])
                .answering(0x0F, 0x84, &[0x00, 0x05, 127]),
        );
        let dev = crate::device::Device::with_transport(def, 0x024E, Box::new(phantom.handle()));
        crate::capability::set_brightness(&dev, 50, crate::capability::Store::Persist).unwrap();
        let sent: Vec<_> = phantom.log().iter().map(|r| (r[7], r[8], r[9], r[10])).collect();
        assert_eq!(sent, [(0x0F, 0x04, 0x00, 0x05), (0x0F, 0x84, 0x00, 0x05)], "{sent:02x?}");
        assert_eq!(phantom.log()[0][11], 127, "level byte");
    }

    /// A keyboard whose only matrix evidence is the backlight-region brightness read (no logo
    /// zone, no state getter) is still classed matrix, not left without lighting.
    #[test]
    fn backlight_brightness_alone_proves_a_matrix_keyboard() {
        let kbd = MockDevice::new(&[(0x00, 0x81), (0x00, 0x84), (0x0F, 0x84)])
            .refusing_args(0x0F, 0x84, [0x00, 0x04]);
        let s = synthesize(&kbd, &ctx(0x0293, "Razer BlackWidow V4 X")).unwrap();
        let l = s.def.lighting.as_ref().expect("backlight read proves matrix lighting");
        assert_eq!((l.protocol, l.led_id), (Protocol::Matrix, 0x05));
        assert!(l.brightness.is_some());
        assert_eq!(s.def.transaction_id, 0x1F, "OpenRGB's V4 X tx is tried first");
    }

    #[test]
    fn a_keyboard_whose_lighting_never_answers_is_flagged_and_a_lit_one_is_not() {
        let silent = MockDevice::new(&[(0x00, 0x81)]);
        let s = synthesize(&silent, &ctx(0x0293, "Razer BlackWidow V4 X")).unwrap();
        assert!(s.def.lighting.is_none());
        assert!(lighting_went_unanswered(&s.def));
        assert!(s.provenance.iter().any(|l| l.contains("no lighting read answered")), "{:?}", s.provenance);
        let lit = MockDevice::new(&[(0x00, 0x81), (0x00, 0x84), (0x0F, 0x84)]).refusing_args(0x0F, 0x84, [0x00, 0x04]);
        let s = synthesize(&lit, &ctx(0x0293, "Razer BlackWidow V4 X")).unwrap();
        assert!(!lighting_went_unanswered(&s.def));
        let unknown = synthesize(&MockDevice::new(&[(0x00, 0x81)]), &ctx(0x1234, "Razer thing")).unwrap();
        assert!(!lighting_went_unanswered(&unknown.def), "no atlas entry, nothing to expect");
    }

    /// A mouse never takes the keyboard backlight probe.
    #[test]
    fn mice_skip_the_keyboard_backlight_probe() {
        let mouse = MockDevice::new(&[(0x00, 0x81), (0x04, 0x85), (0x0F, 0x84)])
            .refusing_args(0x0F, 0x84, [0x00, 0x04]);
        let s = synthesize(&mouse, &ctx(0x00FF, "mouse")).unwrap();
        assert!(s.def.lighting.is_none(), "only the logo read counts as mouse lighting evidence");
    }

    #[test]
    fn unprobed_def_header_claims_neither_answers_nor_a_measurement() {
        let def: DeviceDef = toml::from_str(
            "name = \"Razer Seiren V3 Mini\"\n\
             codename = \"auto-056a\"\n\
             dialect = \"razer-audio\"\n\
             vendor_id = 0x1532\n\
             transaction_id = 0x1F\n\
             [[modes]]\nname = \"default\"\nproduct_id = 0x056A\n\
             [control_interface]\nusage_page = 0x000C\nusage = 0x0001\nfeature_report_len = 64\n\
             [commands]\n",
        )
        .unwrap();
        let s = Synthesis::from_probe(
            def, Vec::new(), Heuristic(0x1F), None, Heuristic(0), String::new(), None,
        );
        let text = emit_toml(&s);
        assert!(!text.contains("every getter below answered"), "{text}");
        assert!(!text.contains("Measured"), "{text}");
        assert!(text.contains("stream_wait_us = 0 (not measured)"), "{text}");
        let back: DeviceDef = toml::from_str(&text).expect("emitted file parses");
        assert!(back.commands.is_empty());
    }

    #[test]
    fn probed_def_header_keeps_its_measurement() {
        let s = synthesize(&mock_legacy_keyboard(), &ctx(0x0221, "")).unwrap();
        let text = emit_toml(&s);
        assert!(text.contains("every getter below answered on the real hardware"));
        assert!(text.contains("# Measured command round-trip: ~"));
        assert!(text.contains(&format!("{VERSION_MARK}{SYNTH_VERSION}")));
    }

    fn restamp_version(text: &str, version: Option<u32>) -> String {
        let stripped: String = text
            .lines()
            .filter(|l| !l.starts_with(DIGEST_MARK) && (version.is_some() || !l.starts_with(VERSION_MARK)))
            .map(|l| {
                if let Some(v) = version {
                    if l.starts_with(VERSION_MARK) {
                        return format!("{VERSION_MARK}{v}\n");
                    }
                }
                format!("{l}\n")
            })
            .collect();
        match version {
            Some(_) => with_digest(&stripped),
            None => stripped,
        }
    }

    /// A version-1 keyboard file: the old synthesis aimed every lighting write and the brightness
    /// read at the Naga logo region and kept the top-level setter. No version line or digest.
    fn v1_keyboard_file() -> String {
        let kbd = MockDevice::new(&[(0x00, 0x81), (0x00, 0x84), (0x0F, 0x84), (0x0F, 0x82)]);
        let mut s = synthesize(&kbd, &ctx(0x024E, "Razer BlackWidow V3")).unwrap();
        s.def.transaction_id = 0x1F;
        s.provenance.clear();
        let l = s.def.lighting.as_mut().unwrap();
        *l = matrix_lighting(6, 22, 0x04, true);
        s.def.commands.get_mut("brightness").unwrap().args = vec![0x00, 0x04];
        s.def.commands.insert("set_brightness".into(), cmd(0x0F, 0x04, 0x03, &[]));
        restamp_version(&emit_toml(&s), None)
    }

    /// A version-2 keyboard file: matrix lighting on LED 0x00, compact framing, at tx 0x1F.
    fn v2_keyboard_file() -> String {
        let v1 = v1_keyboard_file();
        let mut def: DeviceDef = toml::from_str(&v1).unwrap();
        let l = def.lighting.as_mut().unwrap();
        l.led_id = 0x00;
        l.effect.args = vec![0x00, 0x00];
        l.custom_frame.as_mut().unwrap().args = vec![0x00, 0x00];
        l.brightness.as_mut().unwrap().args = vec![0x00, 0x05];
        def.commands.remove("set_brightness");
        def.commands.get_mut("brightness").unwrap().args = vec![0x00, 0x05];
        let s = Synthesis::from_probe(def.clone(), def.commands.keys().cloned().collect(), Heuristic(0x1F), None, Heuristic(0), String::new(), None);
        restamp_version(&emit_toml(&s), Some(2))
    }

    /// Version 3 rebuilds version-2 keyboard files and keyboard files with no lighting at all
    /// (a board whose lighting reads went unanswered at 0x1F), never mice.
    #[test]
    fn version_two_and_unlit_keyboard_files_are_rebuilt() {
        let dir = std::env::temp_dir().join(format!("neuron-stale3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("razer-024e.toml");
        let v2 = v2_keyboard_file();
        assert_eq!(synth_version(&v2), 2);
        assert!(is_stale_auto_def(&path, &v2, &toml::from_str(&v2).unwrap()), "a v2 keyboard");
        let mut unlit: DeviceDef = toml::from_str(&v2).unwrap();
        unlit.lighting = None;
        assert!(is_stale_auto_def(&path, &v2, &unlit), "a keyboard that got no lighting");
        let mut mouse = unlit.clone();
        mouse.commands.insert("dpi".into(), cmd(0x04, 0x85, 0x07, &[]));
        assert!(!is_stale_auto_def(&path, &v2, &mouse), "mice keep their files");
        std::fs::write(&path, &v2).unwrap();
        assert_eq!(retire_stale_auto_def(&path).unwrap(), Some(dir.join("razer-024e.toml.v2.bak")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn synth_version_reads_the_mark_and_defaults_to_one() {
        assert_eq!(synth_version(&v1_keyboard_file()), 1);
        assert_eq!(synth_version(&format!("# a\n{VERSION_MARK}{SYNTH_VERSION}\nname = \"x\"\n")), SYNTH_VERSION);
        assert_eq!(synth_version(&format!("{VERSION_MARK}junk\n")), 1);
    }

    /// Only an unversioned 6x22 matrix file on LED 0x04 is stale; versioned, lighting-edited and
    /// mouse-shaped files are not, and judging staleness writes nothing.
    #[test]
    fn stale_auto_defs_are_recognised_without_touching_them() {
        let dir = std::env::temp_dir().join(format!("neuron-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("razer-024e.toml");
        let old = v1_keyboard_file();
        std::fs::write(&path, &old).unwrap();
        let old_def: DeviceDef = toml::from_str(&old).unwrap();
        assert!(is_stale_auto_def(&path, &old, &old_def));
        assert!(path.exists(), "judging staleness writes nothing");

        let kbd = MockDevice::new(&[(0x00, 0x81), (0x00, 0x84), (0x0F, 0x84), (0x0F, 0x82)]);
        let fresh = emit_toml(&synthesize(&kbd, &ctx(0x024E, "Razer BlackWidow V3")).unwrap());
        assert!(!is_stale_auto_def(&path, &fresh, &toml::from_str(&fresh).unwrap()), "versioned");
        let mut edited = old_def.clone();
        edited.lighting.as_mut().unwrap().led_id = 0x05;
        assert!(!is_stale_auto_def(&path, &old, &edited), "lighting edited by hand");
        let mouse = emit_toml(&synthesize(&mock_matrix_mouse(), &ctx(0x00A8, "Razer Naga V2 Pro")).unwrap());
        let mouse_v1 = restamp_version(&mouse, None);
        assert!(!is_stale_auto_def(&path, &mouse_v1, &toml::from_str(&mouse_v1).unwrap()), "the atlas agrees with the Naga's file");
        let mut basilisk: DeviceDef = toml::from_str(&mouse_v1).unwrap();
        basilisk.modes[0].product_id = 0x0099;
        assert!(is_stale_auto_def(&path, &mouse_v1, &basilisk), "an old 1x2 Basilisk V3 file rebuilds as 1x11");
        basilisk.lighting.as_mut().unwrap().cols = 5;
        assert!(!is_stale_auto_def(&path, &mouse_v1, &basilisk), "a grid edited by hand is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mouse whose logo-region read goes unanswered takes the LED the mouse atlas drives it at
    /// (Basilisk V3 X HyperSpeed: OpenRGB's 0x00); one that answers there keeps 0x04.
    #[test]
    fn a_mouse_without_a_logo_region_takes_the_atlas_led() {
        let lit = |def: &DeviceDef| {
            let l = def.lighting.as_ref().expect("matrix lighting");
            (l.led_id, l.effect.args[1], l.brightness.as_ref().map(|b| b.args[1]))
        };
        let naga = synthesize(&mock_matrix_mouse(), &ctx(0x00A8, "Razer Naga V2 Pro")).unwrap();
        assert_eq!(lit(&naga.def), (0x04, 0x04, Some(0x04)), "the logo read answered: unchanged");

        let v3x = mock_matrix_mouse().refusing_args(0x0F, 0x84, [0x00, 0x04]);
        let found = synthesize(&v3x, &ctx(0x00B9, "Razer Basilisk V3 X HyperSpeed")).unwrap();
        assert_eq!(lit(&found.def), (0x00, 0x00, Some(0x00)), "asked at the atlas LED, which answered");
        assert!(!found.def.commands.contains_key("set_brightness"), "no top-level write to region 0x04");
        assert_eq!(found.def.command("brightness").map(|c| c.args.clone()), Some(vec![0x00, 0x00]));

        let mute = mock_matrix_mouse().refusing_args(0x0F, 0x84, [0x00, 0x04]).refusing_args(0x0F, 0x84, [0x00, 0x00]);
        let mut old = synthesize(&mute, &ctx(0x00B9, "Razer Basilisk V3 X HyperSpeed")).unwrap();
        assert_eq!(lit(&old.def), (0x00, 0x00, None), "the atlas LED, with no unproven brightness write");

        // A version-5 file of the unanswered kind is rebuilt; the Naga's is not.
        let path = std::env::temp_dir().join("neuron-led-retire-none.toml");
        let l = old.def.lighting.as_mut().unwrap();
        l.led_id = 0x04;
        l.effect.args = vec![0x00, 0x04];
        let v5 = |s: &Synthesis| restamp_version(&emit_toml(s), Some(5));
        assert!(is_stale_auto_def(&path, &v5(&old), &old.def));
        assert!(!is_stale_auto_def(&path, &v5(&naga), &naga.def));
    }

    #[test]
    fn timed_exec_skips_stale_success_and_rejects_wrong_brightness_echo() {
        // Simulated stale feature buffer: first get_feature returns 0x0F/0x84 [00, 04] Success,
        // subsequent get_feature after set_feature returns 0x0F/0x84 [00, 00] Unsupported.
        struct StaleSuccessPipe {
            reads: std::sync::atomic::AtomicUsize,
        }
        impl Transport for StaleSuccessPipe {
            fn set_feature(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut rep = crate::protocol::Report::command(PROBE_TX, 0x0F, 0x84, 0x03);
                if n <= 1 {
                    rep.status = 0x02; // first post-set read still sees the stale [00, 04] Success!
                    rep.args[..3].copy_from_slice(&[0x00, 0x04, 0xFF]);
                } else {
                    rep.status = 0x05; // UNSUPPORTED once firmware settles
                    rep.args[..2].copy_from_slice(&[0x00, 0x00]);
                }
                let out = rep.to_buf();
                buf[..out.len()].copy_from_slice(&out);
                Ok(out.len())
            }
        }
        assert!(
            timed_exec(&StaleSuccessPipe { reads: 0.into() }, PROBE_TX, 0x0F, 0x84, 0x03, &[0x00, 0x00], 4).is_none(),
            "stale Success carrying [00, 04] must be ignored when probing [00, 00]"
        );

        // Wrong echoed region ([00, 04] returned for [00, 00]) must NOT mark 0x00 brightness proven!
        let spoofed = mock_matrix_mouse()
            .refusing_args(0x0F, 0x84, [0x00, 0x04])
            .with_args(0x0F, 0x84, &[0x00, 0x04, 0xFF]);
        let s = synthesize(&spoofed, &ctx(0x00B9, "Razer Basilisk V3 X HyperSpeed")).unwrap();
        let l = s.def.lighting.as_ref().unwrap();
        assert!(l.brightness.is_none(), "spoofed [00, 04] echo must not authorize 0x00 brightness write");
        assert!(s.def.command("brightness").is_none());
    }

    #[test]
    fn mouse_synthesis_effects_and_multi_model_expectations_hold() {
        for (pid, name, expected_dims, expected_led, spectrum, wave) in [
            (0x0099u16, "Razer Basilisk V3", (1u8, 11u8), 0x00u8, 0x03u8, 0x04u8),
            (0x00AA, "Razer Basilisk V3 Pro", (1, 13), 0x00, 0x03, 0x04),
            (0x00AB, "Razer Basilisk V3 Pro Wireless", (1, 13), 0x00, 0x03, 0x04),
            (0x00B9, "Razer Basilisk V3 X HyperSpeed", (1, 1), 0x04, 0x04, 0x03),
            (0x00A8, "Razer Naga V2 Pro", (1, 2), 0x04, 0x04, 0x03),
            (0x007A, "Razer Viper Ultimate", (1, 1), 0x04, 0x04, 0x03),
            (0x005C, "Razer DeathAdder Elite", (1, 2), 0x04, 0x04, 0x03),
        ] {
            let s = synthesize(&mock_matrix_mouse(), &ctx(pid, name)).unwrap();
            let l = s.def.lighting.as_ref().unwrap();
            assert_eq!((l.rows, l.cols, l.led_id), (expected_dims.0, expected_dims.1, expected_led), "{name}");
            assert_eq!(l.effects.get("spectrum").copied(), Some(spectrum), "{name}");
            assert_eq!(l.effects.get("wave").copied(), Some(wave), "{name}");
        }
        // When 0x0F/0x84 [00, 04] goes unanswered, whole-device atlas mice fall back to LED 0x00
        // and aligned whole-device effect IDs (spectrum = 0x03, wave = 0x04).
        let da = synthesize(&mock_matrix_mouse().refusing_args(0x0F, 0x84, [0x00, 0x04]), &ctx(0x005C, "Razer DeathAdder Elite")).unwrap();
        let dal = da.def.lighting.as_ref().unwrap();
        assert_eq!((dal.led_id, dal.effects["spectrum"], dal.effects["wave"]), (0x00, 0x03, 0x04));
    }

    #[test]
    fn stale_auto_def_stays_loaded_and_is_only_replaced_after_probe_succeeds() {
        use crate::transport::mock::{MockBackend, MockDevice as BusDevice};
        let _serial = crate::transport::mock::test_lock().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _root = crate::authoring::test_run_root();
        let auto_file = auto_def_path_for("razer", RAZER_VID, 0x024E);
        std::fs::create_dir_all(auto_file.parent().unwrap()).unwrap();
        let stale = v2_keyboard_file();
        std::fs::write(&auto_file, &stale).unwrap();

        // 1. Offline / sleeping: Registry::load keeps the stale auto def loaded so the device never vanishes.
        let reg_offline = crate::registry::Registry::load().unwrap();
        assert!(reg_offline.find_by_pid(RAZER_VID, 0x024E).is_some(), "stale auto def remains loaded");
        assert!(reg_offline.needs_adoption(RAZER_VID, 0x024E, "razer"), "needs upgrade when awake");

        // 2. Device connected but silent/asleep: adopt_unknown refuses Silent WITHOUT deleting auto_file!
        let mut backend_silent = MockBackend::new();
        backend_silent.with(BusDevice::new(HidDeviceInfo {
            vid: RAZER_VID,
            pid: 0x024E,
            usage_page: 0x0001,
            usage: 0x0006,
            feature_len: BUF_LEN as u16,
            input_len: 0,
            output_len: 0,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_024e#7&silent&0&0000"),
            product: "Razer BlackWidow V3".into(),
        }));
        {
            let _bus = crate::transport::install_backend(std::sync::Arc::new(backend_silent));
            let res = adopt_unknown(&reg_offline).unwrap();
            assert!(res.adopted.is_empty());
            assert!(auto_file.exists(), "failed probe must keep existing auto def on disk");
            assert!(!stale_backup_path(&auto_file, 2).exists(), "no .bak created until replacement succeeds");
        }

        // 3. Device wakes and answers: probe succeeds, creates .v2.bak, atomically replaces with v8.
        let mut backend_awake = MockBackend::new();
        backend_awake.with(
            BusDevice::new(HidDeviceInfo {
                vid: RAZER_VID,
                pid: 0x024E,
                usage_page: 0x0001,
                usage: 0x0006,
                feature_len: BUF_LEN as u16,
                input_len: 0,
                output_len: 0,
                input_reports: std::collections::BTreeMap::new(),
                output_reports: std::collections::BTreeMap::new(),
                feature_reports: std::collections::BTreeMap::new(),
                path: crate::transport::DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_024e#7&awake&0&0000"),
                product: "Razer BlackWidow V3".into(),
            })
            .answering(0x00, 0x81, &[0x01, 0x00])
            .answering(0x0F, 0x84, &[0x00, 0x05, 0xFF])
            .answering(0x0F, 0x82, &[0x00, 0x01, 0x08]),
        );
        let _bus = crate::transport::install_backend(std::sync::Arc::new(backend_awake));
        let res = adopt_unknown(&reg_offline).unwrap();
        assert_eq!(res.adopted.len(), 1);
        assert_eq!(res.retired, vec![stale_backup_path(&auto_file, 2)]);
        assert_eq!(std::fs::read_to_string(stale_backup_path(&auto_file, 2)).unwrap(), stale);
        let reg_upgraded = crate::registry::Registry::load().unwrap();
        assert!(!reg_upgraded.needs_adoption(RAZER_VID, 0x024E, "razer"));
    }

    /// Adoption moves a stale file aside once, never over an existing backup, and a restored copy
    /// (backup present) is then left in place and loads as before.
    #[test]
    fn stale_auto_defs_are_set_aside_once() {
        let dir = std::env::temp_dir().join(format!("neuron-retire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("razer-024e.toml");
        let backup = dir.join("razer-024e.toml.v1.bak");
        let old = v1_keyboard_file();
        std::fs::write(&path, &old).unwrap();
        assert_eq!(retire_stale_auto_def(&path).unwrap(), Some(backup.clone()));
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old, "backup keeps the file byte for byte");

        std::fs::write(&path, &old).unwrap();
        assert_eq!(retire_stale_auto_def(&path).unwrap(), None, "a restored copy stays");
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old);

        let other = dir.join("razer-0293.toml");
        std::fs::write(&other, "not toml [").unwrap();
        assert_eq!(retire_stale_auto_def(&other).unwrap(), None, "an unparseable file is not ours to move");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Synthesis over arbitrary answer sets: the probe stays read-only, every emitted file
    /// reloads to the def it came from, and the lighting block agrees with the device class.
    mod props {
        use super::*;
        use proptest::prelude::*;

        /// Every opcode the probe can ask about, plus the parrot canary.
        const POOL: &[(u8, u8)] = &[
            (0x00, 0x82), (0x00, 0x84), (0x00, 0x85), (0x00, 0xC0),
            (0x04, 0x85), (0x04, 0x83), (0x04, 0x86),
            (0x07, 0x80), (0x07, 0x84),
            (0x06, 0x8E), (0x06, 0x80), (0x06, 0x8D),
            (0x0F, 0x84), (0x0F, 0x82),
            (0x03, 0x80), (0x03, 0x83), (0x03, 0x88), (0x03, 0x89),
            (CANARY.0, CANARY.1),
        ];

        /// Answers SUCCESS for `supports` unless the (class, id, first two args) is refused, and
        /// records every request it was sent.
        #[derive(Debug)]
        struct Fuzz {
            supports: Vec<(u8, u8)>,
            refused: Vec<(u8, u8, [u8; 2])>,
            serial: [u8; 80],
            sent: Mutex<Vec<Pending>>,
            tx: Mutex<u8>,
        }

        impl Transport for Fuzz {
            fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
                self.sent.lock().unwrap().push((buf[7], buf[8], buf[6], [buf[9], buf[10]]));
                *self.tx.lock().unwrap() = buf[2];
                Ok(())
            }
            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                let Some(&(class, id, size, head)) = self.sent.lock().unwrap().last() else {
                    anyhow::bail!("no pending command");
                };
                let mut rep = Report::command(*self.tx.lock().unwrap(), class, id, size);
                let ok = (class, id) == (0x00, 0x81)
                    || (self.supports.contains(&(class, id)) && !self.refused.contains(&(class, id, head)));
                rep.status = if ok { 0x02 } else { 0x05 };
                if (class, id) == (0x00, 0x82) {
                    rep.args = self.serial;
                } else if matches!((class, id), (0x0F, 0x84) | (0x03, 0x83)) {
                    rep.args[..2].copy_from_slice(&head);
                }
                let out = rep.to_buf();
                let n = buf.len().min(BUF_LEN);
                buf[..n].copy_from_slice(&out[..n]);
                Ok(n)
            }
        }

        fn device() -> impl Strategy<Value = Fuzz> {
            (
                proptest::sample::subsequence(POOL, 0..=POOL.len()),
                any::<bool>(),
                any::<bool>(),
                proptest::collection::vec(any::<u8>(), 80),
            )
                .prop_map(|(supports, refuse_logo, refuse_backlight, serial)| {
                    let mut refused = Vec::new();
                    if refuse_logo {
                        refused.push((0x0F, 0x84, [0x00, 0x04]));
                    }
                    if refuse_backlight {
                        refused.push((0x0F, 0x84, [0x00, 0x05]));
                    }
                    Fuzz {
                        supports,
                        refused,
                        serial: serial.try_into().unwrap(),
                        sent: Mutex::new(Vec::new()),
                        tx: Mutex::new(PROBE_TX),
                    }
                })
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

            #[test]
            fn synthesis_holds_its_invariants(
                dev in device(),
                product in proptest::collection::vec(any::<char>(), 0..40),
                pid in any::<u16>(),
            ) {
                let product: String = product.into_iter().collect();
                let s = synthesize(&dev, &ctx(pid, &product));
                let sent = dev.sent.lock().unwrap().clone();
                for &(class, id, ..) in &sent {
                    prop_assert!(id >= 0x80, "probe sent a setter-shaped command {class:02X}/{id:02X}");
                }
                let Some(s) = s else {
                    return Ok(());
                };
                prop_assert!(!dev.supports.contains(&(CANARY.0, CANARY.1)), "a parrot was adopted");

                let text = emit_toml(&s);
                prop_assert_eq!(text.matches(VERSION_MARK).count(), 1);
                let mut back: DeviceDef = toml::from_str(&text)
                    .map_err(|e| TestCaseError::fail(format!("{e}\n{text}")))?;
                back.origin = s.def.origin.clone();
                prop_assert_eq!(&back, &s.def);
                prop_assert!(!is_stale_auto_def(Path::new("unwritten.toml"), &text, &back));
                // What discovery writes must load: the load-time bound is derived from the same
                // knowledge synthesis uses, so a device nobody has tested is never refused.
                prop_assert_eq!(crate::defcheck::check(&back), Ok(()));

                let d = &s.def;
                for (set, get) in [
                    ("set_polling", "polling_rate"), ("set_polling2", "polling2"),
                    ("set_dpi", "dpi"), ("set_dpi_stages", "dpi_stages"),
                    ("set_brightness", "brightness"), ("set_game_mode", "game_mode"),
                ] {
                    prop_assert!(!d.commands.contains_key(set) || d.commands.contains_key(get), "{set} without {get}");
                }
                let mouse = d.commands.contains_key("dpi");
                let atlas = crate::atlas::lookup(RAZER_VID, pid);
                let atlas_leds = atlas.map(|k| k.led().candidates()).filter(|l| !l.is_empty()).unwrap_or_else(|| vec![0x05]);
                let atlas_dims = atlas.and_then(|k| k.dims().preferred()).filter(|&(r, c)| r > 0 && c > 0);
                if let Some(l) = &d.lighting {
                    if let Some(b) = &l.brightness {
                        let get = d.command("brightness");
                        prop_assert!(get.is_some_and(|g| g.class == b.class), "brightness write without its getter");
                    }
                    let keyboard = l.framing == crate::lighting::Framing::Fixed;
                    prop_assert!(!(keyboard && mouse), "a mouse took the keyboard block");
                    if l.protocol == Protocol::Matrix {
                        if let (Some(b), Some(get)) = (&l.brightness, d.command("brightness")) {
                            prop_assert_eq!(&b.args, &get.args, "brightness writes one region and reads another");
                        }
                        prop_assert_eq!(&l.effect.args, &vec![0x00, l.led_id]);
                        if keyboard {
                            prop_assert!(!d.commands.contains_key("set_brightness"), "keyboard kept the logo setter");
                            prop_assert!(atlas_leds.contains(&l.led_id), "led {:02X} is no source's", l.led_id);
                            prop_assert_eq!(l.display_args.as_deref(), Some(&[0x00u8, 0x00, 0x08][..]));
                            prop_assert_eq!(&l.custom_frame.as_ref().unwrap().args, &vec![0x00, 0x00]);
                            prop_assert_eq!((l.rows, l.cols), atlas_dims.unwrap_or((6, 22)));
                            if let Some(st) = d.command("lighting_state") {
                                prop_assert_eq!((st.class, st.id), (0x0F, 0x82), "landing check in another dialect");
                            }
                        } else {
                            let mouse_atlas = crate::atlas::lookup_mouse(RAZER_VID, pid).filter(|_| atlas.is_none());
                            let mouse_dims = mouse_atlas
                                .and_then(|m| m.dims().preferred())
                                .filter(|&(r, c)| r > 0 && c > 0);
                            let expected_dims = if mouse { mouse_dims.unwrap_or((1, 2)) } else { (6, 22) };
                            prop_assert_eq!((l.rows, l.cols), expected_dims);
                            if mouse && !d.commands.contains_key("set_brightness") {
                                let atlas_leds = mouse_atlas.map(|m| m.led().candidates()).unwrap_or_default();
                                prop_assert!(atlas_leds.contains(&l.led_id) || l.led_id == 0x04);
                            } else if mouse
                                && u16::from(expected_dims.0) * u16::from(expected_dims.1) > 2
                                && mouse_atlas.and_then(|m| m.led().preferred()) == Some(0x00)
                            {
                                prop_assert_eq!(l.led_id, 0x00);
                            } else if !mouse && !d.commands.contains_key("set_brightness") {
                                if l.brightness.is_some() {
                                    prop_assert!(matches!(l.led_id, 0x00 | 0x05));
                                } else {
                                    prop_assert_eq!(l.led_id, 0x04);
                                }
                            } else {
                                prop_assert_eq!(l.led_id, 0x04);
                            }
                        }
                    }
                }
                if mouse {
                    prop_assert!(!sent.iter().any(|p| (p.0, p.1, p.3) == (0x0F, 0x84, [0x00, 0x05])), "mouse probed the keyboard backlight");
                }
            }
        }
    }
}

#[cfg(test)]
mod learned_file_names {
    use super::*;

    #[test]
    fn two_makers_via_boards_on_one_pid_get_their_own_files() {
        let a = auto_def_path_for("via", 0xFEED, 0x0001);
        let b = auto_def_path_for("via", 0x3434, 0x0001);
        assert_ne!(a, b);
        assert!(a.ends_with("via-feed-0001.toml"), "{}", a.display());
        assert_eq!(auto_def_path_for("razer", 0x1532, 0x024E), auto_def_path("razer", 0x024E));
    }
}
