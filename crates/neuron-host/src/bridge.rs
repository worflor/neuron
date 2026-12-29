// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The neuron-core bridge — real hardware becomes kernel surfaces.
//!
//! This is where the R&D stops being abstract: the registry's device TOMLs map
//! to [`SurfaceInfo`]s, and each device gets ONE [`Writer`] whose sink speaks
//! the proven HID write recipe (the exact inner step of `Lights::animate`:
//! changed rows → `row_report` → `send_lighting_fast` → latch). Everything
//! else — the GUI, protocol adapters, telemetry bindings — paints through the
//! arbiter. The bridge deliberately does NOT hand out device handles: the
//! writer remains the only component allowed to touch the device.
//!
//! Honest edges, stated up front:
//! - **Kind is a heuristic** (DPI-capable ⇒ mouse; tall LED matrix ⇒
//!   keyboard) until the device TOMLs grow an explicit `kind` field — the
//!   right fix rather than guessing from geometry.
//! - **Unclaimed LEDs paint black.** `None` cells mean "nothing claims this
//!   LED"; a row-addressed HID write must still send whole rows, and carrying
//!   dead sessions' pixels forward would be exactly the stuck-lighting bug
//!   this project exists to kill. (In practice the app's base stack claims
//!   everything anyway.)
//! - **Legacy boards stream at full rate.** The old "legacy drops writes above
//!   ~6fps" belief was FOLKLORE from the ACK'd path's 10ms poll sleep — a live
//!   wire probe (`neuron::device::tests::live_stream_strategy_probe`) measured
//!   the `BlackWidow` Chroma V2 sustaining 30fps clean. Legacy's real quirk is
//!   burst sensitivity, handled by the sink's 2ms per-row breathe (below), not
//!   by an fps cap.
//! - **No hotplug yet**: a device that vanishes goes dormant (decimated
//!   control-retry, fire-and-forget writes are inherently silent); re-attach
//!   on replug arrives with the app integration, alongside hidwatch's 20s
//!   monitor pattern.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::api::{Grid, HostApi, SurfaceInfo, SurfaceKind};
use crate::arbiter::{LiveContent, Rgb};
use crate::shell::HostHandle;
use crate::writer::{FrameSink, Writer, WriterPauser};

use neuron::device::Device;
use neuron::facet::ZoneGeometry;
use neuron::lighting::{changed_rows_into, LightingDef, Lights, Protocol, Rgb as CoreRgb};
use neuron::oem_rgb::{
    family_is_keyboard, family_name, family_slug, family_zone_geometry, match_oem_rgb_collection,
    OemKeyboardRgbBackend, OemRgbFamily,
};
use neuron::pattern::{quantized_time, render_epoch, BaseFrame, LiveComposite, LiveSceneHandle, SurfaceIdentity, TransitionHint, LayerDef};
use neuron::registry::{Capability, DeviceDef, Registry};
use neuron::transport::{self, DevicePath, HidDeviceInfo};

/// The translation layer that makes the integration feel native: the app's
/// own `Vec<LayerDef>` lighting stack (what the GUI edits, what profiles
/// carry, what prefs persist) rendered as LIVE arbiter content — through the
/// same compositor semantics and process-global epoch as the app's preview.
/// Each content owner retains its simulation across coalesced edits. The fps atomic is shared with the device's writer:
/// one knob paces both the render quantization and the write cadence, exactly
/// like the app's streams.
#[derive(Clone)]
pub struct CompositorContent {
    fps: Arc<AtomicU32>,
    comp: Arc<Mutex<LiveComposite>>,
    control: LiveSceneHandle,
}

impl CompositorContent {
    pub fn new(defs: Vec<LayerDef>, rows: u8, cols: u8, fps: Arc<AtomicU32>) -> Result<Self, neuron::pattern::ApplyError> {
        Self::new_bound(defs, SurfaceIdentity { pid: 0, unit: String::new(), plane: "base".into(), dimensions: (rows, cols) }, fps)
    }

    pub fn new_bound(defs: Vec<LayerDef>, target: SurfaceIdentity, fps: Arc<AtomicU32>) -> Result<Self, neuron::pattern::ApplyError> {
        let live = LiveComposite::new(target, defs)?;
        let control = live.handle();
        Ok(Self { fps, comp: Arc::new(Mutex::new(live)), control })
    }

    pub fn healthy(&self) -> bool { !self.comp.is_poisoned() }
    pub fn handle(&self) -> LiveSceneHandle { self.control.clone() }
    pub fn latest_frame(&self) -> Option<Arc<BaseFrame>> { self.control.latest() }

    /// Publish a complete scene without taking render ownership.
    pub fn update_defs(&self, defs: Vec<LayerDef>) -> Result<u64, String> {
        self.update_scene(defs, TransitionHint::Edit)
    }

    pub fn update_scene(&self, defs: Vec<LayerDef>, hint: TransitionHint) -> Result<u64, String> {
        self.control.publish(defs, hint)
    }

    fn render_cycle(&mut self, cycle: std::time::Duration, now: std::time::Duration) -> Vec<Option<Rgb>> {
        let Ok(mut live) = self.comp.lock() else {
            // A compromised generator is recovered by the owner as a fresh generation.
            return vec![None; usize::from(self.control.target().dimensions.0) * usize::from(self.control.target().dimensions.1)];
        };
        if let Some(frame) = self.control.latest().filter(|frame| frame.rendered_at == now) {
            return frame.pixels.iter().map(|c| Some(Rgb(c.r, c.g, c.b))).collect();
        }
        match live.render_cycle(cycle, now, cycle) {
            Ok(frame) => frame.pixels.iter().map(|c| Some(Rgb(c.r, c.g, c.b))).collect(),
            Err(error) => { eprintln!("neuron-host: base renderer failed: {error}"); Vec::new() }
        }
    }

    #[cfg(test)]
    fn render_at_time(&mut self, t: std::time::Duration) -> Vec<Option<Rgb>> { self.render_cycle(t, t) }
}

impl LiveContent for CompositorContent {
    fn render(&mut self, now: Instant) -> Vec<Option<Rgb>> {
        let fps = self.fps.load(Ordering::Relaxed).clamp(1, neuron::lighting::MAX_STREAM_FPS);
        let now = now.saturating_duration_since(render_epoch());
        self.render_cycle(quantized_time(now, fps), now)
    }

    fn boxed_clone(&self) -> Box<dyn LiveContent> { Box::new(self.clone()) }
}

/// Stable surface key for the common case: codename + the link-mode PID (wired
/// vs dongle count as the same *model* but distinct link personalities). Used
/// as-is when this (codename, pid) is unique among discovered devices; see
/// [`surface_key_dup`] for what two+ identical units get instead.
#[must_use]
pub fn surface_key(def: &DeviceDef, pid: u16) -> String {
    format!("{}-{:04x}", def.codename, pid)
}

/// Disambiguated surface key for when two+ physical devices share (codename,
/// pid) — identical models plugged in together. `instance` is the device's
/// [`path_instance`]; folding it into the key means NEITHER unit keeps the
/// ambiguous bare key once a duplicate exists (both get suffixed, not just
/// the second one seen — enumeration order must not decide who looks "first").
fn surface_key_dup(def: &DeviceDef, pid: u16, instance: &str) -> String {
    format!(
        "{}-{:04x}-{:08x}",
        def.codename,
        pid,
        fnv1a(instance) as u32
    )
}

/// Inline FNV-1a (no new dependency, per the workspace's dependency freeze) — a short, stable
/// suffix to tell identical devices apart in a key. Not a security hash; collisions just mean a
/// rarer disambiguation failure, not an exploitable one.
fn fnv1a(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The per-UNIT identity lives in core now (`neuron::transport::path_instance`) so the app's
/// device model and this bridge derive it from the SAME function and can never disagree about
/// which physical unit a path belongs to. Re-exported to keep this module the vocabulary home
/// for surface keying.
pub use neuron::transport::path_instance;

/// Heuristic until the TOMLs carry an explicit kind (see module docs).
#[must_use]
pub fn surface_kind(def: &DeviceDef) -> SurfaceKind {
    if def.supports(Capability::Dpi) || def.supports(Capability::SetDpi) {
        SurfaceKind::Mouse
    } else if def.lighting.as_ref().is_some_and(|l| l.rows >= 4) {
        SurfaceKind::Keyboard
    } else {
        SurfaceKind::Generic
    }
}

/// A device def → the surface it exposes, under an already-computed key (see [`discover_from`]
/// for how the key is chosen). `None` for devices without a lighting block — they aren't
/// paintable surfaces (their tuning/battery capabilities join the host through the control plane
/// later, not here).
fn surface_info_with_key(def: &DeviceDef, key: String) -> Option<SurfaceInfo> {
    let l = def.lighting.as_ref()?;
    Some(SurfaceInfo {
        key,
        name: def.name.clone(),
        kind: surface_kind(def),
        leds: l.led_count(),
        grid: Some(Grid {
            rows: l.rows as usize,
            cols: l.cols as usize,
        }),
        matrix_map: None,
    })
}

/// A device def → the surface it exposes, keyed the common way (bare `codename-pid`, see
/// [`surface_key`]). `None` for devices without a lighting block.
#[must_use]
pub fn surface_info(def: &DeviceDef, pid: u16) -> Option<SurfaceInfo> {
    surface_info_with_key(def, surface_key(def, pid))
}

/// One discovered, bridgeable device (control collection matched, lighting
/// present, not yet opened).
pub struct Discovered {
    pub info: SurfaceInfo,
    kind: DiscoveredKind,
    pid: u16,
    path: DevicePath,
    /// The physical unit this surface belongs to ([`path_instance`]) — what
    /// lets the app address ONE unit of a duplicate pair precisely.
    instance: String,
}

enum DiscoveredKind {
    Registry {
        def: Box<DeviceDef>,
        light: LightingDef,
    },
    Oem {
        name: String,
        vid: u16,
        family: OemRgbFamily,
        rows: u8,
        cols: u8,
    },
}

fn oem_surface_key(family: OemRgbFamily, vid: u16, pid: u16) -> String {
    format!("oem-{}-{vid:04x}-{pid:04x}", family_slug(family))
}

fn oem_surface_key_dup(family: OemRgbFamily, vid: u16, pid: u16, instance: &str) -> String {
    format!(
        "oem-{}-{vid:04x}-{pid:04x}-{:08x}",
        family_slug(family),
        fnv1a(instance) as u32
    )
}

fn oem_grid(family: OemRgbFamily) -> (u8, u8) {
    match family_zone_geometry(family) {
        ZoneGeometry::Single => (1, 1),
        ZoneGeometry::Linear { count } => (1, count.clamp(1, u16::from(u8::MAX)) as u8),
        ZoneGeometry::Matrix { rows, cols } => (
            rows.clamp(1, u16::from(u8::MAX)) as u8,
            cols.clamp(1, u16::from(u8::MAX)) as u8,
        ),
        ZoneGeometry::Spatial3D { positions_um, .. } => {
            (1, positions_um.len().clamp(1, usize::from(u8::MAX)) as u8)
        }
    }
}

/// Enumerate HID and match against the registry — the only I/O in discovery, split out so
/// [`discover_from`] stays pure and testable with synthetic HID lists.
#[must_use]
pub fn discover(reg: &Registry) -> Vec<Discovered> {
    let Ok(hids) = transport::enumerate() else {
        return Vec::new();
    };
    discover_from(&hids, reg)
}

/// The pure core of discovery: match against the registry (plus unmatched vendor OEM RGB pipes),
/// collapse one physical device's several HID collections to one entry, and assign every surface a
/// key that's honest about duplicates — two identical devices never share a bare key (see
/// [`surface_key_dup`]). No I/O, so this is exhaustively covered by the tests below with synthetic
/// [`HidDeviceInfo`] lists.
fn discover_from(hids: &[HidDeviceInfo], reg: &Registry) -> Vec<Discovered> {
    struct MatchedReg {
        def: DeviceDef,
        pid: u16,
        path: DevicePath,
        instance: String,
    }
    struct MatchedOem {
        name: String,
        vid: u16,
        pid: u16,
        family: OemRgbFamily,
        path: DevicePath,
        instance: String,
    }
    let mut matched: Vec<MatchedReg> = Vec::new();
    for hid in hids {
        // find_for_pipe: resolve the def that DRIVES this exact collection as its control pipe
        // (family-aware). Discovery matches per-pipe then collapses collections to one physical
        // unit, so on a two-family pid each control pipe reaches the family that can paint it,
        // rather than find_by_pid's first-by-pid def which could be the other family entirely.
        let Some(def) = reg.find_for_pipe(hid) else {
            continue;
        };
        let Some(light) = def.lighting.as_ref() else {
            continue; // not a paintable surface
        };
        if light.protocol.is_razer() && light.custom_frame.is_none() {
            continue; // native-effect-only Razer device cannot stream custom frames
        }
        let instance = path_instance(&hid.path.as_os_str().to_string_lossy());
        if matched.iter().any(|m| m.instance == instance) {
            continue; // another collection of the SAME physical device already matched
        }
        matched.push(MatchedReg {
            def: def.clone(),
            pid: hid.pid,
            path: hid.path.clone(),
            instance,
        });
    }

    // Second pass: pick up vendor OEM RAM-only RGB collections not already claimed by a curated
    // or auto-synthesized registry definition.
    let mut matched_oem: Vec<MatchedOem> = Vec::new();
    for hid in hids {
        let Some(family) = match_oem_rgb_collection(hid) else {
            continue;
        };
        let instance = path_instance(&hid.path.as_os_str().to_string_lossy());
        if matched.iter().any(|m| m.instance == instance)
            || matched_oem.iter().any(|m| m.instance == instance)
        {
            continue;
        }
        let name = if hid.product.trim().is_empty() {
            family_name(family).to_string()
        } else {
            hid.product.trim().to_string()
        };
        matched_oem.push(MatchedOem {
            name,
            vid: hid.vid,
            pid: hid.pid,
            family,
            path: hid.path.clone(),
            instance,
        });
    }

    // Group by (codename, pid) so duplicates — identical models plugged in more than once — are
    // known BEFORE keys are assigned; every member of a duplicate group gets the disambiguated
    // key, not just the second one seen.
    let mut counts: HashMap<(String, u16), usize> = HashMap::new();
    for m in &matched {
        *counts.entry((m.def.codename.clone(), m.pid)).or_insert(0) += 1;
    }
    let mut oem_counts: HashMap<(&'static str, u16, u16), usize> = HashMap::new();
    for m in &matched_oem {
        *oem_counts
            .entry((family_slug(m.family), m.vid, m.pid))
            .or_insert(0) += 1;
    }

    let mut out: Vec<Discovered> = matched
        .into_iter()
        .filter_map(|m| {
            let light = m.def.lighting.clone()?;
            let dup = counts[&(m.def.codename.clone(), m.pid)] > 1;
            let key = if dup {
                surface_key_dup(&m.def, m.pid, &m.instance)
            } else {
                surface_key(&m.def, m.pid)
            };
            let info = surface_info_with_key(&m.def, key)?;
            Some(Discovered {
                info,
                kind: DiscoveredKind::Registry {
                    def: Box::new(m.def),
                    light,
                },
                pid: m.pid,
                path: m.path,
                instance: m.instance,
            })
        })
        .collect();

    for m in matched_oem {
        let dup = oem_counts[&(family_slug(m.family), m.vid, m.pid)] > 1;
        let key = if dup {
            oem_surface_key_dup(m.family, m.vid, m.pid, &m.instance)
        } else {
            oem_surface_key(m.family, m.vid, m.pid)
        };
        let (rows, cols) = oem_grid(m.family);
        let kind = if family_is_keyboard(m.family) {
            SurfaceKind::Keyboard
        } else {
            SurfaceKind::Generic
        };
        out.push(Discovered {
            info: SurfaceInfo::grid(&key, &m.name, kind, usize::from(rows), usize::from(cols)),
            kind: DiscoveredKind::Oem {
                name: m.name,
                vid: m.vid,
                family: m.family,
                rows,
                cols,
            },
            pid: m.pid,
            path: m.path,
            instance: m.instance,
        });
    }
    out
}

/// The HID frame sink: the one place bytes reach this device. Mirrors the
/// proven `Lights::animate` write step; pacing and full-frame dedup live in
/// the [`Writer`], row-level dedup lives here (a one-row change costs one row
/// write, a static frame costs zero).
///
/// Constructed from a RECIPE (def + pid + path) and opened lazily on the
/// writer thread — the `Device` handle is born on, and never leaves, the one
/// thread that writes it. A failed open (device asleep/unplugged) degrades to
/// decimated retries, which is also the replug-recovery path.
pub struct HidSink {
    def: DeviceDef,
    pid: u16,
    path: DevicePath,
    light: LightingDef,
    dev: Option<Device>,
    controlled: bool,
    last: Option<Vec<CoreRgb>>,
    changed: Vec<usize>,
    /// Decimation counter while the device is unreachable: retry roughly
    /// every 32nd frame instead of hammering a dead handle — the vitals
    /// lesson (never herd a sleeping mouse).
    skips: u32,
    /// Round-robin cursor for the ACTIVE (while-flowing) heal: each such heal resends ONE
    /// row, advancing here, so the un-tear still covers the whole board over `rows` heals but
    /// WITHOUT a full-board repaint — which on a legacy board is a ~12ms row-by-row stall that
    /// reads as a periodic flicker under a live game.
    heal_row: usize,
    /// Set by `refresh`; the next `write` folds the round-robin heal row in.
    heal_pending: bool,
    /// A painted frame was skipped (paused, unreachable) and is still owed to the board.
    owed: bool,
    /// Bounded count of consecutive `Sent::Unconfirmed` family frame writes before backoff.
    unconfirmed_retries: u8,
}

impl HidSink {
    #[must_use]
    pub fn new(def: DeviceDef, pid: u16, path: DevicePath, light: LightingDef) -> HidSink {
        HidSink {
            def,
            pid,
            path,
            light,
            dev: None,
            controlled: false,
            last: None,
            changed: Vec::new(),
            skips: 0,
            heal_row: 0,
            heal_pending: false,
            owed: false,
            unconfirmed_retries: 0,
        }
    }
}

impl Drop for HidSink {
    fn drop(&mut self) {
        let Some(dev) = self.dev.take() else { return };
        if !self.light.protocol.is_razer() && self.controlled {
            let _ = dev.release_custody();
        }
    }
}

/// The board's honest maximum stream rate.
///
/// Legacy boards were long capped at 6 fps on "frames drop above ~6" folklore — but a live wire
/// probe (`device::tests::live_stream_strategy_probe`, `BlackWidow` Chroma V2) measured the REAL
/// cost: ~1ms per feature report under the production set+drain discipline, a full 7-report frame
/// in <10ms, 30 fps sustained for 90 frames with zero failures/overruns and the device healthy
/// after. The old ceiling came from the ACK'd write path (10ms first-poll sleep × 7 reports ≈
/// 6 fps), not the silicon — Synapse animates the same board fast, and now so do we. The sink's
/// per-row breathing (2ms) plus the writer's periodic self-heal repaint guard the burst-drop edge
/// the old cap was afraid of.
fn max_fps_for(def: &DeviceDef) -> u32 {
    let _ = def; // per-device ceilings gone; kept as the seam a future genuinely-slow link plugs into
    neuron::lighting::MAX_STREAM_FPS
}

impl FrameSink for HidSink {
    fn owes_frame(&self) -> bool {
        self.owed
    }

    fn quiet_sweep_ticks(&self) -> u64 {
        if self.light.protocol.is_razer() {
            u64::from(self.light.rows.max(1))
        } else {
            0
        }
    }

    fn write(&mut self, frame: &[Option<Rgb>]) {
        // Cleared only once the frame reaches the device (or there is nothing to paint).
        self.owed = true;
        // SAFE-mode parity: the app's process-wide writes-paused kill switch
        // gates this sink exactly like every other device writer.
        if neuron::writes::writes_paused() {
            return;
        }
        // Nothing claims this surface at all → don't touch the silicon. The
        // firmware's latched frame IS the correct display (onboard-first),
        // and this is exactly the app's own "stop" semantics: the stream
        // ends, the board keeps its last frame. A PARTIALLY unclaimed frame
        // still paints (holes go black, deterministically) — only the
        // fully-unclaimed case leaves the device alone.
        //
        // KEEP `self.last`: the board still shows the last written frame, so
        // whatever paints next must be a DELTA against it, NOT a full-board
        // resend. A single all-none tick (a one-frame arbiter gap — e.g. a
        // heartbeat-leased game layer momentarily dropping out) previously
        // nulled `last`, forcing the very next frame to repaint every row —
        // a ~12ms row-by-row wipe on a legacy board = a visible full-board
        // FLASH. Holding `last` makes that gap invisible.
        if frame.iter().all(std::option::Option::is_none) {
            self.owed = false;
            return;
        }
        if self.skips > 0 {
            self.skips -= 1;
            return;
        }
        // Open + take host control (driver-mode) lazily and idempotently;
        // while the device is unreachable, degrade to decimated retries.
        if self.dev.is_none() {
            if let Ok(d) = Device::open_path(self.def.clone(), self.pid, &self.path) {
                self.dev = Some(d);
                self.controlled = false;
                self.last = None; // fresh handle: never assume board state
                self.unconfirmed_retries = 0;
            } else {
                self.skips = 32;
                return;
            }
        }
        let Some(dev) = self.dev.as_ref() else {
            return;
        };
        if !self.controlled {
            if let Ok(()) = Lights::new(dev, self.light.clone()).ensure_control() { self.controlled = true } else {
                // Unreachable mid-session (sleep/unplug): drop the handle
                // so the next attempt reopens from scratch.
                self.dev = None;
                self.controlled = false;
                self.skips = 32;
                self.unconfirmed_retries = 0;
                return;
            }
        }
        let px: Vec<CoreRgb> = frame
            .iter()
            .map(|c| match c {
                Some(Rgb(r, g, b)) => CoreRgb::new(*r, *g, *b),
                None => CoreRgb::BLACK,
            })
            .collect();
        // The families (HID++, VIA) take whole frames through their own framing in
        // `neuron::family`, which skips colours already shown; a razer row report means nothing
        // to them. Unconfirmed replies clear `last` for bounded retries; lost/errored writes drop
        // the handle and back off.
        if !self.light.protocol.is_razer() {
            let heal = std::mem::take(&mut self.heal_pending);
            if !heal && self.last.as_deref() == Some(&px[..]) {
                self.owed = false;
                return;
            }
            match Lights::new(dev, self.light.clone()).paint_family_frame(&px) {
                Ok(neuron::dialect::Sent::Taken) => {
                    self.last = Some(px);
                    self.owed = false;
                    self.unconfirmed_retries = 0;
                }
                Ok(neuron::dialect::Sent::Unconfirmed) => {
                    self.last = None;
                    self.unconfirmed_retries = self.unconfirmed_retries.saturating_add(1);
                    if self.unconfirmed_retries >= 3 {
                        let _ = dev.release_custody();
                        self.dev = None;
                        self.controlled = false;
                        self.skips = 32;
                        self.unconfirmed_retries = 0;
                    }
                }
                Ok(neuron::dialect::Sent::Lost) | Err(_) => {
                    let _ = dev.release_custody();
                    self.dev = None;
                    self.controlled = false;
                    self.last = None;
                    self.skips = 32;
                    self.unconfirmed_retries = 0;
                }
            }
            return;
        }
        changed_rows_into(
            self.last.as_deref(),
            &px,
            self.light.cols as usize,
            &mut self.changed,
        );
        // Heal (round-robin): resend ONE extra row on top of the naturally-changed ones,
        // advancing the cursor. Over `rows` heals the whole board is re-asserted, so a
        // silently-dropped row un-tears — but no single heal is ever a full-board repaint.
        let n_rows = (self.light.rows as usize).max(1);
        if std::mem::take(&mut self.heal_pending) {
            let r = self.heal_row % n_rows;
            self.heal_row = self.heal_row.wrapping_add(1);
            if !self.changed.contains(&r) {
                self.changed.push(r);
            }
        }
        let mut sent = false;
        let mut lost = false;
        let mut unconfirmed = false;
        for &row in &self.changed {
            if let Some(rep) = self.light.row_report(&px, row) {
                match dev.send_lighting_fast(&rep) {
                    neuron::dialect::Sent::Lost => {
                        lost = true;
                        break;
                    }
                    neuron::dialect::Sent::Unconfirmed => unconfirmed = true,
                    neuron::dialect::Sent::Taken => {}
                }
                sent = true;
                // Legacy boards have slow HID: a tight burst of row writes can
                // overrun them and rows get silently DROPPED (observed live:
                // a half-red half-stale torn frame). Breathe between rows;
                // matrix boards keep the full-rate path.
                if matches!(self.light.protocol, Protocol::Legacy) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
        }
        if !lost && sent {
            match dev.send_lighting_fast(&self.light.custom_display_report()) {
                neuron::dialect::Sent::Lost => lost = true,
                neuron::dialect::Sent::Unconfirmed => unconfirmed = true,
                neuron::dialect::Sent::Taken => {}
            }
        }
        if lost {
            self.dev = None;
            self.controlled = false;
            self.last = None;
            self.skips = 32;
            self.unconfirmed_retries = 0;
            return;
        }
        if unconfirmed {
            // An unconfirmed frame remains owed until a confirmed retry lands (or a
            // fire-and-forget board reaches the retry cap so static writes stay bounded).
            if self.last.as_deref() == Some(&px[..]) {
                self.last = None;
            }
            self.unconfirmed_retries = self.unconfirmed_retries.saturating_add(1);
            if self.unconfirmed_retries < 3 {
                return;
            }
            self.unconfirmed_retries = 0;
        } else {
            self.unconfirmed_retries = 0;
        }
        let buf = self.last.get_or_insert_with(Vec::new);
        buf.clear();
        buf.extend_from_slice(&px);
        self.owed = false;
    }

    /// Writer-driven un-tear (see [`FrameSink::refresh`]). Arms a SINGLE round-robin row for the
    /// next write — never `last = None` (a full-board resend), which on a legacy per-row board is
    /// a ~12ms row-by-row wipe = a visible flash. The writer sweeps the whole board one row per
    /// tick after content stops, so a dropped static row still un-tears without ever flashing.
    fn refresh(&mut self) {
        self.heal_pending = true;
    }
}

/// Volatile RAM-only frame sink for OEM laptop, monitor, hub, and keyboard RGB controllers.
/// Shares the exact same [`Writer`] pacing, pause valve, dedup, and retry contract as [`HidSink`].
pub struct OemSink {
    name: String,
    vid: u16,
    family: OemRgbFamily,
    path: DevicePath,
    backend: Option<OemKeyboardRgbBackend>,
    last: Option<Vec<[u8; 3]>>,
    px_buf: Vec<[u8; 3]>,
    skips: u32,
    heal_pending: bool,
    owed: bool,
    wrote_frame: bool,
}

impl OemSink {
    #[must_use]
    pub fn new(name: String, vid: u16, family: OemRgbFamily, path: DevicePath) -> Self {
        Self {
            name,
            vid,
            family,
            path,
            backend: None,
            last: None,
            px_buf: Vec::new(),
            skips: 0,
            heal_pending: false,
            owed: false,
            wrote_frame: false,
        }
    }
}

impl Drop for OemSink {
    fn drop(&mut self) {
        if self.wrote_frame {
            if let Some(backend) = self.backend.take() {
                let _ = backend.blackout();
            }
        }
    }
}

impl FrameSink for OemSink {
    fn owes_frame(&self) -> bool {
        self.owed
    }

    fn write(&mut self, frame: &[Option<Rgb>]) {
        self.owed = true;
        if neuron::writes::writes_paused() {
            return;
        }
        if frame.iter().all(std::option::Option::is_none) {
            self.owed = false;
            return;
        }
        if self.skips > 0 {
            self.skips -= 1;
            return;
        }
        let policy = neuron::ambient_workplace::active_workplace_policy_arc();
        if policy.enforce_lighting(self.vid).is_err() {
            // Black out immediately when lighting policy is revoked without dropping the handle or
            // churning open_path() every 32 frames.
            if self.wrote_frame {
                if let Some(backend) = self.backend.as_ref() {
                    let _ = backend.blackout_with_policy(&policy);
                }
                self.wrote_frame = false;
                self.last = None;
            }
            self.skips = 32;
            return;
        }
        if self.backend.is_none() {
            if let Ok(t) = transport::open_path(&self.path) {
                self.backend = Some(OemKeyboardRgbBackend::new(
                    Some(self.name.clone()),
                    self.vid,
                    self.family,
                    t,
                ));
                self.last = None;
            } else {
                self.skips = 32;
                return;
            }
        }
        let Some(backend) = self.backend.as_ref() else {
            return;
        };
        self.px_buf.clear();
        self.px_buf.extend(frame.iter().map(|c| match c {
            Some(Rgb(r, g, b)) => [*r, *g, *b],
            None => [0, 0, 0],
        }));
        let heal = std::mem::take(&mut self.heal_pending);
        if !heal && self.last.as_deref() == Some(self.px_buf.as_slice()) {
            self.owed = false;
            return;
        }
        if backend.push_rgb_frame_with_policy(&self.px_buf, &policy).is_ok() {
            let buf = self.last.get_or_insert_with(Vec::new);
            buf.clear();
            buf.extend_from_slice(&self.px_buf);
            self.owed = false;
            self.wrote_frame = true;
        } else {
            self.backend = None;
            self.last = None;
            self.skips = 32;
        }
    }

    fn refresh(&mut self) {
        self.heal_pending = true;
    }
}

/// The running bridge: declared surfaces, their writers, and the app-facing
/// maps (pid → surface key, key → shared fps pace). Dropping it stops and
/// joins every writer (each holding the only handle to its device).
pub struct Bridge {
    pub surfaces: Vec<SurfaceInfo>,
    /// The app speaks pids; protocols speak surface keys. This is the seam — and it's
    /// deliberately one-to-MANY: two identical devices share a pid while being two distinct
    /// surfaces. Pid-level callers (profile apply, anything without a unit in hand) iterate
    /// this; unit-precise callers resolve through [`key_for_unit`](Bridge::key_for_unit).
    by_pid: HashMap<u16, Vec<String>>,
    /// Physical unit ([`path_instance`]) → surface key: the PRECISE resolution the app's
    /// per-unit control plane uses, so an operation aimed at one unit of a duplicate pair
    /// lands on exactly that unit's surface.
    by_unit: HashMap<String, String>,
    /// Per-surface pace shared between the writer AND that surface's
    /// `CompositorContent` — the GUI fps slider writes here and both follow.
    paces: HashMap<String, Arc<AtomicU32>>,
    grids: HashMap<String, (u8, u8)>,
    /// Per-surface pause valves — how transient readers (getter sweeps,
    /// read-back-verified setters) borrow the device's one feature-report
    /// channel from its streaming writer (see [`WriterPauser`]).
    pausers: HashMap<String, WriterPauser>,
    _writers: Vec<Writer>,
}

impl Bridge {
    /// Every surface this pid maps to — usually one, but two identical devices legitimately
    /// share a pid (see the `by_pid` doc). Empty slice if the pid isn't bridged at all. For
    /// callers WITHOUT a unit in hand (pid-level config operations), applying to every surface
    /// is honest mirroring; anything addressing one physical unit resolves via
    /// [`key_for_unit`](Bridge::key_for_unit) instead.
    #[must_use]
    pub fn keys_for_pid(&self, pid: u16) -> &[String] {
        self.by_pid.get(&pid).map_or(&[], std::vec::Vec::as_slice)
    }

    /// The one surface key belonging to a physical unit ([`path_instance`]) — the precise
    /// resolution for per-unit operations. `None` when that unit isn't bridged (no lighting
    /// block, or it appeared after attach); callers must NOT fall back to a pid sibling — that
    /// would silently retarget a different physical device.
    #[must_use]
    pub fn key_for_unit(&self, unit: &str) -> Option<&String> {
        self.by_unit.get(unit)
    }

    #[must_use]
    pub fn unit_surfaces(&self) -> Vec<(String, String)> {
        self.by_unit.iter().map(|(unit, key)| (unit.clone(), key.clone())).collect()
    }

    /// The surface's writer pause valve (see [`WriterPauser`]) — `None` if
    /// the surface isn't bridged.
    #[must_use]
    pub fn pauser(&self, key: &str) -> Option<WriterPauser> {
        self.pausers.get(key).cloned()
    }

    #[must_use]
    pub fn pace(&self, key: &str) -> Option<Arc<AtomicU32>> {
        self.paces.get(key).cloned()
    }

    /// Live re-pace, same contract as the app's `set_anim_fps`. `false` if
    /// the surface isn't bridged.
    #[must_use]
    pub fn set_fps(&self, key: &str, fps: u32) -> bool {
        match self.paces.get(key) {
            Some(p) => {
                p.store(
                    fps.clamp(1, neuron::lighting::MAX_STREAM_FPS),
                    Ordering::Relaxed,
                );
                true
            }
            None => false,
        }
    }

    /// Wake a sleeping writer and boost slow frame cadences while a transient cue is animating.
    pub fn wake_surface(&self, key: &str, dur: std::time::Duration) {
        if let Some(p) = self.pausers.get(key) {
            p.wake_and_boost(dur);
        }
    }

    /// The device's LED matrix shape (rows, cols) — what `CompositorContent`
    /// needs to render the app's `LayerDefs` onto this surface.
    #[must_use]
    pub fn grid_of(&self, key: &str) -> Option<(u8, u8)> {
        self.grids.get(key).copied()
    }
}

/// Writer-thread `QoS` — called ON the writer thread (the sink factory runs
/// there). A 30fps stream needs ~33ms cycles from `thread::sleep`, but when a
/// fullscreen game has focus Windows coarsens background timers to ~15.6ms
/// and deprioritizes the thread — the writer then blows deadlines and drops
/// frames, which is exactly the "lighting goes laggy in-game, fine on the
/// desktop" failure. Two counters, both scoped to intent:
/// - `timeBeginPeriod(1)` — 1ms timer resolution for this process, so paced
///   sleeps wake on time. Never unwound: the writer lives for the process
///   (the OS releases it at exit).
/// - `SetThreadPriority(ABOVE_NORMAL)` — the frame writer outranks bulk
///   background work but never the input/dispatch spine (which runs at
///   normal priority on its own latency budget) nor anything time-critical.
///
/// Raw `#[link]` FFI, no new deps (the workspace manifest is frozen); a
/// no-op off Windows.
fn writer_thread_qos() {
    #[cfg(windows)]
    unsafe {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(u_period: u32) -> u32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(h_thread: isize, n_priority: i32) -> i32;
        }
        const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
        timeBeginPeriod(1);
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// Discover, declare, and start one writer per device. `fps` is the requested
/// rate; each board is clamped to its honest maximum. The sink RECIPE crosses
/// into the writer thread; the device opens there (lazily, with retry), so an
/// asleep or slow-to-wake device delays nothing and races nobody.
pub fn attach(reg: &Registry, host: &HostHandle, fps: u32) -> std::io::Result<Bridge> {
    let mut surfaces = Vec::new();
    let mut writers = Vec::new();
    let mut by_pid = HashMap::new();
    let mut paces = HashMap::new();
    let mut grids = HashMap::new();
    let mut pausers = HashMap::new();
    let mut by_unit = HashMap::new();
    for d in discover(reg) {
        let rate = match &d.kind {
            DiscoveredKind::Registry { def, .. } => fps.min(max_fps_for(def)),
            DiscoveredKind::Oem { .. } => fps.min(neuron::lighting::MAX_STREAM_FPS),
        };
        let pace = Arc::new(AtomicU32::new(rate));
        let mut h = host.clone();
        h.declare(d.info.clone());
        let key = d.info.key.clone();
        by_pid
            .entry(d.pid)
            .or_insert_with(Vec::new)
            .push(key.clone());
        by_unit.insert(d.instance.clone(), key.clone());
        paces.insert(key.clone(), pace.clone());
        let grid = match &d.kind {
            DiscoveredKind::Registry { light, .. } => (light.rows, light.cols),
            DiscoveredKind::Oem { rows, cols, .. } => (*rows, *cols),
        };
        grids.insert(key.clone(), grid);
        surfaces.push(d.info);
        let writer = match d.kind {
            DiscoveredKind::Registry { def, light } => {
                let (pid, path) = (d.pid, d.path);
                Writer::spawn_paced(host.clone(), key.clone(), pace, move || {
                    writer_thread_qos();
                    HidSink::new(*def, pid, path, light)
                })?
            }
            DiscoveredKind::Oem { name, vid, family, .. } => {
                let path = d.path;
                Writer::spawn_paced(host.clone(), key.clone(), pace, move || {
                    writer_thread_qos();
                    OemSink::new(name, vid, family, path)
                })?
            }
        };
        pausers.insert(key, writer.pauser());
        writers.push(writer);
    }
    Ok(Bridge {
        surfaces,
        by_pid,
        by_unit,
        paces,
        grids,
        pausers,
        _writers: writers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_resolves_share_the_producer_timestamp_across_clones_and_rate_edits() {
        let fps = Arc::new(AtomicU32::new(30));
        let mut content = CompositorContent::new(vec![LayerDef::default()], 1, 2, fps.clone()).unwrap();
        let mut copy = content.clone();
        let now = Instant::now();
        let first = content.render(now);
        let frame_id = content.latest_frame().unwrap().frame_id;
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert_eq!(copy.render(now), first);
        assert_eq!(copy.latest_frame().unwrap().frame_id, frame_id);
        fps.store(6, Ordering::Relaxed);
        copy.update_defs(vec![LayerDef { spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::BLACK), ..Default::default() }]).unwrap();
        assert_eq!(copy.render(now), first);
        assert_eq!(copy.latest_frame().unwrap().accepted_scene_revision, 0);
        assert_eq!(copy.latest_frame().unwrap().frame_id, frame_id);
        content.render(now + std::time::Duration::from_millis(200));
        assert_eq!(content.latest_frame().unwrap().accepted_scene_revision, 1);
        assert_eq!(content.latest_frame().unwrap().frame_id, frame_id + 1);
    }

    #[test]
    fn live_content_updates_are_latest_value_and_clones_share_state() {
        let fps = Arc::new(AtomicU32::new(30));
        let mut content = CompositorContent::new(vec![LayerDef::default()], 1, 2, fps.clone()).unwrap();
        let mut copy = content.clone();
        assert!(Arc::ptr_eq(&content.comp, &copy.comp));
        for red in 0..100 {
            let def = LayerDef { spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::new(red, 0, 0)), ..Default::default() };
            content.update_defs(vec![def]).unwrap();
        }
        assert_eq!(copy.render_at_time(std::time::Duration::ZERO), vec![Some(Rgb(99, 0, 0)); 2]);
        assert_eq!(content.latest_frame().unwrap().accepted_scene_revision, 100);
        assert_eq!(content.render_at_time(std::time::Duration::ZERO), copy.render_at_time(std::time::Duration::ZERO));
        let other_unit = CompositorContent::new(vec![LayerDef::default()], 1, 2, fps).unwrap();
        assert!(!Arc::ptr_eq(&content.comp, &other_unit.comp));
    }

    #[test]
    fn live_content_edit_preserves_animated_layer_phase() {
        let mut def = neuron::pattern::preset_layer("fire").unwrap();
        def.id = Some(neuron::pattern::LayerInstanceId(77));
        let mut content = CompositorContent::new(vec![def.clone()], 6, 22, Arc::new(AtomicU32::new(30))).unwrap();
        let t = std::time::Duration::from_secs(1);
        content.render_at_time(std::time::Duration::ZERO);
        let before = content.render_at_time(t);
        let mut restarted = CompositorContent::new(vec![def.clone()], 6, 22, Arc::new(AtomicU32::new(30))).unwrap();
        assert_ne!(restarted.render_at_time(t), before, "the fixture must distinguish a restart");
        def.region = (0..132).collect();
        content.update_defs(vec![def]).unwrap();
        assert_eq!(content.render_at_time(t), before);
    }

    #[test]
    fn hosted_and_local_adapters_publish_the_same_complete_base_during_edit_storms() {
        use std::time::Duration;
        let target = SurfaceIdentity { pid: 0x0226, unit: "board-a".into(), plane: "base".into(), dimensions: (1, 2) };
        let defs = vec![LayerDef { spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::BLACK), ..Default::default() }];
        let mut local = LiveComposite::new(target.clone(), defs.clone()).unwrap();
        let mut hosted = CompositorContent::new_bound(defs, target, Arc::new(AtomicU32::new(30))).unwrap();
        let mut clone = hosted.clone();
        for tick in 0..40 {
            let time = Duration::from_millis(tick * 33);
            let expected = local.render_cycle(time, time, time).unwrap();
            assert_eq!(hosted.render_at_time(time), expected.pixels.iter().map(|c| Some(Rgb(c.r, c.g, c.b))).collect::<Vec<_>>());
            let host_frame = hosted.latest_frame().unwrap();
            assert_eq!(clone.render_at_time(time), hosted.render_at_time(time));
            assert_eq!(hosted.latest_frame().unwrap().frame_id, host_frame.frame_id);
            if tick < 20 {
                let scene = vec![LayerDef { spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::new(0, 0, 200)), ..Default::default() }];
                local.handle().publish(scene.clone(), TransitionHint::Edit).unwrap();
                hosted.update_scene(scene, TransitionHint::Edit).unwrap();
            }
        }
        assert_eq!(hosted.latest_frame().unwrap().pixels.as_ref(), &[CoreRgb::new(0, 0, 200); 2]);
        assert!(!hosted.latest_frame().unwrap().transition_active);
    }

    #[test]
    fn base_edits_retain_the_claim_and_never_capture_game_pixels() {
        use crate::arbiter::{Arbiter, Content, Lease, SourceId, band};
        use std::time::Duration;
        #[derive(Clone)]
        struct TimedContent { content: CompositorContent, origin: Instant }
        impl LiveContent for TimedContent {
            fn render(&mut self, now: Instant) -> Vec<Option<Rgb>> {
                self.content.render_at_time(now.saturating_duration_since(self.origin))
            }
            fn boxed_clone(&self) -> Box<dyn LiveContent> { Box::new(self.clone()) }
        }
        let origin = Instant::now();
        let content = CompositorContent::new(vec![LayerDef {
            spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::new(255, 0, 0)), ..Default::default()
        }], 1, 2, Arc::new(AtomicU32::new(30))).unwrap();
        let generation = content.handle().generation();
        let renderer = content.comp.clone();
        let mut arbiter = Arbiter::new();
        arbiter.declare_surface("board", 2);
        let base = arbiter.claim("board", SourceId(1), band::BASE, Lease::Pinned,
            Content::Live(Box::new(TimedContent { content: content.clone(), origin }))).unwrap();
        arbiter.resolve("board", origin).unwrap();
        let game = arbiter.claim("board", SourceId(2), band::SESSION,
            Lease::heartbeat(Duration::from_secs(15), origin), Content::Fill(Rgb(0, 255, 0))).unwrap();
        for tick in 1..=100u64 {
            content.update_scene(vec![LayerDef {
                spectrum: neuron::spectrum::Spectrum::solid(CoreRgb::new(0, 0, 100 + tick as u8)), ..Default::default()
            }], TransitionHint::Edit).unwrap();
            let now = origin + Duration::from_millis(tick * 33);
            assert_eq!(arbiter.resolve("board", now).unwrap(), vec![Some(Rgb(0, 255, 0)); 2]);
            assert!(content.latest_frame().unwrap().pixels.iter().all(|p| p.g == 0));
            assert_eq!(content.handle().generation(), generation);
            assert!(Arc::ptr_eq(&content.comp, &renderer));
            assert_eq!(arbiter.claims("board", now).len(), 2);
            assert!(arbiter.refresh(base, now));
        }
        content.update_scene(Vec::new(), TransitionHint::Switch).unwrap();
        let boundary = origin + Duration::from_millis(3333);
        arbiter.resolve("board", boundary).unwrap();
        let settled = boundary + Duration::from_millis(350);
        arbiter.resolve("board", settled).unwrap();
        assert_eq!(content.latest_frame().unwrap().pixels.as_ref(), &[CoreRgb::BLACK; 2]);
        arbiter.release(game).unwrap();
        assert_eq!(arbiter.resolve("board", settled).unwrap(), vec![Some(Rgb(0, 0, 0)); 2]);
        assert_eq!(arbiter.claims("board", settled).len(), 1);
        assert!(arbiter.refresh(base, settled));
    }

    /// The pure-std host mirrors core's stream ceiling and pacing; keep both contracts aligned.
    #[test]
    fn writer_mirrors_neuron_cores_ceiling_and_pacing() {
        assert_eq!(
            crate::writer::MAX_WRITER_FPS,
            neuron::lighting::MAX_STREAM_FPS,
            "the writer's fps clamp domain must equal the pipeline-wide MAX_STREAM_FPS"
        );
        let t0 = Instant::now();
        let dt = std::time::Duration::from_millis(33);
        for (deadline, now) in [
            (t0 + dt, t0),                                    // ahead of schedule → sleep
            (t0, t0 + std::time::Duration::from_millis(10)),  // small overrun → absorb
            (t0, t0 + std::time::Duration::from_millis(100)), // stall → lag clamps to one dt
            (t0, t0),                                         // exactly on time
        ] {
            assert_eq!(
                crate::writer::pace(deadline, now, dt),
                neuron::lighting::pace(deadline, now, dt),
                "writer::pace must behave identically to lighting::pace"
            );
        }
    }

    /// The embedded registry (the two real device TOMLs) must map to sane
    /// surfaces — this is the hardware-free proof that the TOML → SurfaceInfo
    /// seam holds for every device we actually ship definitions for.
    #[test]
    fn embedded_defs_map_to_coherent_surfaces() {
        let reg = Registry::load().expect("embedded registry parses");
        assert!(!reg.devices.is_empty());
        for def in &reg.devices {
            let Some(l) = def.lighting.as_ref() else {
                continue;
            };
            let pid = def.product_ids().next().expect("every def has a mode");
            let info = surface_info(def, pid).expect("lighting def ⇒ surface");
            assert_eq!(info.leds, l.led_count());
            let g = info.grid.expect("bridged surfaces are grids");
            assert_eq!(g.rows * g.cols, info.leds);
            assert!(
                info.key.starts_with(&def.codename),
                "key {} ~ {}",
                info.key,
                def.codename
            );
            assert!(!info.name.is_empty());
        }
    }

    #[test]
    fn kind_heuristic_separates_the_real_devices() {
        let reg = Registry::load().unwrap();
        let kinds: Vec<(String, SurfaceKind)> = reg
            .devices
            .iter()
            .map(|d| (d.codename.clone(), surface_kind(d)))
            .collect();
        // The Naga (DPI-capable) must classify as a mouse; the BlackWidow
        // (6-row matrix, no DPI) as a keyboard. If a future TOML breaks this,
        // it's the cue to add the explicit kind field instead of patching the
        // heuristic.
        for (codename, kind) in &kinds {
            if codename.contains("naga") {
                assert_eq!(*kind, SurfaceKind::Mouse, "{codename}");
            }
            if codename.contains("blackwidow") {
                assert_eq!(*kind, SurfaceKind::Keyboard, "{codename}");
            }
        }
    }

    #[test]
    fn wired_and_dongle_pids_are_distinct_surfaces_of_one_model() {
        let reg = Registry::load().unwrap();
        for def in &reg.devices {
            let keys: Vec<String> = def.product_ids().map(|pid| surface_key(def, pid)).collect();
            let mut dedup = keys.clone();
            dedup.sort();
            dedup.dedup();
            assert_eq!(
                keys.len(),
                dedup.len(),
                "link modes must not collide: {keys:?}"
            );
        }
    }

    #[test]
    fn path_instance_strips_collection_segments_but_keeps_container_id() {
        let a = r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&2f5ca30f&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        // A second collection of the SAME physical device: mi_/col differ, container id doesn't.
        let a2 = r"\\?\hid#vid_1532&pid_0221&mi_00&col01#8&2f5ca30f&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(
            path_instance(a),
            path_instance(a2),
            "same physical device must collapse"
        );

        // A second, physically distinct unit: same collection segment, different container id.
        let b = r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&3a9cd410&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_ne!(
            path_instance(a),
            path_instance(b),
            "different container id must stay distinct"
        );
    }

    /// Build a synthetic HID enumeration entry for `discover_from` tests — no real transport
    /// I/O, so discovery's matching/grouping/keying logic is provable without hardware.
    fn hid(
        vid: u16,
        pid: u16,
        usage_page: u16,
        usage: u16,
        feature_len: u16,
        path: &str,
    ) -> HidDeviceInfo {
        HidDeviceInfo {
            vid,
            pid,
            usage_page,
            usage,
            feature_len,
            // Wave-3 output/input surface (HID++): irrelevant to these razer_report bridge tests.
            input_len: 0,
            output_len: 0,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: neuron::transport::DevicePath::from_str_for_tests(path),
            product: String::new(),
        }
    }

    /// The BlackWidow Chroma V2's control collection shape, straight from its TOML, so synthetic
    /// entries actually pass `matches_control`.
    const BW_VID: u16 = 0x1532;
    const BW_PID: u16 = 0x0221;
    const BW_USAGE_PAGE: u16 = 0x0001;
    const BW_USAGE: u16 = 0x0002;
    const BW_FEATURE_LEN: u16 = 91;

    fn bw_hid(path: &str) -> HidDeviceInfo {
        hid(
            BW_VID,
            BW_PID,
            BW_USAGE_PAGE,
            BW_USAGE,
            BW_FEATURE_LEN,
            path,
        )
    }

    #[test]
    fn discover_from_collapses_one_devices_collections_to_one_surface() {
        let reg = Registry::load().unwrap();
        let hids = vec![
            // Main + vendor collections of ONE physical keyboard: only mi_/col differ.
            bw_hid(r"\\?\hid#vid_1532&pid_0221&mi_00&col01#8&2f5ca30f&0&0001#{guid}"),
            bw_hid(r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&2f5ca30f&0&0001#{guid}"),
        ];
        let out = discover_from(&hids, &reg);
        assert_eq!(out.len(), 1, "one physical device must yield one surface");
        assert_eq!(
            out[0].info.key,
            surface_key_of(&reg, "BlackWidow Chroma V2", BW_PID)
        );
    }

    #[test]
    fn discover_from_gives_two_identical_devices_distinct_hash_suffixed_keys() {
        let reg = Registry::load().unwrap();
        let hids = vec![
            bw_hid(r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&2f5ca30f&0&0001#{guid}"),
            bw_hid(r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&3a9cd410&0&0001#{guid}"),
        ];
        let out = discover_from(&hids, &reg);
        assert_eq!(
            out.len(),
            2,
            "two physically distinct units must both survive"
        );
        let bare = surface_key_of(&reg, "BlackWidow Chroma V2", BW_PID);
        for d in &out {
            assert_ne!(
                d.info.key, bare,
                "no surface may keep the ambiguous bare key"
            );
            assert!(d.info.key.starts_with(&bare), "key {} ~ {bare}", d.info.key);
        }
        assert_ne!(
            out[0].info.key, out[1].info.key,
            "the two units must get distinct keys"
        );
    }

    #[test]
    fn each_discovered_unit_carries_its_own_instance_for_precise_targeting() {
        // The app's per-unit control plane resolves `path_instance(row) → surface key` through
        // `Bridge::key_for_unit` (built from these Discovered entries). That only works if every
        // Discovered's `instance` is exactly the path_instance of the path it was matched from —
        // for duplicates AND for the unique case.
        let reg = Registry::load().unwrap();
        let paths = [
            r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&2f5ca30f&0&0001#{guid}",
            r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&3a9cd410&0&0001#{guid}",
        ];
        let hids: Vec<_> = paths.iter().map(|p| bw_hid(p)).collect();
        let out = discover_from(&hids, &reg);
        assert_eq!(out.len(), 2);
        for (d, p) in out.iter().zip(paths.iter()) {
            assert_eq!(
                d.instance,
                path_instance(p),
                "instance must be the unit identity of the path it matched"
            );
        }
        assert_ne!(out[0].instance, out[1].instance);
        assert_ne!(
            out[0].info.key, out[1].info.key,
            "distinct instances must resolve to distinct surface keys — the bijection key_for_unit serves"
        );
    }

    #[test]
    fn discover_from_keeps_bare_keys_for_two_different_models() {
        let reg = Registry::load().unwrap();
        let naga = reg
            .devices
            .iter()
            .find(|d| d.codename == "Aria")
            .expect("Naga def present");
        let naga_pid = naga.product_ids().next().unwrap();
        let hids = vec![
            bw_hid(r"\\?\hid#vid_1532&pid_0221&mi_01&col02#8&2f5ca30f&0&0001#{guid}"),
            hid(
                naga.vendor_id,
                naga_pid,
                naga.control_interface.usage_page,
                naga.control_interface.usage,
                naga.control_interface.feature_report_len,
                r"\\?\hid#vid_1532&pid_00a7&mi_02&col03#9&1a2b3c4d&0&0002#{guid}",
            ),
        ];
        let out = discover_from(&hids, &reg);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].info.key,
            surface_key_of(&reg, "BlackWidow Chroma V2", BW_PID)
        );
        assert_eq!(out[1].info.key, surface_key_of(&reg, "Aria", naga_pid));
    }

    /// Look up a def by codename and compute its (unique-case) key the same way production does
    /// — kept as a helper so the tests above assert against the real `surface_key`, not a
    /// hand-copied string.
    fn surface_key_of(reg: &Registry, codename: &str, pid: u16) -> String {
        let def = reg
            .devices
            .iter()
            .find(|d| d.codename == codename)
            .expect("def present");
        surface_key(def, pid)
    }

    #[test]
    fn hid_sink_razer_unconfirmed_keeps_frame_owed_until_confirmed_or_bounded() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex, PoisonError};
        use neuron::protocol::{Status, BUF_LEN};
        use neuron::transport::Transport;

        struct ScriptedStatusTransport {
            outcomes: Arc<Mutex<VecDeque<Status>>>,
            last_req: Mutex<Option<[u8; BUF_LEN]>>,
        }

        impl Transport for ScriptedStatusTransport {
            fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
                let mut req = [0u8; BUF_LEN];
                let n = buf.len().min(BUF_LEN);
                req[..n].copy_from_slice(&buf[..n]);
                *self.last_req.lock().unwrap_or_else(PoisonError::into_inner) = Some(req);
                Ok(())
            }

            fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
                let status = self
                    .outcomes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop_front()
                    .unwrap_or(Status::New);
                let mut rep = self
                    .last_req
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .unwrap_or([0u8; BUF_LEN]);
                rep[1] = match status {
                    Status::New => 0,
                    Status::Busy => 1,
                    Status::Success => 2,
                    Status::Fail => 3,
                    Status::Timeout => 4,
                    Status::Unsupported => 5,
                    Status::Other(v) => v,
                };
                rep[89] = neuron::protocol::crc(&rep);
                let n = buf.len().min(BUF_LEN);
                buf[..n].copy_from_slice(&rep[..n]);
                Ok(n)
            }
        }

        let reg = Registry::load().unwrap();
        let def = reg
            .devices
            .iter()
            .find(|d| d.codename == "Aria")
            .expect("Aria def present")
            .clone();
        let light = def.lighting.clone().expect("Aria lighting present");
        let n_cells = usize::from(light.rows) * usize::from(light.cols);
        let outcomes = Arc::new(Mutex::new(VecDeque::new()));
        let dev = Device::with_transport(
            def.clone(),
            def.product_ids().next().unwrap(),
            Box::new(ScriptedStatusTransport {
                outcomes: Arc::clone(&outcomes),
                last_req: Mutex::new(None),
            }),
        );
        let mut sink = HidSink::new(
            def,
            0x00A7,
            DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a7&mi_02#sink-test"),
            light,
        );
        sink.dev = Some(dev);
        sink.controlled = true;

        // Unconfirmed write keeps frame owed and leaves dedup cache unset until a Taken retry.
        outcomes.lock().unwrap_or_else(PoisonError::into_inner).extend([
            Status::New, Status::New, Status::New, Status::New,
            Status::New, Status::New, Status::New, Status::New,
        ]);
        let frame_a = vec![Some(Rgb(10, 20, 30)); n_cells];
        sink.write(&frame_a);
        assert!(sink.owed, "unconfirmed Razer frame must remain owed");
        assert!(sink.last.is_none(), "unconfirmed Razer frame must not advance dedup cache");
        assert_eq!(sink.unconfirmed_retries, 1);

        outcomes.lock().unwrap_or_else(PoisonError::into_inner).extend([
            Status::Success,
            Status::Success,
        ]);
        sink.write(&frame_a);
        assert!(!sink.owed, "confirmed retry clears owed");
        assert!(sink.last.is_some(), "confirmed retry updates dedup cache");
        assert_eq!(sink.unconfirmed_retries, 0);

        // Consecutive Unconfirmed retries saturate at 3 (fire-and-forget backstop) without dropping `dev`.
        let frame_b = vec![Some(Rgb(40, 50, 60)); n_cells];
        for _ in 0..3 {
            outcomes.lock().unwrap_or_else(PoisonError::into_inner).clear();
            sink.write(&frame_b);
        }
        assert!(sink.dev.is_some(), "Razer sink stays open past fire-and-forget backstop");
        assert!(!sink.owed, "backstop settles after 3 retries");
    }

    #[test]
    fn discover_from_adds_oem_rgb_vendor_collection_and_skips_typing_interface() {
        let reg = Registry::load().unwrap();
        let mut typing = hid(
            0x0B05,
            0x19B6,
            0x0001,
            0x0006,
            0,
            r"\\?\hid#vid_0b05&pid_19b6&mi_00&col01#8&1111aaaa&0&0000#{guid}",
        );
        typing.product = "ROG Keyboard".into();
        let mut aura_5a = hid(
            0x0B05,
            0x19B6,
            0xFF31,
            0x0076,
            64,
            r"\\?\hid#vid_0b05&pid_19b6&mi_02&col01#8&1111aaaa&0&0000#{guid}",
        );
        aura_5a.product = "ROG Keyboard".into();
        let mut aura = hid(
            0x0B05,
            0x19B6,
            0xFF31,
            0x0079,
            64,
            r"\\?\hid#vid_0b05&pid_19b6&mi_02&col02#8&1111aaaa&0&0001#{guid}",
        );
        aura.product = "ROG Keyboard".into();
        let out = discover_from(&[typing, aura_5a, aura], &reg);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].info.key, "oem-asus-aura-0b05-19b6");
        assert_eq!(out[0].info.name, "ROG Keyboard");
        assert_eq!(out[0].info.kind, SurfaceKind::Keyboard);
        assert_eq!(out[0].info.leds, 1);

        // Two physically distinct units get disambiguated keys.
        let aura_b = hid(
            0x0B05,
            0x19B6,
            0xFF31,
            0x0079,
            64,
            r"\\?\hid#vid_0b05&pid_19b6&mi_02&col01#8&2222bbbb&0&0001#{guid}",
        );
        let aura_a = hid(
            0x0B05,
            0x19B6,
            0xFF31,
            0x0079,
            64,
            r"\\?\hid#vid_0b05&pid_19b6&mi_02&col01#8&1111aaaa&0&0001#{guid}",
        );
        let dup_out = discover_from(&[aura_a, aura_b], &reg);
        assert_eq!(dup_out.len(), 2);
        assert_ne!(dup_out[0].info.key, dup_out[1].info.key);
        assert_ne!(dup_out[0].info.key, "oem-asus-aura-0b05-19b6");
    }

    #[test]
    fn discover_from_sibling_decoys_never_shadow_real_oem_pipe_in_any_order() {
        let reg = Registry::load().unwrap();
        let mut decoy_5a = hid(
            0x0B05,
            0x1866,
            0xFF31,
            0x0079,
            64,
            r"\\?\hid#vid_0b05&pid_1866&col01#6&7e85cf1&0&0000#{guid}",
        );
        decoy_5a.feature_reports.insert(0x5A, 64);
        let mut decoy_5e = hid(
            0x0B05,
            0x1866,
            0xFF31,
            0x0080,
            64,
            r"\\?\hid#vid_0b05&pid_1866&col02#6&7e85cf1&0&0001#{guid}",
        );
        decoy_5e.feature_reports.insert(0x5E, 64);

        // Decoys only (like ROG Strix G10CE desktop 0B05:1866) must produce zero false surfaces.
        assert!(discover_from(&[decoy_5a, decoy_5e], &reg).is_empty());

        // With the real 0x5D collection present, every permutation selects col03 and never shadows it.
        let mk_set = || {
            let mut a = hid(0x0B05, 0x1866, 0xFF31, 0x0079, 64, r"\\?\hid#vid_0b05&pid_1866&col01#6&7e85cf1&0&0000#{guid}");
            a.feature_reports.insert(0x5A, 64);
            let mut b = hid(0x0B05, 0x1866, 0xFF31, 0x0080, 64, r"\\?\hid#vid_0b05&pid_1866&col02#6&7e85cf1&0&0001#{guid}");
            b.feature_reports.insert(0x5E, 64);
            let mut c = hid(0x0B05, 0x1866, 0xFF31, 0x0079, 64, r"\\?\hid#vid_0b05&pid_1866&col03#6&7e85cf1&0&0002#{guid}");
            c.feature_reports.insert(0x5D, 64);
            (a, b, c)
        };
        for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            let (a, b, c) = mk_set();
            let mut pool = [Some(a), Some(b), Some(c)];
            let hids: Vec<_> = order.into_iter().map(|i| pool[i].take().unwrap()).collect();
            let out = discover_from(&hids, &reg);
            assert_eq!(out.len(), 1);
            assert!(
                out[0].path.as_os_str().to_string_lossy().contains("col03"),
                "order {order:?} must pick col03, got {:?}",
                out[0].path
            );
        }
    }

    #[test]
    fn oem_sink_dedups_frames_and_blackouts_on_drop_only_after_writing() {
        use neuron::transport::Transport;

        struct RecordingTransport {
            features: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        impl Transport for RecordingTransport {
            fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
                self.features.lock().unwrap().push(buf.to_vec());
                Ok(())
            }
            fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> {
                Ok(0)
            }
        }

        // Unwritten sink emits nothing on drop.
        let features_idle = Arc::new(Mutex::new(Vec::new()));
        {
            let mut sink = OemSink::new(
                "ASUS Aura".into(),
                0x0B05,
                OemRgbFamily::AsusAura,
                DevicePath::from_str_for_tests(r"\\?\hid#vid_0b05&pid_19b6#idle"),
            );
            sink.backend = Some(OemKeyboardRgbBackend::new(
                Some("ASUS Aura".into()),
                0x0B05,
                OemRgbFamily::AsusAura,
                Box::new(RecordingTransport { features: Arc::clone(&features_idle) }),
            ));
        }
        assert!(features_idle.lock().unwrap().is_empty());

        // Active sink dedups identical frames and restores/blackouts on drop.
        let features = Arc::new(Mutex::new(Vec::new()));
        {
            let mut sink = OemSink::new(
                "ASUS Aura".into(),
                0x0B05,
                OemRgbFamily::AsusAura,
                DevicePath::from_str_for_tests(r"\\?\hid#vid_0b05&pid_19b6#active"),
            );
            sink.backend = Some(OemKeyboardRgbBackend::new(
                Some("ASUS Aura".into()),
                0x0B05,
                OemRgbFamily::AsusAura,
                Box::new(RecordingTransport { features: Arc::clone(&features) }),
            ));
            sink.write(&[Some(Rgb(10, 20, 30))]);
            let after_first = features.lock().unwrap().len();
            assert!(after_first > 0);
            assert!(!sink.owed);
            sink.write(&[Some(Rgb(10, 20, 30))]);
            assert_eq!(features.lock().unwrap().len(), after_first, "static frame must dedup");
        }
        assert!(
            features.lock().unwrap().len() >= 4,
            "dropping an active OEM sink must emit blackout/commit reports"
        );
    }
}
