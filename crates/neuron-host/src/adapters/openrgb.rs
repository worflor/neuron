// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! `OpenRGB` SDK protocol adapter (server side) — the proving ground.
//!
//! Implements the `OpenRGB` network protocol (TCP 6742) as a PURE per-connection
//! state machine: [`OrgbConn::feed`] takes raw bytes in and returns reply bytes
//! out; kernel effects go through `&mut dyn HostApi`; time is injected. The
//! socket pump lives in the process shell and stays dumb — which is what makes
//! captured client traffic replayable in unit tests.
//!
//! Being an `OpenRGB` *server* means Home Assistant's official `OpenRGB`
//! integration, openrgb-python, and every community effect script can drive
//! neuron's devices with zero neuron-specific code: the ecosystem plug-in
//! path in executable form.
//!
//! Wire format verified byte-for-byte against the `OpenRGB` sources
//! (NetworkProtocol.h/.cpp, RGBController.h/.cpp `GetDeviceDescription` /
//! `ReadDeviceDescription`, NetworkServer.cpp handlers) and cross-checked
//! against Documentation/OpenRGBSDK.md and the openrgb-python client — see
//! the R&D session's protocol-research report. Key facts encoded here:
//!
//! - 16-byte header: `"ORGB"` magic, u32 `dev_idx`, u32 `pkt_id`, u32 `pkt_size`;
//!   native byte order in the reference impl == little-endian in practice.
//! - Strings: u16 length INCLUDING the NUL terminator, bytes end with `\0`.
//! - `RGBColor` on the wire: bytes `[R, G, B, 0x00]` (`ToRGBColor` packs
//!   `0x00BBGGRR` and it's memcpy'd LE).
//! - Controller-data fields are version-gated: vendor(v1), mode
//!   brightness(v3), zone segments(v4), zone flags + LED alt names +
//!   controller flags(v5). We support v5 and serialize at whatever version
//!   the client asks for in each `REQUEST_CONTROLLER_DATA` payload.
//! - A protocol-0 server sends NO reply to id 40; we're v5, so we always
//!   reply with our version (the reference server replies unconditionally
//!   with its own).
//!
//! OWNERSHIP MODEL: an `OpenRGB` connection is a session. Its paint claims are
//! `LeaseSpec::Pinned` — the `OpenRGB` protocol has no heartbeat, and a client
//! that sets a static color rightly expects it to stay while it's connected —
//! and the pump MUST call [`OrgbConn::disconnected`] when the socket drops,
//! which releases the whole footprint. After disconnect the arbiter falls
//! back to the base stack: neuron's configured lighting returns, which is
//! *more* correct than the racing free-for-all this ecosystem is used to.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::api::{HostApi, LeaseSpec, SurfaceInfo, SurfaceKind};
use crate::arbiter::{band, Content, LayerId, Rgb, SourceId};
use crate::bus::Value;
use crate::paint::{PaintPolicy, PolicyLayer};

pub const MAGIC: &[u8; 4] = b"ORGB";
/// Highest protocol version we speak (fields gated per-request below).
pub const PROTOCOL_VERSION: u32 = 5;
/// Sanity cap on a single packet payload; a corrupt/hostile length field
/// drops the buffer instead of allocating gigabytes.
const MAX_PAYLOAD: usize = 1 << 20;
const MAX_BUFFER_BYTES: usize = MAX_PAYLOAD + 64;
const MAX_FRAMES_PER_FEED: usize = 512;
const MAX_REPLY_BYTES_PER_FEED: usize = 1 << 20;

/// Prefix distinguishing surfaces bridged IN from an external OpenRGB server.
/// Never re-exported by Neuron's own OpenRGB server (loop avoidance Layer 3).
pub const REMOTE_SURFACE_PREFIX: &str = "openrgb-remote:";

pub mod ids {
    pub const REQUEST_CONTROLLER_COUNT: u32 = 0;
    pub const REQUEST_CONTROLLER_DATA: u32 = 1;
    pub const REQUEST_PROTOCOL_VERSION: u32 = 40;
    pub const SET_CLIENT_NAME: u32 = 50;
    pub const DEVICE_LIST_UPDATED: u32 = 100;
    pub const REQUEST_PROFILE_LIST: u32 = 150;
    pub const REQUEST_PLUGIN_LIST: u32 = 200;
    pub const UPDATELEDS: u32 = 1050;
    pub const UPDATEZONELEDS: u32 = 1051;
    pub const UPDATESINGLELED: u32 = 1052;
    pub const SETCUSTOMMODE: u32 = 1100;
    pub const UPDATEMODE: u32 = 1101;
}

/// `OpenRGB` `device_type` enum values (RGBController.h).
fn device_type(kind: SurfaceKind) -> i32 {
    match kind {
        SurfaceKind::Keyboard => 5,
        SurfaceKind::Mouse => 6,
        SurfaceKind::Mousepad => 7,
        SurfaceKind::Headset => 8,
        SurfaceKind::Keypad => 18,
        SurfaceKind::Generic => 21, // UNKNOWN — honest, not a guess
    }
}

fn surface_kind_from_device_type(dev_type: i32) -> SurfaceKind {
    match dev_type {
        5 => SurfaceKind::Keyboard,
        6 => SurfaceKind::Mouse,
        7 => SurfaceKind::Mousepad,
        8 => SurfaceKind::Headset,
        14 | 18 => SurfaceKind::Keypad,
        _ => SurfaceKind::Generic,
    }
}

fn is_exportable(info: &SurfaceInfo) -> bool {
    !info.key.starts_with(REMOTE_SURFACE_PREFIX)
}

fn exportable_surfaces(host: &mut dyn HostApi) -> Vec<SurfaceInfo> {
    host.surfaces().into_iter().filter(is_exportable).collect()
}

/// Frame an `OpenRGB` packet (used for replies here, and by the socket pump,
/// integration tests, and the future client mode).
#[must_use]
pub fn packet(dev_idx: u32, pkt_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&dev_idx.to_le_bytes());
    out.extend_from_slice(&pkt_id.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Wire color bytes `[R, G, B, 0]` → Rgb.
fn read_color(b: &[u8]) -> Rgb {
    Rgb(b[0], b[1], b[2])
}

/// Little-endian byte writer for the controller-data block.
struct W(Vec<u8>);

impl W {
    fn new() -> W {
        W(Vec::new())
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    /// `OpenRGB` string: u16 length incl. NUL, then bytes, then NUL.
    fn str(&mut self, s: &str) {
        self.u16((s.len() + 1) as u16);
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
    }
    fn color(&mut self, c: Rgb) {
        self.0.extend_from_slice(&[c.0, c.1, c.2, 0]);
    }
}

/// Serialize one surface as an `OpenRGB` controller-data block at `ver`,
/// with `colors` as the current per-LED state (the kernel's resolved truth —
/// an `OpenRGB` client reading device state sees what is actually painted).
pub fn serialize_controller(info: &SurfaceInfo, colors: &[Rgb], ver: u32) -> Vec<u8> {
    let mut w = W::new();
    w.i32(device_type(info.kind));
    w.str(&info.name);
    if ver >= 1 {
        w.str("Neuron");
    }
    w.str("neuron-host surface");
    w.str(env!("CARGO_PKG_VERSION"));
    w.str(""); // serial
    w.str(&info.key); // location = the stable device key

    // One mode: "Direct", per-LED color. flags bit 5 = HAS_PER_LED_COLOR,
    // color_mode 1 = MODE_COLORS_PER_LED (RGBController.h).
    w.u16(1); // num_modes
    w.i32(0); // active_mode
    w.str("Direct");
    w.i32(0); // value
    w.u32(1 << 5); // flags: HAS_PER_LED_COLOR
    w.u32(0); // speed_min
    w.u32(0); // speed_max
    if ver >= 3 {
        w.u32(0); // brightness_min
        w.u32(0); // brightness_max
    }
    w.u32(0); // colors_min
    w.u32(0); // colors_max
    w.u32(0); // speed
    if ver >= 3 {
        w.u32(0); // brightness
    }
    w.u32(0); // direction
    w.u32(1); // color_mode: PER_LED
    w.u16(0); // num_colors (mode-specific)

    // One zone spanning the whole surface; MATRIX (2) with an identity map if
    // the surface is a grid, LINEAR (1) otherwise.
    w.u16(1); // num_zones
    w.str("Main");
    if let Some(g) = info.grid {
        w.i32(2); // ZONE_TYPE_MATRIX
        w.u32(info.leds as u32);
        w.u32(info.leds as u32);
        w.u32(info.leds as u32);
        // matrix_len = 2*u32 (h,w) + h*w*u32 map
        w.u16((8 + 4 * g.rows * g.cols) as u16);
        w.u32(g.rows as u32);
        w.u32(g.cols as u32);
        for r in 0..g.rows {
            for c in 0..g.cols {
                let cell = info.led_at(r, c).map_or(0xFFFF_FFFFu32, |idx| idx as u32);
                w.u32(cell);
            }
        }
    } else {
        w.i32(1); // ZONE_TYPE_LINEAR
        w.u32(info.leds as u32);
        w.u32(info.leds as u32);
        w.u32(info.leds as u32);
        w.u16(0); // no matrix
    }
    if ver >= 4 {
        w.u16(0); // num_segments
    }
    if ver >= 5 {
        w.u32(0); // zone_flags
    }

    w.u16(info.leds as u16); // num_leds
    for i in 0..info.leds {
        w.str(&format!("LED {i}"));
        w.u32(i as u32); // value = index
    }

    w.u16(colors.len() as u16); // num_colors
    for c in colors {
        w.color(*c);
    }

    if ver >= 5 {
        w.u16(0); // num_led_alt_names
        w.u32(1); // controller flags: LOCAL
    }

    // Leading data_size counts itself.
    let mut out = Vec::with_capacity(4 + w.0.len());
    out.extend_from_slice(&((w.0.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(&w.0);
    out
}

struct Shadow {
    layer: LayerId,
    /// The SHARED paint buffer the [`PolicyLayer`] reads. A new update MUTATES
    /// this buffer and refreshes the lease instead of replacing the layer, so
    /// the fade ramp survives across updates. Retained for rebirth re-claim.
    cells: Arc<Mutex<Vec<Option<Rgb>>>>,
}

impl Shadow {
    fn snapshot(&self) -> Vec<Option<Rgb>> {
        self.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

/// One client connection's protocol state machine.
pub struct OrgbConn {
    buf: Vec<u8>,
    owner: SourceId,
    client_name: String,
    /// The client's advertised version, clamped to ours (recorded from id 40;
    /// a client that never negotiates is treated as protocol 0).
    pub client_version: u32,
    shadows: HashMap<u32, Shadow>,
    /// The `OpenRGB` family's paint policy (blend, strength, fade, device scope):
    /// every claim rides through a [`PolicyLayer`] reading it, so `OpenRGB` now
    /// honours the same user settings the Chroma faces do.
    policy: Arc<PaintPolicy>,
    /// The surface list (name, led count) as of the last [`check_hotplug`]
    /// tick — `None` until the first tick. Lets the idle pump notice a
    /// hotplug (device added/removed/resized) without diffing on every byte
    /// read.
    ///
    /// [`check_hotplug`]: OrgbConn::check_hotplug
    surfaces_seen: Option<Vec<(String, usize)>>,
}

impl OrgbConn {
    pub fn new(host: &mut dyn HostApi, policy: Arc<PaintPolicy>) -> OrgbConn {
        OrgbConn {
            buf: Vec::new(),
            owner: host.next_source(),
            client_name: String::new(),
            client_version: 0,
            shadows: HashMap::new(),
            policy,
            surfaces_seen: None,
        }
    }

    /// Feed raw socket bytes; returns reply bytes to write back. Tolerates
    /// partial packets (buffers) and garbage (hunts for the magic, as the
    /// reference client/server both do).
    pub fn feed(&mut self, bytes: &[u8], host: &mut dyn HostApi, now: Instant) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut frames = 0usize;
        let mut surfaces_cache: Option<Vec<SurfaceInfo>> = None;
        while pos < buf.len() {
            // Resync to magic if needed.
            if buf.len() - pos >= 4 && &buf[pos..pos + 4] != MAGIC {
                if let Some(offset) = buf[pos..].windows(4).position(|w| w == MAGIC) {
                    pos += offset;
                } else {
                    // Keep at most the last 3 bytes — they may be a magic prefix.
                    pos = buf.len().saturating_sub(3);
                    break;
                }
            }
            if buf.len() - pos < 16 {
                break;
            }
            let dev_idx = u32le(&buf[pos + 4..pos + 8]);
            let pkt_id = u32le(&buf[pos + 8..pos + 12]);
            let size = u32le(&buf[pos + 12..pos + 16]) as usize;
            if size > MAX_PAYLOAD {
                // Corrupt or hostile length: drop the buffer, force resync.
                pos = buf.len();
                break;
            }
            if buf.len() - pos < 16 + size {
                break;
            }
            frames += 1;
            if frames > MAX_FRAMES_PER_FEED || out.len() >= MAX_REPLY_BYTES_PER_FEED {
                pos = buf.len();
                break;
            }
            let payload = &buf[pos + 16..pos + 16 + size];
            pos += 16 + size;
            self.dispatch(dev_idx, pkt_id, payload, &mut surfaces_cache, host, now, &mut out);
        }
        if pos >= buf.len() {
            buf.clear();
        } else {
            buf.drain(..pos);
            if buf.len() > MAX_BUFFER_BYTES {
                buf.clear();
            }
        }
        self.buf = buf;
        out
    }

    /// This connection's kernel-issued owner id — how the host's status readout
    /// attributes arbiter claims to THIS client, exactly.
    #[must_use]
    pub fn owner(&self) -> SourceId {
        self.owner
    }

    /// The name the client announced via `SET_CLIENT_NAME` ("" until it does).
    #[must_use]
    pub fn client_name(&self) -> &str {
        &self.client_name
    }

    /// The socket dropped. Releases this connection's entire paint footprint —
    /// the arbiter falls back to whatever is underneath. The pump MUST call
    /// this; it is the `OpenRGB` equivalent of the Chroma heartbeat lapse.
    pub fn disconnected(&mut self, host: &mut dyn HostApi) {
        host.release_owner(self.owner);
        self.shadows.clear();
        if !self.client_name.is_empty() {
            host.publish("host.openrgb.disconnected", Value::Text(self.client_name.clone()));
        }
    }

    /// Re-establish this connection's paint after a kernel rebirth. A contained
    /// kernel fault sweeps EVERY lease (leases are never reborn — sessions must
    /// re-claim), but this TCP connection survives with its old owner id. An
    /// active client recovers on its next `paint` (set-or-claim), but a SILENT
    /// one — a config tool that set a colour once and idled — would stay
    /// "connected but dark" indefinitely. The pump calls this each idle tick:
    /// any shadowed layer whose lease has vanished (a PINNED `OpenRGB` claim only
    /// disappears on a sweep, i.e. a rebirth) is re-claimed from its retained
    /// cells, and the client label is re-applied (the reborn kernel's labels map
    /// is empty). A no-op when nothing is painted or every layer is still alive.
    pub fn reassert(&mut self, host: &mut dyn HostApi, now: Instant) {
        if self.shadows.is_empty() {
            return;
        }
        // Probe liveness; a false refresh on a Pinned lease means it was swept.
        let mut dead: Vec<u32> = Vec::new();
        for (dev_idx, shadow) in &self.shadows {
            if !host.refresh(shadow.layer, now) {
                dead.push(*dev_idx);
            }
        }
        if dead.is_empty() {
            return;
        }
        if !self.client_name.is_empty() {
            host.label_source(self.owner, &self.client_name);
        }
        let infos = exportable_surfaces(host);
        for dev_idx in dead {
            // The dead layer id is gone; drop the stale shadow and re-claim fresh
            // from its retained cells. The client is already on screen, so seed the
            // ramp at full to avoid a dip.
            let cells = self.shadows.remove(&dev_idx).map(|s| s.snapshot()).unwrap_or_default();
            let Some(info) = infos.get(dev_idx as usize) else { continue };
            let buffer = Arc::new(Mutex::new(cells));
            let content = Content::Live(Box::new(PolicyLayer::new(
                info.key.clone(),
                info.leds,
                Arc::clone(&buffer),
                Arc::clone(&self.policy),
                1.0,
            )));
            if let Some(layer) = host.claim(
                &info.key,
                self.owner,
                band::SESSION,
                LeaseSpec::Pinned,
                content,
                now,
            ) {
                self.shadows.insert(dev_idx, Shadow { layer, cells: buffer });
            }
        }
    }

    /// Idle-tick hotplug check: the `OpenRGB` protocol has the server PUSH
    /// `DEVICE_LIST_UPDATED` (id 100, zero-length payload) whenever the device
    /// list changes, so a listening client (Home Assistant, an effect script)
    /// knows to re-request controller data instead of polling. We have no
    /// event to hang this on, so the pump calls this once per idle tick
    /// (~10Hz, alongside [`reassert`](Self::reassert)); it diffs the current
    /// surface list (name + led count, in declaration order) against the one
    /// seen last tick and returns the packet exactly when it changed.
    ///
    /// The baseline is normally seeded when the client enumerates the device
    /// list (`REQUEST_CONTROLLER_COUNT`), so a hotplug after enumeration is caught
    /// on the next tick. If this runs before any enumeration (baseline still
    /// unset), the first call only seeds and never sends — a client that hasn't
    /// read the list yet has nothing stale to invalidate. Not version-gated:
    /// the packet carries no version-dependent payload (it is a bare
    /// notification, unlike `REQUEST_CONTROLLER_DATA`'s version-serialized
    /// block above), and the reference server pushes it to every connected
    /// client regardless of what protocol version that client negotiated.
    pub fn check_hotplug(&mut self, host: &mut dyn HostApi) -> Vec<u8> {
        let fp: Vec<(String, usize)> =
            exportable_surfaces(host).into_iter().map(|s| (s.name, s.leds)).collect();
        let changed = self.surfaces_seen.as_ref().is_some_and(|prev| *prev != fp);
        self.surfaces_seen = Some(fp);
        if changed {
            packet(0, ids::DEVICE_LIST_UPDATED, &[])
        } else {
            Vec::new()
        }
    }

    fn dispatch(
        &mut self,
        dev_idx: u32,
        pkt_id: u32,
        payload: &[u8],
        surfaces_cache: &mut Option<Vec<SurfaceInfo>>,
        host: &mut dyn HostApi,
        now: Instant,
        out: &mut Vec<u8>,
    ) {
        match pkt_id {
            ids::REQUEST_CONTROLLER_COUNT => {
                // Answer the count AND seed the hotplug baseline from the same snapshot:
                // this is the topology the client is about to enumerate, so a later change
                // diffs against THIS. A baseline seeded lazily on the first idle tick would
                // swallow any hotplug that lands between enumeration and that tick, leaving
                // the client on stale controller indices.
                let infos = surfaces_cache.get_or_insert_with(|| exportable_surfaces(host));
                let fp: Vec<(String, usize)> =
                    infos.iter().map(|s| (s.name.clone(), s.leds)).collect();
                out.extend_from_slice(&packet(0, pkt_id, &(fp.len() as u32).to_le_bytes()));
                self.surfaces_seen = Some(fp);
            }
            ids::REQUEST_CONTROLLER_DATA => {
                // Protocol >=1 clients send the effective version to serialize
                // at; a protocol-0 client sends an empty payload.
                let ver = if payload.len() >= 4 {
                    u32le(payload).min(PROTOCOL_VERSION)
                } else {
                    0
                };
                let infos = surfaces_cache.get_or_insert_with(|| exportable_surfaces(host));
                if let Some(info) = infos.get(dev_idx as usize) {
                    let colors = current_colors(info, host, now);
                    let block = serialize_controller(info, &colors, ver);
                    out.extend_from_slice(&packet(dev_idx, pkt_id, &block));
                }
                // Out-of-range index: no reply. Conformant clients only ask
                // for idx < count.
            }
            ids::REQUEST_PROTOCOL_VERSION => {
                if payload.len() >= 4 {
                    self.client_version = u32le(payload).min(PROTOCOL_VERSION);
                }
                out.extend_from_slice(&packet(0, pkt_id, &PROTOCOL_VERSION.to_le_bytes()));
            }
            ids::SET_CLIENT_NAME => {
                let end = payload.iter().position(|b| *b == 0).unwrap_or(payload.len());
                self.client_name = String::from_utf8_lossy(&payload[..end]).into_owned();
                if !self.client_name.is_empty() {
                    // Name the source so the GUI's ownership truth carries it.
                    host.label_source(self.owner, &self.client_name);
                }
                host.publish("host.openrgb.client", Value::Text(self.client_name.clone()));
                // No reply, per the reference server.
            }
            ids::UPDATELEDS => {
                // u32 data_size, u16 num_colors, colors.
                if payload.len() >= 6 {
                    let n = u16le(&payload[4..6]) as usize;
                    let infos = surfaces_cache.get_or_insert_with(|| exportable_surfaces(host));
                    self.apply_full(dev_idx, &payload[6..], n, infos, host, now);
                }
            }
            ids::UPDATEZONELEDS => {
                // u32 data_size, u32 zone_idx, u16 num_colors, colors.
                if payload.len() >= 10 {
                    let zone = u32le(&payload[4..8]);
                    if zone == 0 {
                        // We expose exactly one zone spanning the surface.
                        let n = u16le(&payload[8..10]) as usize;
                        let infos = surfaces_cache.get_or_insert_with(|| exportable_surfaces(host));
                        self.apply_full(dev_idx, &payload[10..], n, infos, host, now);
                    }
                }
            }
            ids::UPDATESINGLELED => {
                // i32 led_idx, RGBColor — fixed 8 bytes.
                if payload.len() >= 8 {
                    let idx = u32le(&payload[..4]) as usize;
                    let color = read_color(&payload[4..8]);
                    let infos = surfaces_cache.get_or_insert_with(|| exportable_surfaces(host));
                    self.apply_single(dev_idx, idx, color, infos, host, now);
                }
            }
            ids::REQUEST_PROFILE_LIST | ids::REQUEST_PLUGIN_LIST => {
                // MUST be answered (audit finding): openrgb-python's
                // constructor BLOCKS on these when the negotiated version
                // unlocks them (profiles at v>=2, plugins at v>=4) — silence
                // means a 10s timeout and OpenRGBDisconnected, taking Home
                // Assistant down with it. The reference server replies even
                // when the lists are empty; both replies share the shape
                // [u32 data_size (counts itself)][u16 count], count = 0 here.
                let mut payload = Vec::with_capacity(6);
                payload.extend_from_slice(&6u32.to_le_bytes());
                payload.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&packet(0, pkt_id, &payload));
            }
            _ => {
                // SETCUSTOMMODE is a no-op: we are always in "Direct".
                // Truly reply-less commands (rescan, profile save/load/delete,
                // zone resize, mode updates): the reference server sends no
                // reply for these either; silence is conformant.
            }
        }
    }

    fn apply_full(
        &mut self,
        dev_idx: u32,
        color_bytes: &[u8],
        n: usize,
        infos: &[SurfaceInfo],
        host: &mut dyn HostApi,
        now: Instant,
    ) {
        let Some(info) = infos.get(dev_idx as usize) else { return };
        let colors = parse_colors(color_bytes, n.min(info.leds));
        let mut cells: Vec<Option<Rgb>> = colors.into_iter().map(Some).collect();
        cells.resize(info.leds, None); // short update: leave the rest unclaimed
        self.paint(dev_idx, &info.key, info.leds, cells, host, now);
    }

    fn apply_single(
        &mut self,
        dev_idx: u32,
        idx: usize,
        color: Rgb,
        infos: &[SurfaceInfo],
        host: &mut dyn HostApi,
        now: Instant,
    ) {
        let Some(info) = infos.get(dev_idx as usize) else { return };
        if idx >= info.leds {
            return;
        }
        let mut cells = if let Some(shadow) = self.shadows.get(&dev_idx) {
            if host.refresh(shadow.layer, now) {
                let mut guard = shadow.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.resize(info.leds, None);
                guard[idx] = Some(color);
                return;
            }
            let mut prev = shadow.snapshot();
            prev.resize(info.leds, None);
            prev
        } else {
            vec![None; info.leds]
        };
        cells[idx] = Some(color);
        self.paint(dev_idx, &info.key, info.leds, cells, host, now);
    }

    /// Update-or-claim: the connection's layer for this device gets the new
    /// cells written into its SHARED buffer, refreshing the lease so the fade
    /// ramp is preserved. If the layer vanished (kernel rebirth), re-claim
    /// transparently — the client keeps painting, none the wiser.
    fn paint(
        &mut self,
        dev_idx: u32,
        surface: &str,
        leds: usize,
        cells: Vec<Option<Rgb>>,
        host: &mut dyn HostApi,
        now: Instant,
    ) {
        let mut on_screen = false;
        if let Some(shadow) = self.shadows.get(&dev_idx) {
            let layer = shadow.layer;
            // Probe liveness FIRST: a live layer just takes the new frame into its
            // shared buffer (cells moved, no clone). Only a swept lease falls through
            // to a re-claim, so we never write into a buffer we're about to abandon.
            if host.refresh(layer, now) {
                *shadow.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = cells;
                return;
            }
            // Lease was swept (a kernel rebirth): drop the stale shadow, re-claim.
            self.shadows.remove(&dev_idx);
            on_screen = true;
        }
        // A genuine first paint fades in from black; a rebirth re-claim of a client
        // that was ALREADY streaming seeds at full so it snaps back without a dip
        // (mirrors reassert() and chroma reconcile_device — the dip this commit kills).
        let initial_alpha = if on_screen { 1.0 } else { 0.0 };
        let buffer = Arc::new(Mutex::new(cells));
        let content = Content::Live(Box::new(PolicyLayer::new(
            surface.to_string(),
            leds,
            Arc::clone(&buffer),
            Arc::clone(&self.policy),
            initial_alpha,
        )));
        if let Some(layer) = host.claim(surface, self.owner, band::SESSION, LeaseSpec::Pinned, content, now) {
            self.shadows.insert(dev_idx, Shadow { layer, cells: buffer });
        }
    }
}

fn parse_colors(b: &[u8], n: usize) -> Vec<Rgb> {
    let avail = b.len() / 4;
    (0..n.min(avail)).map(|i| read_color(&b[i * 4..i * 4 + 4])).collect()
}

fn current_colors(info: &SurfaceInfo, host: &mut dyn HostApi, now: Instant) -> Vec<Rgb> {
    match host.resolve(&info.key, now) {
        Some(frame) => frame.into_iter().map(|c| c.unwrap_or(Rgb(0, 0, 0))).collect(),
        None => vec![Rgb(0, 0, 0); info.leds],
    }
}

// ── Client codec (OpenRGB v0..v5 controller data + mode/LED commands) ─────────

const MAX_MODES: usize = 256;
const MAX_ZONES: usize = 256;
const MAX_SEGMENTS: usize = 256;
const MAX_LEDS: usize = 4096;
const MAX_STR: usize = 4096;
pub const MODE_FLAG_HAS_PER_LED_COLOR: u32 = 1 << 5;
const MODE_FLAG_AUTOMATIC_SAVE: u32 = 1 << 9;
pub const MODE_COLORS_PER_LED: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMode {
    pub name: String,
    pub value: i32,
    pub flags: u32,
    pub speed_min: u32,
    pub speed_max: u32,
    pub brightness_min: u32,
    pub brightness_max: u32,
    pub colors_min: u32,
    pub colors_max: u32,
    pub speed: u32,
    pub brightness: u32,
    pub direction: u32,
    pub color_mode: u32,
    pub colors: Vec<Rgb>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteController {
    pub index: u32,
    pub device_type: i32,
    pub kind: SurfaceKind,
    pub name: String,
    pub vendor: String,
    pub description: String,
    pub version: String,
    pub serial: String,
    pub location: String,
    pub active_mode: i32,
    pub modes: Vec<RemoteMode>,
    pub grid: Option<crate::api::Grid>,
    pub matrix_map: Option<Vec<Option<usize>>>,
    pub leds: usize,
    pub colors: Vec<Rgb>,
}

impl RemoteController {
    #[must_use]
    pub fn with_index(mut self, index: u32) -> Self {
        self.index = index;
        self
    }

    /// Loop Avoidance Layer 2: recognise Neuron's own exported surfaces so a client
    /// pointed at another hop (e.g. a downstream bridge) never re-imports them.
    #[must_use]
    pub fn is_neuron_echo(&self) -> bool {
        self.vendor.eq_ignore_ascii_case("Neuron")
            || self.description == "neuron-host surface"
            || self.location.starts_with(REMOTE_SURFACE_PREFIX)
    }

    #[must_use]
    pub fn surface_key(&self) -> String {
        let raw = if !self.location.is_empty() {
            &self.location
        } else if !self.serial.is_empty() {
            &self.serial
        } else {
            &self.name
        };
        let mut slug = String::new();
        let mut last_dash = false;
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                last_dash = false;
            } else if !last_dash && !slug.is_empty() {
                slug.push('-');
                last_dash = true;
            }
            if slug.len() >= 40 {
                break;
            }
        }
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("dev");
        }
        format!("{REMOTE_SURFACE_PREFIX}{}:{slug}", self.index)
    }

    #[must_use]
    pub fn to_surface_info(&self) -> SurfaceInfo {
        SurfaceInfo {
            key: self.surface_key(),
            name: self.name.clone(),
            kind: self.kind,
            leds: self.leds,
            grid: self.grid,
            matrix_map: self.matrix_map.clone(),
        }
    }

    #[must_use]
    pub fn direct_mode_index(&self) -> Option<usize> {
        let has_per_led = |m: &&RemoteMode| (m.flags & MODE_FLAG_HAS_PER_LED_COLOR) != 0;
        let no_autosave = |m: &&RemoteMode| (m.flags & MODE_FLAG_AUTOMATIC_SAVE) == 0;
        let find_tier = |avoid_autosave: bool| -> Option<usize> {
            self.modes
                .iter()
                .position(|m| {
                    has_per_led(&m)
                        && (!avoid_autosave || no_autosave(&m))
                        && m.name.eq_ignore_ascii_case("direct")
                })
                .or_else(|| {
                    self.modes.iter().position(|m| {
                        has_per_led(&m)
                            && (!avoid_autosave || no_autosave(&m))
                            && m.name.eq_ignore_ascii_case("custom")
                    })
                })
                .or_else(|| {
                    self.modes.iter().position(|m| {
                        has_per_led(&m)
                            && (!avoid_autosave || no_autosave(&m))
                            && m.color_mode == MODE_COLORS_PER_LED
                    })
                })
                .or_else(|| {
                    self.modes.iter().position(|m| {
                        has_per_led(&m) && (!avoid_autosave || no_autosave(&m))
                    })
                })
        };
        find_tier(true).or_else(|| find_tier(false))
    }
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
    fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> Option<i32> {
        let b = self.take(4)?;
        Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn color(&mut self) -> Option<Rgb> {
        let b = self.take(4)?;
        Some(Rgb(b[0], b[1], b[2]))
    }
    fn str(&mut self) -> Option<String> {
        let len = usize::from(self.u16()?);
        if len > MAX_STR {
            return None;
        }
        let raw = self.take(len)?;
        let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
        let end = trimmed.iter().position(|&b| b == 0).unwrap_or(trimmed.len());
        Some(String::from_utf8_lossy(&trimmed[..end]).into_owned())
    }
}

/// Decode a 16-byte OpenRGB packet header (`"ORGB"`, `dev_idx`, `pkt_id`, `data_len`).
#[must_use]
pub fn decode_header(hdr: &[u8; 16]) -> Option<(u32, u32, u32)> {
    if &hdr[0..4] != MAGIC {
        return None;
    }
    Some((u32le(&hdr[4..8]), u32le(&hdr[8..12]), u32le(&hdr[12..16])))
}

/// Bounds-checked parser for `REQUEST_CONTROLLER_DATA` payloads across protocol versions `0..=5`.
#[must_use]
pub fn parse_controller(buf: &[u8], ver: u32) -> Option<RemoteController> {
    if buf.len() < 4 {
        return None;
    }
    let data_size = u32le(&buf[0..4]) as usize;
    if data_size < 4 || data_size > buf.len() {
        return None;
    }
    let mut r = R(&buf[4..data_size]);
    let device_type = r.i32()?;
    let kind = surface_kind_from_device_type(device_type);
    let name = r.str()?;
    let vendor = if ver >= 1 { r.str()? } else { String::new() };
    let description = r.str()?;
    let version = r.str()?;
    let serial = r.str()?;
    let location = r.str()?;

    let num_modes = usize::from(r.u16()?);
    if num_modes > MAX_MODES {
        return None;
    }
    let active_mode = r.i32()?;
    let mut modes = Vec::with_capacity(num_modes.min(r.0.len() / 32));
    for _ in 0..num_modes {
        let m_name = r.str()?;
        let value = r.i32()?;
        let flags = r.u32()?;
        let speed_min = r.u32()?;
        let speed_max = r.u32()?;
        let (brightness_min, brightness_max) = if ver >= 3 {
            (r.u32()?, r.u32()?)
        } else {
            (0, 0)
        };
        let colors_min = r.u32()?;
        let colors_max = r.u32()?;
        let speed = r.u32()?;
        let brightness = if ver >= 3 { r.u32()? } else { 0 };
        let direction = r.u32()?;
        let color_mode = r.u32()?;
        let num_mode_colors = usize::from(r.u16()?);
        if num_mode_colors > MAX_LEDS {
            return None;
        }
        let mut m_colors = Vec::with_capacity(num_mode_colors.min(r.0.len() / 4));
        for _ in 0..num_mode_colors {
            m_colors.push(r.color()?);
        }
        modes.push(RemoteMode {
            name: m_name,
            value,
            flags,
            speed_min,
            speed_max,
            brightness_min,
            brightness_max,
            colors_min,
            colors_max,
            speed,
            brightness,
            direction,
            color_mode,
            colors: m_colors,
        });
    }

    let num_zones = usize::from(r.u16()?);
    if num_zones > MAX_ZONES {
        return None;
    }
    let mut best_matrix: Option<(usize, usize, Vec<Option<usize>>)> = None;
    let mut zone_led_offset: usize = 0;
    for _ in 0..num_zones {
        let _z_name = r.str()?;
        let zone_type = r.i32()?;
        let _leds_min = r.u32()?;
        let _leds_max = r.u32()?;
        let zone_leds_count = r.u32()? as usize;
        let matrix_len = usize::from(r.u16()?);
        let matrix_bytes = r.take(matrix_len)?;
        if zone_type == 2 && matrix_bytes.len() >= 8 {
            let rows = u32le(&matrix_bytes[0..4]) as usize;
            let cols = u32le(&matrix_bytes[4..8]) as usize;
            if rows > 0 && cols > 0 && rows <= 256 && cols <= 256 {
                if let Some(cell_count) = rows.checked_mul(cols) {
                    if matrix_bytes.len() >= 8 + cell_count * 4 {
                        let map: Vec<Option<usize>> = (0..cell_count)
                            .map(|i| {
                                let raw = u32le(&matrix_bytes[8 + i * 4..12 + i * 4]);
                                if raw == 0xFFFF_FFFF {
                                    None
                                } else {
                                    zone_led_offset.checked_add(raw as usize)
                                }
                            })
                            .collect();
                        let replace = best_matrix
                            .as_ref()
                            .is_none_or(|(br, bc, _)| rows * cols > br * bc);
                        if replace {
                            best_matrix = Some((rows, cols, map));
                        }
                    }
                }
            }
        }
        zone_led_offset = zone_led_offset.saturating_add(zone_leds_count);
        if ver >= 4 {
            let num_segments = usize::from(r.u16()?);
            if num_segments > MAX_SEGMENTS {
                return None;
            }
            for _ in 0..num_segments {
                let _seg_name = r.str()?;
                let _seg_type = r.i32()?;
                let _start_idx = r.u32()?;
                let _leds_count = r.u32()?;
            }
        }
        if ver >= 5 {
            let _zone_flags = r.u32()?;
        }
    }

    let num_leds = usize::from(r.u16()?);
    if num_leds > MAX_LEDS {
        return None;
    }
    for _ in 0..num_leds {
        let _led_name = r.str()?;
        let _led_value = r.u32()?;
    }

    let num_colors = usize::from(r.u16()?);
    if num_colors > MAX_LEDS {
        return None;
    }
    let mut colors = Vec::with_capacity(num_colors.min(r.0.len() / 4));
    for _ in 0..num_colors {
        colors.push(r.color()?);
    }

    if ver >= 5 {
        let num_alt_names = usize::from(r.u16()?);
        if num_alt_names > MAX_LEDS {
            return None;
        }
        for _ in 0..num_alt_names {
            let _alt = r.str()?;
        }
        let _ctrl_flags = r.u32()?;
    }

    let (grid, matrix_map) = if let Some((rows, cols, mut map)) = best_matrix {
        for slot in &mut map {
            if slot.is_some_and(|idx| idx >= num_leds) {
                *slot = None;
            }
        }
        (Some(crate::api::Grid { rows, cols }), Some(map))
    } else {
        (None, None)
    };

    Some(RemoteController {
        index: 0,
        device_type,
        kind,
        name,
        vendor,
        description,
        version,
        serial,
        location,
        active_mode,
        modes,
        grid,
        matrix_map,
        leds: num_leds,
        colors,
    })
}

#[must_use]
pub fn encode_packet(dev_idx: u32, pkt_id: u32, payload: &[u8]) -> Vec<u8> {
    packet(dev_idx, pkt_id, payload)
}

#[must_use]
pub fn encode_protocol_version(ver: u32) -> Vec<u8> {
    packet(0, ids::REQUEST_PROTOCOL_VERSION, &ver.to_le_bytes())
}

#[must_use]
pub fn encode_client_name(name: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(name.len() + 1);
    payload.extend_from_slice(name.as_bytes());
    payload.push(0);
    packet(0, ids::SET_CLIENT_NAME, &payload)
}

#[must_use]
pub fn encode_controller_count() -> Vec<u8> {
    packet(0, ids::REQUEST_CONTROLLER_COUNT, &[])
}

#[must_use]
pub fn encode_controller_data(dev_idx: u32, ver: u32) -> Vec<u8> {
    if ver >= 1 {
        packet(dev_idx, ids::REQUEST_CONTROLLER_DATA, &ver.to_le_bytes())
    } else {
        packet(dev_idx, ids::REQUEST_CONTROLLER_DATA, &[])
    }
}

#[must_use]
pub fn encode_set_custom_mode(dev_idx: u32) -> Vec<u8> {
    packet(dev_idx, ids::SETCUSTOMMODE, &[])
}

#[must_use]
pub fn encode_update_mode(dev_idx: u32, mode_idx: i32, mode: &RemoteMode, ver: u32) -> Vec<u8> {
    let mut w = W::new();
    w.i32(mode_idx);
    w.str(&mode.name);
    w.i32(mode.value);
    w.u32(mode.flags);
    w.u32(mode.speed_min);
    w.u32(mode.speed_max);
    if ver >= 3 {
        w.u32(mode.brightness_min);
        w.u32(mode.brightness_max);
    }
    w.u32(mode.colors_min);
    w.u32(mode.colors_max);
    w.u32(mode.speed);
    if ver >= 3 {
        w.u32(mode.brightness);
    }
    w.u32(mode.direction);
    w.u32(mode.color_mode);
    w.u16(mode.colors.len() as u16);
    for c in &mode.colors {
        w.color(*c);
    }
    let mut payload = Vec::with_capacity(4 + w.0.len());
    payload.extend_from_slice(&((w.0.len() + 4) as u32).to_le_bytes());
    payload.extend_from_slice(&w.0);
    packet(dev_idx, ids::UPDATEMODE, &payload)
}

#[must_use]
pub fn encode_direct_mode_update(dev_idx: u32, mode_idx: i32, mode: &RemoteMode, ver: u32) -> Vec<u8> {
    let mut direct = mode.clone();
    direct.color_mode = MODE_COLORS_PER_LED;
    encode_update_mode(dev_idx, mode_idx, &direct, ver)
}

#[must_use]
pub fn encode_update_leds(dev_idx: u32, colors: &[Rgb]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(6 + colors.len() * 4);
    let data_size = (6 + colors.len() * 4) as u32;
    payload.extend_from_slice(&data_size.to_le_bytes());
    payload.extend_from_slice(&(colors.len() as u16).to_le_bytes());
    for c in colors {
        payload.extend_from_slice(&[c.0, c.1, c.2, 0]);
    }
    packet(dev_idx, ids::UPDATELEDS, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::SurfaceInfo;
    use crate::arbiter::BlendMode;
    use crate::Kernel;
    use std::collections::HashSet;

    fn kernel_with_kbd() -> Kernel {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Test Board", SurfaceKind::Keyboard, 2, 3));
        k
    }

    /// A connection whose policy paints exactly as sent (`Over`, full strength,
    /// no fade) — the old always-opaque behaviour, so the protocol-shape tests
    /// read literal colours. Policy-driven blend/strength/scope is covered by the
    /// dedicated tests below.
    fn conn(k: &mut Kernel) -> OrgbConn {
        OrgbConn::new(k, PaintPolicy::opaque())
    }

    fn now() -> Instant {
        Instant::now()
    }

    #[test]
    fn version_negotiation_replies_with_ours() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let reply = c.feed(
            &packet(0, ids::REQUEST_PROTOCOL_VERSION, &9u32.to_le_bytes()),
            &mut k,
            now(),
        );
        assert_eq!(&reply[..4], MAGIC);
        assert_eq!(u32le(&reply[8..12]), ids::REQUEST_PROTOCOL_VERSION);
        assert_eq!(u32le(&reply[16..20]), PROTOCOL_VERSION);
        // Client claimed 9; we clamp its recorded version to ours.
        assert_eq!(c.client_version, PROTOCOL_VERSION);
    }

    #[test]
    fn controller_count_and_data_shape() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let reply = c.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, now());
        assert_eq!(u32le(&reply[16..20]), 1);

        // v5 request: block structure sanity.
        let reply =
            c.feed(&packet(0, ids::REQUEST_CONTROLLER_DATA, &5u32.to_le_bytes()), &mut k, now());
        assert_eq!(u32le(&reply[4..8]), 0, "reply mirrors dev_idx");
        let block = &reply[16..];
        let declared = u32le(&block[..4]) as usize;
        assert_eq!(declared, block.len(), "data_size counts the whole block including itself");
        assert_eq!(u32le(&block[4..8]) as i32, 5, "device type KEYBOARD");
        // name: u16 len incl NUL, then bytes ending in NUL.
        let name_len = u16le(&block[8..10]) as usize;
        assert_eq!(&block[10..10 + name_len - 1], b"Test Board");
        assert_eq!(block[10 + name_len - 1], 0);

        // v0 must be shorter than v5 (no vendor, no brightness, no v4/v5 tails).
        let v5_len = block.len();
        let reply0 = c.feed(&packet(0, ids::REQUEST_CONTROLLER_DATA, &[]), &mut k, now());
        let v0_len = reply0.len() - 16;
        assert!(v0_len < v5_len, "v0 {v0_len} should be < v5 {v5_len}");
    }

    #[test]
    fn update_leds_lands_in_the_arbiter() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        // 3 colors (of 6 leds): red green blue; rest stays unclaimed.
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes()); // data_size (server doesn't re-check here)
        payload.extend_from_slice(&3u16.to_le_bytes());
        for c in [[255u8, 0, 0, 0], [0, 255, 0, 0], [0, 0, 255, 0]] {
            payload.extend_from_slice(&c);
        }
        let reply = c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut k, now());
        assert!(reply.is_empty(), "UpdateLeds has no reply");
        let frame = k.resolve("kbd", now()).unwrap();
        assert_eq!(frame[0], Some(Rgb(255, 0, 0)));
        assert_eq!(frame[1], Some(Rgb(0, 255, 0)));
        assert_eq!(frame[2], Some(Rgb(0, 0, 255)));
        assert_eq!(frame[3], None, "short update leaves the tail unclaimed");
    }

    #[test]
    fn single_led_composes_with_the_connection_shadow() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let mut p = Vec::new();
        p.extend_from_slice(&4u32.to_le_bytes()); // led idx
        p.extend_from_slice(&[7, 8, 9, 0]); // color
        c.feed(&packet(0, ids::UPDATESINGLELED, &p), &mut k, now());
        let frame = k.resolve("kbd", now()).unwrap();
        assert_eq!(frame[4], Some(Rgb(7, 8, 9)));
        assert!(frame.iter().enumerate().all(|(i, c)| i == 4 || c.is_none()));

        // A second single-LED update keeps the first (shadow accumulates).
        let mut p = Vec::new();
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&[1, 2, 3, 0]);
        c.feed(&packet(0, ids::UPDATESINGLELED, &p), &mut k, now());
        let frame = k.resolve("kbd", now()).unwrap();
        assert_eq!(frame[4], Some(Rgb(7, 8, 9)));
        assert_eq!(frame[1], Some(Rgb(1, 2, 3)));
    }

    #[test]
    fn single_led_updates_follow_surface_resizes_without_reviving_removed_cells() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let paint = |c: &mut OrgbConn, k: &mut Kernel, idx: u32, color: [u8; 4]| {
            let mut payload = idx.to_le_bytes().to_vec();
            payload.extend_from_slice(&color);
            c.feed(&packet(0, ids::UPDATESINGLELED, &payload), k, now());
        };
        paint(&mut c, &mut k, 4, [7, 8, 9, 0]);

        k.declare(SurfaceInfo::grid("kbd", "Test Board", SurfaceKind::Keyboard, 1, 8));
        paint(&mut c, &mut k, 7, [1, 2, 3, 0]);
        let mut expected = vec![None; 8];
        expected[4] = Some(Rgb(7, 8, 9));
        expected[7] = Some(Rgb(1, 2, 3));
        assert_eq!(k.resolve("kbd", now()).unwrap(), expected);

        k.declare(SurfaceInfo::grid("kbd", "Test Board", SurfaceKind::Keyboard, 1, 2));
        paint(&mut c, &mut k, 1, [10, 20, 30, 0]);
        assert_eq!(k.resolve("kbd", now()).unwrap(), vec![None, Some(Rgb(10, 20, 30))]);

        k.declare(SurfaceInfo::grid("kbd", "Test Board", SurfaceKind::Keyboard, 1, 8));
        paint(&mut c, &mut k, 6, [40, 50, 60, 0]);
        let mut expected = vec![None; 8];
        expected[1] = Some(Rgb(10, 20, 30));
        expected[6] = Some(Rgb(40, 50, 60));
        assert_eq!(k.resolve("kbd", now()).unwrap(), expected);
    }

    #[test]
    fn disconnect_releases_and_base_shows_through() {
        let mut k = kernel_with_kbd();
        // The user's base lighting: pinned green underneath.
        let base_owner = k.next_source();
        k.claim(
            "kbd",
            base_owner,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(Rgb(0, 255, 0)),
            now(),
        )
        .unwrap();

        let mut c = conn(&mut k);
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&6u16.to_le_bytes());
        for _ in 0..6 {
            payload.extend_from_slice(&[255, 0, 0, 0]);
        }
        c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut k, now());
        assert_eq!(k.resolve("kbd", now()).unwrap()[0], Some(Rgb(255, 0, 0)), "client owns");

        c.disconnected(&mut k);
        let frame = k.resolve("kbd", now()).unwrap();
        assert!(
            frame.iter().all(|c| *c == Some(Rgb(0, 255, 0))),
            "base returns after disconnect — the whole thesis, at wire level"
        );
    }

    #[test]
    fn reassert_recovers_a_silent_clients_paint_after_rebirth() {
        // A client names itself, paints the whole board red, then goes SILENT —
        // exactly the set-and-forget config tool the finding is about.
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        c.feed(&packet(0, ids::SET_CLIENT_NAME, b"hass"), &mut k, now());
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&6u16.to_le_bytes());
        for _ in 0..6 {
            payload.extend_from_slice(&[255, 0, 0, 0]);
        }
        c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut k, now());
        assert_eq!(k.resolve("kbd", now()).unwrap()[0], Some(Rgb(255, 0, 0)));

        // Kernel rebirth: a fresh kernel with the surface re-declared but every
        // lease swept (leases are never reborn). The connection survives with its
        // owner id — but a bare reborn kernel shows nothing until it re-claims.
        let mut reborn = kernel_with_kbd();
        assert_eq!(reborn.resolve("kbd", now()).unwrap()[0], None, "reborn kernel starts dark");

        // The idle pump tick reasserts: a silent client's paint returns on its own,
        // and its ownership label is restored on the reborn kernel.
        c.reassert(&mut reborn, now());
        let frame = reborn.resolve("kbd", now()).unwrap();
        assert!(
            frame.iter().all(|cell| *cell == Some(Rgb(255, 0, 0))),
            "silent client's paint recovers after rebirth without fresh traffic"
        );
        assert_eq!(reborn.label_of(c.owner()), Some("hass"), "label restored too");
    }

    #[test]
    fn active_paint_after_rebirth_reclaims_at_full_no_dip() {
        // The active-path twin of the reassert test: a client STREAMING frames when a
        // kernel rebirth sweeps its lease must re-claim at full alpha on its next paint,
        // not fade in from black. With a real fade configured, a 0.0 seed would resolve
        // to nothing on the first frame (below the visible floor); 1.0 snaps back.
        let mut k = kernel_with_kbd();
        let policy = PaintPolicy::new();
        policy.update(BlendMode::Over, 100, 1000, None); // 1s fade — a dip would be visible
        let mut c = OrgbConn::new(&mut k, policy);
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&6u16.to_le_bytes());
        for _ in 0..6 {
            payload.extend_from_slice(&[255, 0, 0, 0]);
        }
        c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut k, now());

        // Kernel rebirth: fresh kernel, surface re-declared, every lease swept.
        let mut reborn = kernel_with_kbd();
        assert_eq!(reborn.resolve("kbd", now()).unwrap()[0], None, "reborn kernel starts dark");

        // The client keeps streaming — the very next paint hits paint()'s inline re-claim.
        let t = now();
        c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut reborn, t);
        let frame = reborn.resolve("kbd", t).unwrap();
        assert_eq!(
            frame[0],
            Some(Rgb(255, 0, 0)),
            "active-path re-claim seeds at full — no dip to black mid-stream"
        );
    }

    #[test]
    fn garbage_before_magic_is_survived() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let mut stream = b"\x00\xffnoise".to_vec();
        stream.extend_from_slice(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]));
        let reply = c.feed(&stream, &mut k, now());
        assert_eq!(u32le(&reply[16..20]), 1, "resynced to magic and served the request");
    }

    #[test]
    fn split_packets_reassemble() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let pkt = packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]);
        let (a, b) = pkt.split_at(7);
        assert!(c.feed(a, &mut k, now()).is_empty(), "half a header yields nothing");
        let reply = c.feed(b, &mut k, now());
        assert_eq!(u32le(&reply[16..20]), 1);
    }

    #[test]
    fn hostile_length_field_is_dropped() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let mut evil = Vec::new();
        evil.extend_from_slice(MAGIC);
        evil.extend_from_slice(&0u32.to_le_bytes());
        evil.extend_from_slice(&ids::UPDATELEDS.to_le_bytes());
        evil.extend_from_slice(&(u32::MAX).to_le_bytes()); // 4GB "payload"
        assert_eq!(c.feed(&evil, &mut k, now()).len(), 0);
        // The connection stays usable afterwards.
        let reply = c.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, now());
        assert_eq!(u32le(&reply[16..20]), 1);
    }

    #[test]
    fn zone_update_targets_the_single_zone_only() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let mk = |zone: u32| {
            let mut p = Vec::new();
            p.extend_from_slice(&0u32.to_le_bytes());
            p.extend_from_slice(&zone.to_le_bytes());
            p.extend_from_slice(&1u16.to_le_bytes());
            p.extend_from_slice(&[9, 9, 9, 0]);
            p
        };
        c.feed(&packet(0, ids::UPDATEZONELEDS, &mk(5)), &mut k, now());
        assert_eq!(k.resolve("kbd", now()).unwrap()[0], None, "unknown zone ignored");
        c.feed(&packet(0, ids::UPDATEZONELEDS, &mk(0)), &mut k, now());
        assert_eq!(k.resolve("kbd", now()).unwrap()[0], Some(Rgb(9, 9, 9)));
    }

    #[test]
    fn profile_and_plugin_lists_are_answered_with_empty_lists() {
        // Audit CRITICAL: openrgb-python's constructor BLOCKS on these two
        // when the negotiated version unlocks them; silence = 10s timeout +
        // OpenRGBDisconnected (and Home Assistant fails with it). The
        // reference server replies even when empty; shape = [u32 size][u16 0].
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        for id in [ids::REQUEST_PROFILE_LIST, ids::REQUEST_PLUGIN_LIST] {
            let reply = c.feed(&packet(0, id, &[]), &mut k, now());
            assert_eq!(u32le(&reply[8..12]), id);
            assert_eq!(u32le(&reply[12..16]), 6, "payload is exactly [u32 6][u16 0]");
            assert_eq!(u32le(&reply[16..20]), 6, "data_size counts itself");
            assert_eq!(u16le(&reply[20..22]), 0, "empty list");
        }
    }

    #[test]
    fn controller_data_reports_the_kernels_resolved_truth() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        // Paint via the protocol, then read the controller back: the colors
        // array must reflect what is actually resolved — truthful State.
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&6u16.to_le_bytes());
        for _ in 0..6 {
            payload.extend_from_slice(&[10, 20, 30, 0]);
        }
        c.feed(&packet(0, ids::UPDATELEDS, &payload), &mut k, now());
        let reply =
            c.feed(&packet(0, ids::REQUEST_CONTROLLER_DATA, &5u32.to_le_bytes()), &mut k, now());
        let block = &reply[16..];
        // The colors array is the last 6*4 bytes before the v5 tail
        // (u16 alt names + u32 flags = 6 bytes).
        let tail = block.len() - 6;
        let colors = &block[tail - 24..tail];
        for i in 0..6 {
            assert_eq!(&colors[i * 4..i * 4 + 4], &[10, 20, 30, 0]);
        }
    }

    /// A whole-board UPDATELEDS payload filling all 6 LEDs with one colour.
    fn fill_board(color: [u8; 4]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&6u16.to_le_bytes());
        for _ in 0..6 {
            payload.extend_from_slice(&color);
        }
        payload
    }

    fn with_base_green(k: &mut Kernel) {
        let base = k.next_source();
        k.claim("kbd", base, band::BASE, LeaseSpec::Pinned, Content::Fill(Rgb(0, 255, 0)), now());
    }

    #[test]
    fn strength_composites_the_paint_over_the_base_at_the_midpoint() {
        // OpenRGB now honours strength: at 50% a red client paint sits halfway
        // over a green base — the policy applies where it never used to.
        let mut k = kernel_with_kbd();
        with_base_green(&mut k);
        let policy = PaintPolicy::new();
        policy.update(BlendMode::Over, 50, 0, None); // Over, half strength, instant
        let mut c = OrgbConn::new(&mut k, policy);
        c.feed(&packet(0, ids::UPDATELEDS, &fill_board([255, 0, 0, 0])), &mut k, now());
        let frame = k.resolve("kbd", now()).unwrap();
        // blend(green, red, 0.5) ≈ (128, 128, 0).
        let Some(Rgb(r, g, b)) = frame[0] else { panic!("expected a composited cell") };
        assert!((120..=135).contains(&r), "red channel near midpoint: {r}");
        assert!((120..=135).contains(&g), "green channel near midpoint: {g}");
        assert_eq!(b, 0);
    }

    #[test]
    fn hotplug_push_fires_once_when_the_surface_list_changes() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);

        // First tick only seeds the fingerprint — connecting isn't a hotplug.
        assert!(c.check_hotplug(&mut k).is_empty(), "first tick must not send");
        // Nothing changed since: still silent.
        assert!(c.check_hotplug(&mut k).is_empty(), "unchanged surfaces stay silent");

        // A surface appears between ticks (the hotplug case).
        k.declare(SurfaceInfo::grid("mouse", "Mouse", SurfaceKind::Mouse, 1, 1));
        let reply = c.check_hotplug(&mut k);
        assert!(!reply.is_empty(), "surface list change must push exactly one packet");
        assert_eq!(&reply[..4], MAGIC);
        assert_eq!(u32le(&reply[8..12]), ids::DEVICE_LIST_UPDATED);
        assert_eq!(u32le(&reply[12..16]), 0, "DEVICE_LIST_UPDATED has a zero-length payload");

        // And it settles back to silent once the new fingerprint is seen.
        assert!(c.check_hotplug(&mut k).is_empty(), "settles after the push");
    }

    #[test]
    fn hotplug_after_enumeration_is_announced_on_the_first_tick() {
        // The bug this guards: the baseline must be fixed when the client ENUMERATES
        // (REQUEST_CONTROLLER_COUNT), not lazily on the first idle tick. Otherwise a
        // hotplug landing between enumeration and that first tick is swallowed by the
        // seed and the client keeps stale controller indices until some later change.
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);

        // Client enumerates: this fixes the baseline at the 1 surface it just read.
        let reply = c.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, now());
        assert_eq!(u32le(&reply[16..20]), 1, "one surface enumerated");

        // A surface hotplugs BEFORE any idle tick has run.
        k.declare(SurfaceInfo::grid("mouse", "Mouse", SurfaceKind::Mouse, 1, 1));

        // The very first check must announce it — no seed-only swallow.
        let hp = c.check_hotplug(&mut k);
        assert!(!hp.is_empty(), "a hotplug after enumeration must be announced immediately");
        assert_eq!(u32le(&hp[8..12]), ids::DEVICE_LIST_UPDATED);
        assert!(c.check_hotplug(&mut k).is_empty(), "settles after the push");
    }

    #[test]
    fn device_disable_lets_the_base_show_through() {
        // Scope excludes this surface: the OpenRGB paint is gated off (it never
        // was before), and the base shows.
        let mut k = kernel_with_kbd();
        with_base_green(&mut k);
        let policy = PaintPolicy::new();
        policy.update(BlendMode::Over, 100, 0, Some(HashSet::from(["other".to_string()])));
        let mut c = OrgbConn::new(&mut k, policy);
        c.feed(&packet(0, ids::UPDATELEDS, &fill_board([255, 0, 0, 0])), &mut k, now());
        let frame = k.resolve("kbd", now()).unwrap();
        assert!(frame.iter().all(|c| *c == Some(Rgb(0, 255, 0))), "disallowed surface: base shows through");
    }

    // ── Property harness: feed() is documented as a pure per-connection state
    // machine, built exactly for this kind of replay/fuzz testing. ─────────

    use proptest::prelude::*;

    /// Splits `bytes` at `points` (each reduced mod `len+1`, then sorted and
    /// deduped into monotonic boundaries) into the chunks a chopped `feed()`
    /// sequence would see.
    fn split_chunks(bytes: &[u8], raw_points: &[usize]) -> Vec<Vec<u8>> {
        let len = bytes.len();
        let mut points: Vec<usize> = raw_points.iter().map(|p| p % (len + 1)).collect();
        points.sort_unstable();
        points.dedup();
        let mut chunks = Vec::with_capacity(points.len() + 1);
        let mut prev = 0;
        for p in points {
            chunks.push(bytes[prev..p].to_vec());
            prev = p;
        }
        chunks.push(bytes[prev..].to_vec());
        chunks
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        /// Arbitrary bytes (whole and arbitrarily chopped) never panic feed(), and
        /// packet fragmentation is semantically neutral: reply bytes and the
        /// resolved arbiter state must be identical whichever way the same bytes
        /// arrive. `now` is held fixed across both branches — this compares two
        /// deliveries of the SAME instant, not a real-time window.
        #[test]
        fn feed_never_panics_and_chopping_is_neutral(
            bytes in proptest::collection::vec(any::<u8>(), 0..4096),
            raw_points in proptest::collection::vec(any::<usize>(), 0..12),
        ) {
            let t = now();

            let mut k1 = kernel_with_kbd();
            let mut c1 = conn(&mut k1);
            let one_shot_reply = c1.feed(&bytes, &mut k1, t);

            let mut k2 = kernel_with_kbd();
            let mut c2 = conn(&mut k2);
            let mut chopped_reply = Vec::new();
            for chunk in split_chunks(&bytes, &raw_points) {
                chopped_reply.extend(c2.feed(&chunk, &mut k2, t));
            }

            prop_assert_eq!(one_shot_reply, chopped_reply, "fragmentation must not change the reply stream");
            prop_assert_eq!(k1.resolve("kbd", t), k2.resolve("kbd", t), "fragmentation must not change resolved state");
        }

        /// Well-formed packets with proptest-chosen bytes corrupted never panic,
        /// and the connection either services the (possibly now-garbage) frame or
        /// resyncs — either way it stays serviceable for the next well-formed
        /// packet fed right after.
        #[test]
        fn valid_packets_with_random_corruption_never_panic(
            which in 0..4u8,
            corrupt_positions in proptest::collection::vec(any::<usize>(), 0..16),
            corrupt_bytes in proptest::collection::vec(any::<u8>(), 0..16),
        ) {
            let base = match which {
                0 => packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]),
                1 => packet(0, ids::REQUEST_CONTROLLER_DATA, &5u32.to_le_bytes()),
                2 => packet(0, ids::UPDATELEDS, &fill_board([1, 2, 3, 0])),
                _ => {
                    let mut p = Vec::new();
                    p.extend_from_slice(&0u32.to_le_bytes()); // led idx
                    p.extend_from_slice(&[4, 5, 6, 0]); // color
                    packet(0, ids::UPDATESINGLELED, &p)
                }
            };
            let mut corrupted = base;
            let n = corrupted.len();
            // The 4-byte header LENGTH field lives at offset 12..16 (magic[0..4] dev[4..8]
            // cmd[8..12] size[12..16] — see `packet`). Corruption there is a DIFFERENT case from
            // corruption anywhere else: an inflated length makes the parser (correctly, for a
            // length-prefixed protocol) buffer the bytes that follow as THAT packet's payload up to
            // MAX_PAYLOAD — it cannot magic-resync mid-declared-payload, so the immediately-following
            // request is consumed as payload rather than serviced. That bounded over-buffer is
            // intentional, not a wedge. So: `feed` must never PANIC on any corruption (checked
            // below over every position), but the stronger "resyncs on the very next request" only
            // holds when the length field itself survived.
            let mut hit_length = false;
            for (pos, b) in corrupt_positions.iter().zip(corrupt_bytes.iter()) {
                let idx = pos % n;
                if (12..16).contains(&idx) {
                    hit_length = true;
                }
                corrupted[idx] = *b;
            }

            let mut k = kernel_with_kbd();
            let mut c = conn(&mut k);
            let t = now();
            let _ = c.feed(&corrupted, &mut k, t); // must not panic on ANY corruption

            // Serviced or resynced: a well-formed request right after must still work — provided the
            // corruption didn't inflate the declared length (see above).
            let reply = c.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, t);
            if !hit_length {
                prop_assert!(!reply.is_empty(), "connection recovers after corrupted input");
                prop_assert_eq!(&reply[..4], MAGIC);
                prop_assert_eq!(u32le(&reply[16..20]), 1);
            }
        }

        /// Garbage that never contains the magic, followed by a valid packet: the
        /// valid packet still gets serviced (the resync-hunt-for-magic behaviour).
        #[test]
        fn magic_resync_after_garbage_prefix(
            garbage in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            prop_assume!(garbage.windows(4).all(|w| w != MAGIC));
            let mut k = kernel_with_kbd();
            let mut c = conn(&mut k);
            let mut stream = garbage;
            stream.extend_from_slice(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]));
            let reply = c.feed(&stream, &mut k, now());
            prop_assert_eq!(&reply[..4], MAGIC);
            prop_assert_eq!(u32le(&reply[16..20]), 1, "resynced past garbage and served the request");
        }
    }

    #[test]
    fn pipelined_packet_flood_is_capped_and_connection_recovers() {
        let mut k = kernel_with_kbd();
        let mut c = conn(&mut k);
        let t = now();
        let query = packet(0, ids::REQUEST_CONTROLLER_DATA, &0u32.to_le_bytes());
        let flood_count = MAX_FRAMES_PER_FEED + 500;
        let mut stream = Vec::with_capacity(flood_count * query.len());
        for _ in 0..flood_count {
            stream.extend_from_slice(&query);
        }
        let reply = c.feed(&stream, &mut k, t);
        assert!(reply.len() <= MAX_REPLY_BYTES_PER_FEED + query.len() * 128);
        // After dropping an over-limit flood, the connection remains clean for normal traffic.
        let ok_reply = c.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, t);
        assert_eq!(&ok_reply[..4], MAGIC);
        assert_eq!(u32le(&ok_reply[16..20]), 1);
    }

    #[test]
    fn direct_mode_selection_requires_per_led_flag_and_avoids_automatic_save() {
        let mode = |name: &str, flags: u32, color_mode: u32| RemoteMode {
            name: name.into(),
            value: 0,
            flags,
            speed_min: 0,
            speed_max: 0,
            brightness_min: 0,
            brightness_max: 0,
            colors_min: 0,
            colors_max: 0,
            speed: 0,
            brightness: 0,
            direction: 0,
            color_mode,
            colors: Vec::new(),
        };
        let mut ctrl = RemoteController {
            index: 0,
            device_type: 5,
            kind: SurfaceKind::Keyboard,
            name: "Board".into(),
            vendor: "Vendor".into(),
            description: "Desc".into(),
            version: "1".into(),
            serial: "S".into(),
            location: "L".into(),
            active_mode: 0,
            modes: vec![
                mode("Custom", 0, MODE_COLORS_PER_LED),
                mode("Direct", MODE_FLAG_HAS_PER_LED_COLOR | MODE_FLAG_AUTOMATIC_SAVE, MODE_COLORS_PER_LED),
                mode("Direct", MODE_FLAG_HAS_PER_LED_COLOR, 2),
            ],
            grid: None,
            matrix_map: None,
            leds: 2,
            colors: vec![Rgb(0, 0, 0); 2],
        };
        assert_eq!(ctrl.direct_mode_index(), Some(2), "avoids non-per-LED and AUTOMATIC_SAVE modes");

        ctrl.modes = vec![mode("Direct", 0, 1)];
        assert_eq!(ctrl.direct_mode_index(), None, "never selects mode without HAS_PER_LED_COLOR");
    }

    #[test]
    fn parse_controller_decodes_multizone_sparse_matrix_with_holes() {
        let mut b = W::new();
        b.i32(5); // Keyboard
        b.str("Sparse");
        b.str("Corsair");
        b.str("Desc");
        b.str("1.0");
        b.str("SN");
        b.str("HID-1");
        b.u16(0); // modes
        b.i32(0); // active_mode
        b.u16(2); // zones: 2-LED linear strip + 2x2 matrix with 1 hole (3 LEDs)
        // Zone 0: linear 2 LEDs
        b.str("Strip");
        b.i32(1);
        b.u32(2);
        b.u32(2);
        b.u32(2);
        b.u16(0);
        b.u16(0);
        b.u32(0);
        // Zone 1: matrix 2x2 holding 3 LEDs + hole at (0, 1)
        b.str("Keys");
        b.i32(2);
        b.u32(3);
        b.u32(3);
        b.u32(3);
        b.u16((8 + 4 * 4) as u16);
        b.u32(2);
        b.u32(2);
        b.u32(0);
        b.u32(0xFFFF_FFFF);
        b.u32(1);
        b.u32(2);
        b.u16(0);
        b.u32(0);
        // LEDs: 5 total (2 strip + 3 keys)
        b.u16(5);
        for i in 0..5u32 {
            b.str(&format!("LED {i}"));
            b.u32(i);
        }
        b.u16(5);
        for _ in 0..5 {
            b.color(Rgb(0, 0, 0));
        }
        b.u16(0);
        b.u32(1);

        let mut payload = Vec::with_capacity(4 + b.0.len());
        payload.extend_from_slice(&((b.0.len() + 4) as u32).to_le_bytes());
        payload.extend_from_slice(&b.0);

        let parsed = parse_controller(&payload, 5).expect("parse sparse multizone");
        let info = parsed.to_surface_info();
        assert_eq!(info.grid, Some(crate::api::Grid { rows: 2, cols: 2 }));
        assert_eq!(info.led_at(0, 0), Some(2));
        assert_eq!(info.led_at(0, 1), None);
        assert_eq!(info.led_at(1, 0), Some(3));
        assert_eq!(info.led_at(1, 1), Some(4));
    }
}
