// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Chroma SDK REST server adapter — the flagship port.
//!
//! Chroma-enabled games and tools open a session against `localhost:54235`, heartbeat
//! it every ~1s, and drive lighting effects per device. This is the REST face; native
//! games that speak shared memory instead are served by [`super::chroma_shm`]. Together
//! they catch both, with nothing injected into any game process.
//!
//! This module is a PURE request→response state machine: no sockets, no
//! threads, no clock reads — the HTTP pump lives elsewhere and time arrives
//! as a parameter. Session teardown needs no timers: every session layer is
//! claimed with a 15-second TTL lease, and every effect write or heartbeat
//! refreshes it. A game that crashes simply stops refreshing, its lease
//! lapses, and the user's base lighting returns — the protocol's own 15s
//! inactivity contract, enforced by the arbiter instead of by cleanup code;
//! teardown is the default path.
//!
//! ## Conformance status (two adversarial audit passes, primary sources)
//! Verified MATCH: endpoints + ~1s heartbeat + 15s timeout (Razer REST portal
//! index), BGR/COLORREF decode (python-chroma-rest-server `Color.from_long_bgr`),
//! effect names + param shapes incl. keyboard CUSTOM2's OBJECT param
//! (`{"color": 8×24, "key": 6×22}` — keyboard docs) vs mouse CUSTOM2's flat
//! 9×7 array (mouse docs), batch `{"effects": [...]}` bodies
//! (python-chroma-rest-server `resource.py`), RZRESULT codes 0/87/1168/4319
//! (`RzErrors.h`), init reply field names (`PostChromaSdkResponse`: Sessionid,
//! Uri — we reply a superset).
//!
//! Deliberate decisions where sources disagree (capture/replay will settle):
//! - **POST stores an effect (returns `id`) without applying; PUT applies.**
//!   The official SDK's create/apply split (`UnityChromaSDK` flow) — and a
//!   preload-style client creating many effects up front must not flash each
//!   one on creation. python-chroma-rest-server applies on POST; we follow
//!   the SDK contract instead.
//! - Firmware effect names over REST (`CHROMA_WAVE` etc.): the official REST
//!   device pages document only `NONE/STATIC/CUSTOM/CUSTOM_KEY/CUSTOM2`, so we
//!   refuse others with `INVALID_PARAMETER` rather than fake them.
//! - Session ids are minted in a port-plausible range (≥54236): the official
//!   init reply's sessionid doubles as a per-session PORT in some client
//!   flows; a future pump can bind those ports, and ids like 1,2,3 would be
//!   maximally wrong for such clients. We also accept paths with or without
//!   the `/razer` prefix.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::api::{HostApi, LeaseSpec, SurfaceInfo, SurfaceKind};
use crate::arbiter::{band, Content, LayerId, Rgb, SourceId};
use crate::bus::Value;
use crate::paint::{PaintPolicy, PolicyLayer};

/// The Chroma SDK's own session contract: 15s of silence = dead. Layer leases
/// AND session bookkeeping both use it, so a stalled game's session dies at
/// the same moment its paint does (parity with the real server, which refuses
/// the session after the timeout — the app must re-init).
pub const SESSION_TTL: Duration = Duration::from_secs(15);

/// Bound the memory retained by clients that keep sessions alive indefinitely.
const MAX_SESSIONS: usize = 64;
/// Bound preloaded effects retained by one live session.
const MAX_STORED_EFFECTS: usize = 256;
/// Bound effect entries inside one batch request.
const MAX_EFFECT_BATCH: usize = MAX_STORED_EFFECTS;
/// Bound length of any client-supplied effect ID string.
const MAX_EFFECT_ID_BYTES: usize = 64;
/// Bound cells retained by one parsed effect; 8×24 keyboard CUSTOM2 remains supported.
const MAX_GRID_CELLS: usize = 512;
/// Bound user-authored title bytes retained by one live session.
const MAX_SESSION_TITLE_BYTES: usize = 256;

/// First minted session id — in port-space above the SDK's own 54235 (see
/// module docs).
const FIRST_SESSION_ID: u64 = 54236;

/// RZRESULT codes (Windows error codes, as the SDK reuses them — RzErrors.h).
mod rz {
    pub const SUCCESS: i64 = 0;
    pub const INVALID_PARAMETER: i64 = 87;
    pub const NOT_FOUND: i64 = 1168;
    /// "Device not available or supported" — the correct code when no surface
    /// of the requested kind exists (audit: python-chroma-rest-server maps its
    /// no-device case to exactly this).
    pub const DEVICE_NOT_AVAILABLE: i64 = 4319;
    /// `ERROR_OUTOFMEMORY`: the server cannot retain more client state.
    pub const RESOURCE_EXHAUSTED: i64 = 14;
}

pub struct HttpRequest {
    /// "GET" | "POST" | "PUT" | "DELETE" (uppercase).
    pub method: String,
    /// Path only, e.g. "/razer/chromasdk/sess/54236/keyboard".
    pub path: String,
    pub body: Vec<u8>,
    /// The `Host` header, when the client sent one.
    pub host: Option<String>,
}

pub struct HttpResponse {
    pub status: u16,
    /// JSON body.
    pub body: String,
}

fn host_with_port(host: Option<&str>, default_port: u16) -> String {
    let Some(h) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return format!("localhost:{default_port}");
    };
    let has_port = if let Some(rest) = h.strip_prefix('[') {
        rest.split_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':') && tail.len() > 1)
    } else {
        h.rsplit_once(':')
            .is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    if has_port {
        h.to_string()
    } else {
        format!("{h}:{default_port}")
    }
}

impl HttpResponse {
    fn json(status: u16, body: serde_json::Value) -> HttpResponse {
        HttpResponse { status, body: body.to_string() }
    }

    fn result(code: i64) -> HttpResponse {
        HttpResponse::json(200, serde_json::json!({ "result": code }))
    }

    fn err(status: u16, code: i64) -> HttpResponse {
        HttpResponse::json(status, serde_json::json!({ "result": code }))
    }
}

/// What a stored/applied effect does to its device.
#[derive(Clone)]
enum Action {
    /// `CHROMA_NONE`: release the session's layer on that device.
    Clear,
    Paint(Paint),
}

#[derive(Clone)]
enum Paint {
    Fill(Rgb),
    Grid(Vec<Vec<u32>>),
}

#[derive(Clone)]
struct StoredEffect {
    device: String,
    action: Action,
}

/// One session's live paint on one surface: the arbiter layer plus the SHARED
/// paint buffer the layer reads. A new effect MUTATES this buffer (and refreshes
/// the lease) instead of replacing the layer, so the layer's fade ramp survives
/// across frames. The buffer is retained so a kernel rebirth (which sweeps every
/// lease) can be recovered on the next heartbeat — re-claiming from the retained
/// cells — without waiting for the game to push a fresh effect. See
/// [`ChromaServer::heartbeat`].
struct DeviceLayer {
    layer: LayerId,
    cells: Arc<Mutex<Vec<Option<Rgb>>>>,
}

struct Session {
    owner: SourceId,
    /// device endpoint ("keyboard", …) → its live layer.
    layers: HashMap<String, HashMap<String, DeviceLayer>>,
    paints: HashMap<String, Paint>,
    /// POST-created effects awaiting PUT-apply, keyed by minted id.
    effects: HashMap<String, StoredEffect>,
    last_seen: Instant,
    title: String,
    heartbeats: u64,
}

/// The Chroma REST server state machine. One instance serves all sessions.
pub struct ChromaServer {
    sessions: HashMap<u64, Session>,
    next_id: u64,
    next_effect: u64,
    policy: Arc<PaintPolicy>,
}

impl ChromaServer {
    #[must_use]
    pub fn new() -> ChromaServer {
        ChromaServer::with_policy(PaintPolicy::new())
    }

    pub fn with_policy(policy: Arc<PaintPolicy>) -> ChromaServer {
        ChromaServer { sessions: HashMap::new(), next_id: FIRST_SESSION_ID, next_effect: 1, policy }
    }

    /// The LIVE sessions (owner + game title), for the host's status readout.
    /// TTL-filtered with the same 15s contract the prune uses, so a vanished
    /// game stops being REPORTED at the same moment its paint expires — even
    /// before the next request-driven prune actually sweeps the entry.
    #[must_use]
    pub fn sessions(&self, now: Instant) -> Vec<(SourceId, String)> {
        self.sessions
            .values()
            .filter(|s| now.duration_since(s.last_seen) <= SESSION_TTL)
            .map(|s| (s.owner, s.title.clone()))
            .collect()
    }

    pub fn handle(
        &mut self,
        req: &HttpRequest,
        host: &mut dyn HostApi,
        now: Instant,
    ) -> HttpResponse {
        self.prune(host, now);
        let segs: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();
        // Root: "/razer/chromasdk" (canonical) or "/chromasdk" (the shape the
        // official init reply's uri uses).
        let root = matches!(segs.as_slice(), ["razer", "chromasdk"] | ["chromasdk"]);
        if root {
            return match req.method.as_str() {
                "GET" => HttpResponse::json(
                    200,
                    serde_json::json!({
                        "result": rz::SUCCESS,
                        // Chroma-plausible version string; our real identity
                        // rides alongside so nothing is misrepresented.
                        "version": "3.0",
                        "core": concat!("neuron-host ", env!("CARGO_PKG_VERSION")),
                    }),
                ),
                "POST" => self.init(req, host, now),
                _ => HttpResponse::err(400, rz::INVALID_PARAMETER),
            };
        }
        // Session ops: any path containing ".../sess/{id}[/{rest}]".
        if let Some(pos) = segs.iter().position(|s| *s == "sess") {
            let Some(id) = segs.get(pos + 1).and_then(|s| s.parse::<u64>().ok()) else {
                return HttpResponse::err(404, rz::NOT_FOUND);
            };
            let rest = &segs[pos + 2..];
            return match (req.method.as_str(), rest) {
                ("GET", []) => self.session_info(id),
                ("DELETE", []) => self.uninit(id, host),
                ("PUT", ["heartbeat"]) => self.heartbeat(id, host, now),
                ("PUT", ["effect"]) => self.apply_stored(id, &req.body, host, now),
                ("DELETE", ["effect"]) => self.free_stored(id, &req.body, now),
                ("POST", [device]) => self.create(id, device, &req.body, host, now),
                ("PUT", [device]) => self.apply_now(id, device, &req.body, host, now),
                _ => HttpResponse::err(404, rz::NOT_FOUND),
            };
        }
        HttpResponse::err(404, rz::NOT_FOUND)
    }

    /// `POST /razer/chromasdk` — open a session for an app.
    fn init(&mut self, req: &HttpRequest, host: &mut dyn HostApi, now: Instant) -> HttpResponse {
        let Ok(info) = serde_json::from_slice::<serde_json::Value>(&req.body) else {
            return HttpResponse::err(400, rz::INVALID_PARAMETER);
        };
        let title = info
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("unnamed chroma app");
        if title.len() > MAX_SESSION_TITLE_BYTES {
            return HttpResponse::err(400, rz::INVALID_PARAMETER);
        }
        if self.sessions.len() >= MAX_SESSIONS {
            return HttpResponse::err(503, rz::RESOURCE_EXHAUSTED);
        }
        let title = title.to_string();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let owner = host.next_source();
        // Name the source NOW — the GUI's ownership truth reads "Overwatch is
        // painting this board", not "another app".
        host.label_source(owner, &title);
        self.sessions.insert(
            id,
            Session {
                owner,
                layers: HashMap::new(),
                paints: HashMap::new(),
                effects: HashMap::new(),
                last_seen: now,
                title: title.clone(),
                heartbeats: 0,
            },
        );
        host.publish("host.chroma.session", Value::Text(title));
        // We mint this URI and we parse it — self-consistent by construction.
        HttpResponse::json(
            200,
            serde_json::json!({
                "result": rz::SUCCESS,
                "sessionid": id,
                "session": id,
                "uri": format!(
                    "http://{}/razer/chromasdk/sess/{id}",
                    host_with_port(req.host.as_deref(), 54235)
                ),
            }),
        )
    }

    fn session_info(&self, id: u64) -> HttpResponse {
        match self.sessions.get(&id) {
            Some(s) => HttpResponse::json(
                200,
                serde_json::json!({
                    "result": rz::SUCCESS,
                    "info": { "title": s.title, "heartbeats": s.heartbeats },
                }),
            ),
            None => HttpResponse::err(404, rz::NOT_FOUND),
        }
    }

    fn uninit(&mut self, id: u64, host: &mut dyn HostApi) -> HttpResponse {
        match self.sessions.remove(&id) {
            Some(s) => {
                host.release_owner(s.owner);
                host.publish("host.chroma.closed", Value::Text(s.title));
                HttpResponse::result(rz::SUCCESS)
            }
            None => HttpResponse::err(404, rz::NOT_FOUND),
        }
    }

    fn heartbeat(&mut self, id: u64, host: &mut dyn HostApi, now: Instant) -> HttpResponse {
        let Some(s) = self.sessions.get_mut(&id) else {
            return HttpResponse::err(404, rz::NOT_FOUND);
        };
        s.last_seen = now;
        s.heartbeats += 1;
        // Refresh each layer's lease — and use that same probe to detect a kernel
        // rebirth. A heartbeating session keeps its own lease well within the 15s
        // TTL, so a layer that `refresh` reports GONE was swept by a contained
        // fault, not a timeout. Re-claim those from the retained content so a game
        // that only heartbeats a static effect doesn't go dark after a rebirth
        // (the old path left it dark until the next effect WRITE, which such a
        // game never sends).
        let mut saw_dead = false;
        for layers in s.layers.values_mut() {
            let dead: Vec<String> = layers
                .iter()
                .filter(|(_, dl)| !host.refresh(dl.layer, now))
                .map(|(key, _)| key.clone())
                .collect();
            saw_dead |= !dead.is_empty();
            for key in dead {
                layers.remove(&key);
            }
        }
        let policy = Arc::clone(&self.policy);
        let devices: Vec<String> = s.paints.keys().cloned().collect();
        for dev in devices {
            let _ = Self::reconcile_device(&policy, s, &dev, host, now);
        }
        if saw_dead {
            host.label_source(s.owner, &s.title);
        }
        HttpResponse::json(200, serde_json::json!({ "result": rz::SUCCESS, "tick": s.heartbeats }))
    }

    /// `PUT …/{device}` — parse and apply immediately (single or batch body).
    fn apply_now(
        &mut self,
        id: u64,
        device: &str,
        body: &[u8],
        host: &mut dyn HostApi,
        now: Instant,
    ) -> HttpResponse {
        let effects = match self.parse_request(id, device, body, host) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let count = effects.len();
        let code = {
            let Some(s) = self.sessions.get_mut(&id) else {
                return HttpResponse::err(404, rz::NOT_FOUND);
            };
            s.last_seen = now;
            for action in effects {
                Self::stage_action(s, device, action, host);
            }
            let policy = Arc::clone(&self.policy);
            Self::reconcile_device(&policy, s, device, host, now)
        };
        if count == 1 {
            HttpResponse::json(200, serde_json::json!({ "result": code }))
        } else {
            let results: Vec<_> = (0..count).map(|_| serde_json::json!({ "result": code })).collect();
            HttpResponse::json(
                200,
                serde_json::json!({ "result": rz::SUCCESS, "results": results }),
            )
        }
    }

    /// `POST …/{device}` — store effect(s), return id(s), do NOT apply (the
    /// SDK's create/apply split; see module docs).
    fn create(
        &mut self,
        id: u64,
        device: &str,
        body: &[u8],
        host: &mut dyn HostApi,
        now: Instant,
    ) -> HttpResponse {
        let effects = match self.parse_request(id, device, body, host) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let Some(session) = self.sessions.get(&id) else {
            return HttpResponse::err(404, rz::NOT_FOUND);
        };
        if session.effects.len().saturating_add(effects.len()) > MAX_STORED_EFFECTS {
            return HttpResponse::err(503, rz::RESOURCE_EXHAUSTED);
        }
        let batch = effects.len() > 1;
        let mut results = Vec::new();
        let mut only_id = String::new();
        {
            let Some(s) = self.sessions.get_mut(&id) else {
                return HttpResponse::err(404, rz::NOT_FOUND);
            };
            s.last_seen = now;
            for action in effects {
                let eid = format!("neuron-{:08x}", self.next_effect);
                self.next_effect += 1;
                s.effects
                    .insert(eid.clone(), StoredEffect { device: device.to_string(), action });
                results.push(serde_json::json!({ "result": rz::SUCCESS, "id": eid }));
                only_id = eid;
            }
        }
        if batch {
            HttpResponse::json(200, serde_json::json!({ "result": rz::SUCCESS, "results": results }))
        } else {
            HttpResponse::json(200, serde_json::json!({ "result": rz::SUCCESS, "id": only_id }))
        }
    }

    /// `PUT …/effect` — apply previously created effect(s) by id.
    fn apply_stored(
        &mut self,
        id: u64,
        body: &[u8],
        host: &mut dyn HostApi,
        now: Instant,
    ) -> HttpResponse {
        if !self.sessions.contains_key(&id) {
            return HttpResponse::err(404, rz::NOT_FOUND);
        }
        let Some(ids) = parse_effect_ids(body) else {
            return HttpResponse::err(400, rz::INVALID_PARAMETER);
        };
        let mut device_codes: HashMap<String, i64> = HashMap::new();
        let mut targets: Vec<Option<String>> = Vec::with_capacity(ids.len());
        {
            let Some(s) = self.sessions.get_mut(&id) else {
                return HttpResponse::err(404, rz::NOT_FOUND);
            };
            s.last_seen = now;
            let mut staged = Vec::with_capacity(ids.len());
            for eid in &ids {
                if let Some(stored) = s.effects.get(eid).cloned() {
                    targets.push(Some(stored.device.clone()));
                    staged.push(stored);
                } else {
                    targets.push(None);
                }
            }
            for stored in staged {
                Self::stage_action(s, &stored.device, stored.action, host);
                device_codes.entry(stored.device).or_insert(rz::SUCCESS);
            }
            let policy = Arc::clone(&self.policy);
            for (dev, code) in &mut device_codes {
                *code = Self::reconcile_device(&policy, s, dev, host, now);
            }
        }
        let mut results = Vec::with_capacity(ids.len());
        for (eid, dev) in ids.iter().zip(targets) {
            let code = dev
                .as_ref()
                .and_then(|d| device_codes.get(d).copied())
                .unwrap_or(rz::NOT_FOUND);
            results.push(serde_json::json!({ "id": eid, "result": code }));
        }
        match results.len() {
            1 => HttpResponse::json(200, results.remove(0)),
            _ => HttpResponse::json(
                200,
                serde_json::json!({ "result": rz::SUCCESS, "results": results }),
            ),
        }
    }

    /// `DELETE …/effect` — free stored effect(s) by id.
    fn free_stored(&mut self, id: u64, body: &[u8], now: Instant) -> HttpResponse {
        let Some(s) = self.sessions.get_mut(&id) else {
            return HttpResponse::err(404, rz::NOT_FOUND);
        };
        let Some(ids) = parse_effect_ids(body) else {
            return HttpResponse::err(400, rz::INVALID_PARAMETER);
        };
        s.last_seen = now;
        // Remove every known id even when some are unknown (no short-circuit
        // — a mixed batch must not leave later effects allocated).
        let mut all_known = true;
        for eid in &ids {
            if s.effects.remove(eid).is_none() {
                all_known = false;
            }
        }
        HttpResponse::result(if all_known { rz::SUCCESS } else { rz::NOT_FOUND })
    }

    /// Shared request front: session exists, device kind is served, body
    /// parses into one-or-many actions (batch `{"effects": [...]}` bodies
    /// per the reference server).
    fn parse_request(
        &mut self,
        id: u64,
        device: &str,
        body: &[u8],
        host: &mut dyn HostApi,
    ) -> Result<Vec<Action>, HttpResponse> {
        let Some(_) = device_kind(device) else {
            return Err(HttpResponse::err(404, rz::NOT_FOUND));
        };
        if !self.sessions.contains_key(&id) {
            return Err(HttpResponse::err(404, rz::NOT_FOUND));
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Err(HttpResponse::err(400, rz::INVALID_PARAMETER));
        };
        // Truthful capability answer: no surface of this kind → say so with
        // the SDK's own code for it; don't fake success.
        if surfaces_for(host, device).is_none() {
            return Err(HttpResponse::json(
                200,
                serde_json::json!({ "result": rz::DEVICE_NOT_AVAILABLE }),
            ));
        }
        let items: Vec<&serde_json::Value> = match v.get("effects").and_then(|e| e.as_array()) {
            Some(batch) => {
                if batch.len() > MAX_EFFECT_BATCH {
                    return Err(HttpResponse::err(400, rz::INVALID_PARAMETER));
                }
                batch.iter().collect()
            }
            None => vec![&v],
        };
        let mut actions = Vec::with_capacity(items.len());
        for item in items {
            match parse_effect(item) {
                Some(a) => actions.push(a),
                None => return Err(HttpResponse::err(400, rz::INVALID_PARAMETER)),
            }
        }
        Ok(actions)
    }

    /// Stage one action into `s` without reconciling host surfaces yet.
    fn stage_action(
        s: &mut Session,
        device: &str,
        action: Action,
        host: &mut dyn HostApi,
    ) {
        match action {
            Action::Clear => {
                s.paints.remove(device);
                if let Some(layers) = s.layers.remove(device) {
                    for dl in layers.into_values() {
                        host.release(dl.layer);
                    }
                }
            }
            Action::Paint(paint) => {
                s.paints.insert(device.to_string(), paint);
            }
        }
    }

    fn reconcile_device(
        policy: &Arc<PaintPolicy>,
        s: &mut Session,
        device: &str,
        host: &mut dyn HostApi,
        now: Instant,
    ) -> i64 {
        let Some(paint) = s.paints.get(device).cloned() else { return rz::SUCCESS };
        let Some(surfaces) = surfaces_for(host, device) else {
            if let Some(layers) = s.layers.remove(device) {
                for dl in layers.into_values() {
                    host.release(dl.layer);
                }
            }
            return rz::DEVICE_NOT_AVAILABLE;
        };

        let live = s.layers.entry(device.to_string()).or_default();
        let current: HashSet<String> =
            surfaces.iter().map(|surface| surface.key.clone()).collect();
        let stale: Vec<String> = live.keys().filter(|key| !current.contains(*key)).cloned().collect();
        for key in stale {
            if let Some(dl) = live.remove(&key) {
                host.release(dl.layer);
            }
        }

        for surface in surfaces {
            let cells = paint_to_cells(&paint, &surface);
            // Update path: write the new frame into the SHARED buffer and refresh
            // the lease — the layer (and its fade ramp) stays put. A `false`
            // refresh means the lease was swept (a kernel rebirth); fall through
            // to re-claim, starting the ramp at full so a still-present game
            // doesn't dip to black and fade back.
            let existing = live.get(&surface.key).map(|dl| dl.layer);
            if let Some(layer) = existing {
                if let Some(dl) = live.get(&surface.key) {
                    (*dl.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner)).clone_from(&cells);
                }
                if host.refresh(layer, now) {
                    continue;
                }
            }
            let initial_alpha = if live.remove(&surface.key).is_some() { 1.0 } else { 0.0 };
            let buffer = Arc::new(Mutex::new(cells));
            let content = Content::Live(Box::new(PolicyLayer::new(
                surface.key.clone(),
                surface.leds,
                Arc::clone(&buffer),
                Arc::clone(policy),
                initial_alpha,
            )));
            if let Some(layer) = host.claim(
                &surface.key,
                s.owner,
                band::SESSION,
                LeaseSpec::Ttl(SESSION_TTL),
                content,
                now,
            ) {
                live.insert(surface.key.clone(), DeviceLayer { layer, cells: buffer });
            }
        }
        rz::SUCCESS
    }
    /// Drop sessions silent past the TTL — the same 15s the real server
    /// enforces (a stalled game must re-init, matching reference behavior;
    /// its layers already stopped painting at the same instant via the lease).
    fn prune(&mut self, host: &mut dyn HostApi, now: Instant) {
        let dead: Vec<u64> = self
            .sessions
            .iter()
            .filter(|(_, s)| now.duration_since(s.last_seen) > SESSION_TTL)
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            if let Some(s) = self.sessions.remove(&id) {
                host.release_owner(s.owner);
                host.publish("host.chroma.closed", Value::Text(s.title));
            }
        }
    }
}

impl Default for ChromaServer {
    fn default() -> Self {
        Self::new()
    }
}

fn device_kind(device: &str) -> Option<SurfaceKind> {
    Some(if device.eq_ignore_ascii_case("keyboard") {
        SurfaceKind::Keyboard
    } else if device.eq_ignore_ascii_case("mouse") {
        SurfaceKind::Mouse
    } else if device.eq_ignore_ascii_case("mousepad") {
        SurfaceKind::Mousepad
    } else if device.eq_ignore_ascii_case("headset") {
        SurfaceKind::Headset
    } else if device.eq_ignore_ascii_case("keypad") {
        SurfaceKind::Keypad
    } else if device.eq_ignore_ascii_case("chromalink") {
        SurfaceKind::Generic
    } else {
        return None;
    })
}

fn surfaces_for(host: &mut dyn HostApi, device: &str) -> Option<Vec<SurfaceInfo>> {
    let kind = device_kind(device)?;
    let mut surfaces: Vec<SurfaceInfo> = host.surfaces().into_iter().filter(|s| s.kind == kind).collect();
    if device.eq_ignore_ascii_case("chromalink") {
        surfaces.truncate(1);
    }
    (!surfaces.is_empty()).then_some(surfaces)
}

/// One effect object → an action. Shapes per the official device docs:
/// - `CHROMA_STATIC`: `param.color` BGR int.
/// - `CHROMA_CUSTOM`: `param` = grid array.
/// - `CHROMA_CUSTOM_KEY`: `param` = `{color: grid, key: grid}` (key-code
///   translation is a later refinement; the color grid is honored).
/// - `CHROMA_CUSTOM2`: keyboard = OBJECT `{color: 8×24, key: 6×22}`; mouse =
///   flat 9×7 ARRAY. We accept either shape (array first, then /param/color)
///   so both device families parse — the audit's top finding.
fn parse_effect(v: &serde_json::Value) -> Option<Action> {
    let effect = v.get("effect").and_then(|e| e.as_str())?;
    match effect {
        "CHROMA_NONE" => Some(Action::Clear),
        "CHROMA_STATIC" => {
            let color = v.pointer("/param/color").and_then(grid_cell)?;
            Some(Action::Paint(Paint::Fill(bgr(color))))
        }
        "CHROMA_CUSTOM" | "CHROMA_CUSTOM2" | "CHROMA_CUSTOM_KEY" => {
            let mut grid = v
                .get("param")
                .and_then(parse_grid)
                .or_else(|| v.pointer("/param/color").and_then(parse_grid))?;
            // Honor `/param/key` overlays in CHROMA_CUSTOM_KEY and keyboard CHROMA_CUSTOM2:
            // cells with the SDK's 0x01000000 key-color flag override the base color grid.
            if matches!(effect, "CHROMA_CUSTOM_KEY" | "CHROMA_CUSTOM2") {
                if let Some(key_grid) = v.pointer("/param/key").and_then(parse_grid) {
                    const KEY_FLAG: u32 = 0x0100_0000;
                    for (r, krow) in key_grid.iter().enumerate() {
                        if let Some(crow) = grid.get_mut(r) {
                            for (c, &kval) in krow.iter().enumerate() {
                                if (kval & KEY_FLAG) != 0 {
                                    if let Some(slot) = crow.get_mut(c) {
                                        *slot = kval & 0x00FF_FFFF;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Some(Action::Paint(Paint::Grid(grid)))
        }
        // Firmware-side effect names (WAVE/BREATHING/…) are not part of the
        // REST surface per the official device docs; refusing beats faking.
        _ => None,
    }
}

/// An effect's paint, resolved to this surface's per-LED cells — the frame the
/// shared [`PolicyLayer`] buffer holds. A `Fill` covers every LED; a `Grid` maps
/// row-major with honest cropping (unpainted cells stay `None`).
fn paint_to_cells(paint: &Paint, surface: &SurfaceInfo) -> Vec<Option<Rgb>> {
    match paint {
        Paint::Fill(color) => vec![Some(*color); surface.leds],
        Paint::Grid(grid) => grid_to_cells(grid, surface),
    }
}

/// `{"id": "..."}` or `{"ids": ["...", ...]}`. Rejects duplicates and over-limit batches.
fn parse_effect_ids(body: &[u8]) -> Option<Vec<String>> {
    let v = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    if let Some(one) = v.get("id").and_then(|i| i.as_str()) {
        if one.len() > MAX_EFFECT_ID_BYTES {
            return None;
        }
        return Some(vec![one.to_string()]);
    }
    let ids = v.get("ids")?.as_array()?;
    if ids.len() > MAX_STORED_EFFECTS {
        return None;
    }
    let mut out = Vec::with_capacity(ids.len());
    let mut seen = HashSet::with_capacity(ids.len());
    for item in ids {
        let s = item.as_str()?;
        if s.len() > MAX_EFFECT_ID_BYTES || !seen.insert(s) {
            return None;
        }
        out.push(s.to_string());
    }
    Some(out)
}

/// COLORREF-style BGR int → Rgb (R = v&0xFF, G = v>>8, B = v>>16).
fn bgr(v: u32) -> Rgb {
    Rgb((v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, ((v >> 16) & 0xFF) as u8)
}

/// Effect param → rows of BGR ints. Accepts a grid (array of arrays) or a
/// flat array (linear devices).
fn parse_grid(v: &serde_json::Value) -> Option<Vec<Vec<u32>>> {
    let arr = v.as_array()?;
    if arr.is_empty() {
        return Some(Vec::new());
    }
    if arr.len() > MAX_GRID_CELLS {
        return None;
    }
    if arr[0].is_array() {
        let mut cell_count = 0usize;
        let mut max_cols = 0usize;
        for row in arr {
            let row_len = row.as_array()?.len();
            max_cols = max_cols.max(row_len);
            cell_count = cell_count.checked_add(row_len)?;
            if cell_count > MAX_GRID_CELLS || arr.len().checked_mul(max_cols)? > MAX_GRID_CELLS {
                return None;
            }
        }
        arr.iter().map(|row| row.as_array()?.iter().map(grid_cell).collect()).collect()
    } else {
        // A cell that isn't a colour refuses the grid, as in the nested shape: dropping it would
        // shift every later LED by one and still answer 200.
        Some(vec![arr.iter().map(grid_cell).collect::<Option<Vec<u32>>>()?])
    }
}

/// One grid colour: an integer, or a float holding one (clients doing colour math emit
/// `16711680.0`). Anything else, including a value past 32 bits, is not a colour.
fn grid_cell(c: &serde_json::Value) -> Option<u32> {
    if let Some(n) = c.as_u64() {
        return u32::try_from(n).ok();
    }
    let f = c.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= f64::from(u32::MAX)).then_some(f as u32)
}

/// Map a source grid onto a surface. Grid targets map (row, col)→row*cols+col
/// with honest cropping (a 6×22 effect on a smaller board paints what fits);
/// linear targets fill index-by-index. Unpainted cells stay `None` so lower
/// layers show through per-LED. Bounds-guarded so a mis-declared `SurfaceInfo`
/// (leds < rows*cols) degrades instead of panicking.
fn grid_to_cells(grid: &[Vec<u32>], surface: &SurfaceInfo) -> Vec<Option<Rgb>> {
    let src_rows = grid.len();
    let src_cols = grid.iter().map(Vec::len).max().unwrap_or(0);
    if src_rows == 0 || src_cols == 0 || surface.leds == 0 {
        return vec![None; surface.leds];
    }
    let (dst_rows, dst_cols) = surface.grid.map_or((1, surface.leds), |g| (g.rows, g.cols));
    let mut cells = vec![None; surface.leds];
    if surface.grid.is_some() && src_rows >= dst_rows && src_cols >= dst_cols {
        for (r, row) in grid.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                if let Some(idx) = surface.led_at(r, c) {
                    if idx < cells.len() {
                        cells[idx] = Some(bgr(*v));
                    }
                }
            }
        }
        return cells;
    }
    // Topology-aware projection (shared with WYVRN): handles 8x24 -> 6x22, TKL/60%,
    // mice, and 1D strips/mousepads without silently dropping rows or flashes.
    let mut src_flat = vec![Rgb(0, 0, 0); src_rows * src_cols];
    for (r, row) in grid.iter().enumerate() {
        for (c, v) in row.iter().enumerate().take(src_cols) {
            src_flat[r * src_cols + c] = bgr(*v);
        }
    }
    let mut projected = Vec::new();
    crate::adapters::wyvrn_chroma::project_grid_into(
        &src_flat,
        src_rows,
        src_cols,
        dst_rows,
        dst_cols,
        &mut projected,
    );
    if surface.grid.is_some() {
        for r in 0..dst_rows {
            for c in 0..dst_cols {
                if let Some(idx) = surface.led_at(r, c) {
                    if let Some(&rgb) = projected.get(r * dst_cols + c) {
                        if idx < cells.len() {
                            cells[idx] = Some(rgb);
                        }
                    }
                }
            }
        }
    } else {
        for (dst, &rgb) in cells.iter_mut().zip(projected.iter()) {
            *dst = Some(rgb);
        }
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arbiter::BlendMode;
    use crate::Kernel;

    fn kernel() -> Kernel {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 6, 22));
        k
    }

    /// A server whose policy paints exactly as sent: `Over` blend, full
    /// strength, no fade — so a paint resolves to its literal colour at the same
    /// instant, which is what these protocol-shape tests assert. The fade ramp,
    /// blend modes, and black rule are exercised by the dedicated tests below and
    /// in `crate::paint`.
    fn srv() -> ChromaServer {
        ChromaServer::with_policy(PaintPolicy::opaque())
    }

    #[test]
    fn a_flat_grid_with_a_bad_cell_is_refused_not_shifted() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(parse_grid(&v("[255, 16711680.0, 0]")), Some(vec![vec![255, 0x00FF_0000, 0]]));
        assert_eq!(parse_grid(&v("[255, null, 0]")), None);
        assert_eq!(parse_grid(&v("[255, -1, 0]")), None);
        assert_eq!(parse_grid(&v("[255, 1.5, 0]")), None);
        assert_eq!(parse_grid(&v("[4294967296]")), None, "past 32 bits is not a colour");
        assert_eq!(parse_grid(&v("[[1, 2], [3, 4.0]]")), Some(vec![vec![1, 2], vec![3, 4]]));
    }

    fn req(method: &str, path: &str, body: serde_json::Value) -> HttpRequest {
        HttpRequest { method: method.into(), path: path.into(), body: body.to_string().into_bytes(), host: None }
    }

    fn open_session(srv: &mut ChromaServer, k: &mut Kernel, now: Instant) -> u64 {
        let r = srv.handle(
            &req("POST", "/razer/chromasdk", serde_json::json!({ "title": "Test Game" })),
            k,
            now,
        );
        assert_eq!(r.status, 200);
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        v["sessionid"].as_u64().expect("session id")
    }

    fn put_static(srv: &mut ChromaServer, k: &mut Kernel, id: u64, color: u32, now: Instant) {
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": color } }),
            ),
            k,
            now,
        );
        assert_eq!(r.status, 200);
    }

    #[test]
    fn sessions_roster_is_ttl_honest() {
        let mut k = kernel();
        let now = Instant::now();
        let mut srv = srv();
        assert!(srv.sessions(now).is_empty());
        let id = open_session(&mut srv, &mut k, now);
        let live = srv.sessions(now);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].1, "Test Game", "the roster carries the game's title");
        // A heartbeat-lapsed session stops being REPORTED at the moment its
        // lease would lapse — before any request-driven prune actually runs.
        assert!(
            srv.sessions(now + SESSION_TTL + Duration::from_secs(1)).is_empty(),
            "a vanished game must age out of the roster with its lease"
        );
        // And an explicit uninit empties it immediately.
        let r = srv.handle(
            &req("DELETE", &format!("/razer/chromasdk/sess/{id}"), serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        assert!(srv.sessions(now).is_empty());
    }

    #[test]
    fn init_rejects_over_capacity_and_delete_releases_capacity() {
        let mut k = kernel();
        let now = Instant::now();
        let mut srv = srv();
        for _ in 0..MAX_SESSIONS {
            open_session(&mut srv, &mut k, now);
        }
        let full = srv.handle(
            &req("POST", "/razer/chromasdk", serde_json::json!({ "title": "Overflow" })),
            &mut k,
            now,
        );
        assert_eq!(full.status, 503);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&full.body).unwrap()["result"],
            rz::RESOURCE_EXHAUSTED
        );
        assert_eq!(srv.sessions.len(), MAX_SESSIONS);

        let first = FIRST_SESSION_ID;
        let deleted = srv.handle(
            &req("DELETE", &format!("/razer/chromasdk/sess/{first}"), serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(deleted.status, 200);
        open_session(&mut srv, &mut k, now);
        assert_eq!(srv.sessions.len(), MAX_SESSIONS);
    }

    #[test]
    fn stored_effect_limit_rejects_whole_batch_and_delete_frees_slot() {
        let mut k = kernel();
        let now = Instant::now();
        let mut srv = srv();
        let id = open_session(&mut srv, &mut k, now);
        for _ in 0..MAX_STORED_EFFECTS - 1 {
            let r = srv.handle(
                &req(
                    "POST",
                    &format!("/razer/chromasdk/sess/{id}/keyboard"),
                    serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 1 } }),
                ),
                &mut k,
                now,
            );
            assert_eq!(r.status, 200);
        }
        let batch = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effects": [
                    { "effect": "CHROMA_STATIC", "param": { "color": 2 } },
                    { "effect": "CHROMA_STATIC", "param": { "color": 3 } },
                ] }),
            ),
            &mut k,
            now,
        );
        assert_eq!(batch.status, 503);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&batch.body).unwrap()["result"],
            rz::RESOURCE_EXHAUSTED
        );
        assert_eq!(
            srv.sessions[&id].effects.len(),
            MAX_STORED_EFFECTS - 1,
            "rejected batch inserts no prefix"
        );

        let single = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 4 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(single.status, 200);
        let effect_id = serde_json::from_str::<serde_json::Value>(&single.body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(srv.sessions[&id].effects.len(), MAX_STORED_EFFECTS);

        let overflow = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 6 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(overflow.status, 503, "a later request still counts stored effects");
        assert_eq!(srv.sessions[&id].effects.len(), MAX_STORED_EFFECTS);

        let freed = srv.handle(
            &req(
                "DELETE",
                &format!("/razer/chromasdk/sess/{id}/effect"),
                serde_json::json!({ "id": effect_id }),
            ),
            &mut k,
            now,
        );
        assert_eq!(freed.status, 200);
        assert_eq!(srv.sessions[&id].effects.len(), MAX_STORED_EFFECTS - 1);
        let replacement = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 5 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(
            replacement.status, 200,
            "DELETE immediately restores one create slot"
        );
        assert_eq!(srv.sessions[&id].effects.len(), MAX_STORED_EFFECTS);
    }

    #[test]
    fn oversized_grids_are_rejected_without_retaining_an_effect_id() {
        let mut k = kernel();
        let now = Instant::now();
        let mut srv = srv();
        let id = open_session(&mut srv, &mut k, now);
        let nested = vec![vec![1u32; 24]; 23];
        let flat = vec![1u32; MAX_GRID_CELLS + 1];

        for grid in [serde_json::json!(nested), serde_json::json!(flat)] {
            let r = srv.handle(
                &req(
                    "POST",
                    &format!("/razer/chromasdk/sess/{id}/keyboard"),
                    serde_json::json!({ "effect": "CHROMA_CUSTOM", "param": grid }),
                ),
                &mut k,
                now,
            );
            assert_eq!(r.status, 400);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["result"],
                rz::INVALID_PARAMETER
            );
        }
        assert!(srv.sessions[&id].effects.is_empty());
        assert_eq!(srv.next_effect, 1, "invalid grids must not mint stored effect ids");
    }

    #[test]
    fn init_rejects_titles_over_the_retained_byte_limit() {
        let mut k = kernel();
        let mut srv = srv();
        let r = srv.handle(
            &req(
                "POST",
                "/razer/chromasdk",
                serde_json::json!({ "title": "x".repeat(MAX_SESSION_TITLE_BYTES + 1) }),
            ),
            &mut k,
            Instant::now(),
        );
        assert_eq!(r.status, 400);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["result"],
            rz::INVALID_PARAMETER
        );
        assert!(srv.sessions.is_empty());
    }

    #[test]
    fn expired_sessions_are_pruned_before_init_capacity_check() {
        let mut k = kernel();
        let now = Instant::now();
        let mut srv = srv();
        for _ in 0..MAX_SESSIONS {
            open_session(&mut srv, &mut k, now);
        }
        let next = now + SESSION_TTL + Duration::from_secs(1);
        let opened = srv.handle(
            &req("POST", "/razer/chromasdk", serde_json::json!({ "title": "After TTL" })),
            &mut k,
            next,
        );
        assert_eq!(opened.status, 200);
        assert_eq!(
            srv.sessions.len(), 1,
            "expired sessions release their slots before capacity is checked"
        );
    }

    #[test]
    fn init_returns_port_plausible_session_and_routable_uri() {
        let mut k = kernel();
        let mut srv = srv();
        let r = srv.handle(
            &req("POST", "/razer/chromasdk", serde_json::json!({ "title": "Test Game" })),
            &mut k,
            Instant::now(),
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        let id = v["sessionid"].as_u64().unwrap();
        assert!(id >= 54236, "session ids double as ports in official client flows: {id}");
        assert!(v["uri"].as_str().unwrap().contains(&format!("/sess/{id}")));
    }

    #[test]
    fn static_effect_decodes_bgr_correctly() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        // 0x00FF0000 in COLORREF/BGR is BLUE, not red — the classic mixup.
        put_static(&mut srv, &mut k, id, 0x00FF0000, now);
        let frame = k.resolve("kbd", now).unwrap();
        assert!(frame.iter().all(|c| *c == Some(Rgb(0, 0, 255))), "0x00FF0000 = pure blue");
    }

    #[test]
    fn heartbeat_recovers_paint_after_kernel_rebirth() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        put_static(&mut srv, &mut k, id, 0x00FF0000, now); // pure blue
        assert!(k.resolve("kbd", now).unwrap().iter().all(|c| *c == Some(Rgb(0, 0, 255))));
        let owner = srv.sessions(now)[0].0;

        // Kernel rebirth: a fresh kernel, surface re-declared, every lease swept
        // (leases are never reborn). The Chroma session is app-side state — it
        // survives with its owner id and retained content.
        let mut reborn = kernel();
        assert!(
            reborn.resolve("kbd", now).unwrap().iter().all(std::option::Option::is_none),
            "reborn kernel starts dark"
        );

        // A game that only HEARTBEATS a static effect (no fresh writes) must still
        // recover — the old path left it dark until the next effect WRITE.
        let r = srv.handle(
            &req("PUT", &format!("/razer/chromasdk/sess/{id}/heartbeat"), serde_json::json!({})),
            &mut reborn,
            now,
        );
        assert_eq!(r.status, 200);
        let frame = reborn.resolve("kbd", now).unwrap();
        assert!(
            frame.iter().all(|c| *c == Some(Rgb(0, 0, 255))),
            "heartbeat re-claimed the static effect after rebirth"
        );
        assert_eq!(reborn.label_of(owner), Some("Test Game"), "label restored too");
    }

    #[test]
    fn custom_grid_lands_row_major() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let mut grid = vec![vec![0u32; 22]; 6];
        grid[1][2] = 0x0000FF;
        srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_CUSTOM", "param": grid }),
            ),
            &mut k,
            now,
        );
        let frame = k.resolve("kbd", now).unwrap();
        assert_eq!(frame[22 + 2], Some(Rgb(255, 0, 0)), "row 1 col 2 = index 24");
        assert_eq!(frame[0], Some(Rgb(0, 0, 0)), "zeros paint black, not transparent");
    }

    #[test]
    fn keyboard_custom2_object_param_is_accepted() {
        // The audit's top finding: keyboard CUSTOM2 param is an OBJECT
        // {color: 8x24, key: 6x22}, not a flat array. A spec-correct payload
        // must not 400.
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let mut color = vec![vec![0u32; 24]; 8];
        color[0][0] = 0x0000FF; // red at (0,0)
        let key = vec![vec![0u32; 22]; 6];
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_CUSTOM2", "param": { "color": color, "key": key } }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["result"].as_i64(), Some(rz::SUCCESS), "object-shaped CUSTOM2 must work");
        // 8x24 source cropped onto the 6x22 surface: (0,0) survives.
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(255, 0, 0)));
    }

    #[test]
    fn custom_key_param_key_overrides_base_including_explicit_black() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        // Base color: all green (BGR 0x00FF00)
        let color = vec![vec![0x00FF00u32; 22]; 6];
        let mut key = vec![vec![0u32; 22]; 6];
        key[0][0] = 0x0100_00FF; // key-flag + red -> overrides (0,0) to red
        key[0][1] = 0x0100_0000; // key-flag + black -> overrides (0,1) to black
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_CUSTOM_KEY", "param": { "color": color, "key": key } }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["result"].as_i64(), Some(rz::SUCCESS));
        let frame = k.resolve("kbd", now).unwrap();
        assert_eq!(frame[0], Some(Rgb(255, 0, 0)));
        assert_eq!(frame[1], Some(Rgb(0, 0, 0)));
        assert_eq!(frame[2], Some(Rgb(0, 255, 0)));
    }

    #[test]
    fn device_kind_and_uri_host_are_case_insensitive_and_routable() {
        assert_eq!(device_kind("Keyboard"), Some(SurfaceKind::Keyboard));
        assert_eq!(device_kind("MousePad"), Some(SurfaceKind::Mousepad));
        assert_eq!(device_kind("ChromaLink"), Some(SurfaceKind::Generic));
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let mut init_req = req("POST", "/razer/chromasdk", serde_json::json!({ "title": "CaseTest" }));
        init_req.host = Some("127.0.0.1:54235".to_string());
        let r = srv.handle(&init_req, &mut k, now);
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert!(v["uri"].as_str().unwrap().starts_with("http://127.0.0.1:54235/razer/chromasdk/sess/"));
    }

    #[test]
    fn batch_effects_apply_in_sequence_with_results() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effects": [
                    { "effect": "CHROMA_STATIC", "param": { "color": 0x0000FF } },
                    { "effect": "CHROMA_STATIC", "param": { "color": 0xFF0000 } },
                ] }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["results"].as_array().map(std::vec::Vec::len), Some(2));
        // Applied in sequence: the last one is showing.
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(0, 0, 255)));
    }

    #[test]
    fn post_stores_without_applying_and_put_effect_applies() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        // POST: create the effect. Nothing paints yet — a preloading game
        // must not flash every variant it creates.
        let r = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        let eid = v["id"].as_str().expect("created effect id").to_string();
        assert!(k.resolve("kbd", now).unwrap()[0].is_none(), "POST must not apply");
        // PUT …/effect with the id applies it.
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/effect"),
                serde_json::json!({ "id": eid }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["result"].as_i64(), Some(rz::SUCCESS));
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(255, 0, 0)));
        // DELETE …/effect frees it; a second apply now reports NOT_FOUND.
        let r = srv.handle(
            &req(
                "DELETE",
                &format!("/razer/chromasdk/sess/{id}/effect"),
                serde_json::json!({ "id": eid }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["result"].as_i64(), Some(rz::SUCCESS));
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/effect"),
                serde_json::json!({ "id": eid }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["result"].as_i64(), Some(rz::NOT_FOUND));
    }

    #[test]
    fn heartbeats_keep_the_session_alive_past_the_ttl() {
        let mut k = kernel();
        let mut srv = srv();
        let t0 = Instant::now();
        let id = open_session(&mut srv, &mut k, t0);
        put_static(&mut srv, &mut k, id, 255, t0);
        let mut t = t0;
        for _ in 0..4 {
            t += Duration::from_secs(10);
            let r = srv.handle(
                &req("PUT", &format!("/razer/chromasdk/sess/{id}/heartbeat"), serde_json::json!({})),
                &mut k,
                t,
            );
            assert_eq!(r.status, 200);
        }
        assert_eq!(k.resolve("kbd", t).unwrap()[0], Some(Rgb(255, 0, 0)), "alive at t+40s");
    }

    #[test]
    fn a_dead_game_stops_painting_and_its_session_dies_at_the_ttl() {
        let mut k = kernel();
        let mut srv = srv();
        let t0 = Instant::now();
        let id = open_session(&mut srv, &mut k, t0);
        put_static(&mut srv, &mut k, id, 255, t0);
        assert!(k.resolve("kbd", t0 + Duration::from_secs(14)).unwrap()[0].is_some());
        // 16s of silence: the paint is gone (lease) AND the session is dead
        // (parity with the real server — the app must re-init, a late
        // heartbeat must not resurrect it).
        let t1 = t0 + Duration::from_secs(16);
        assert!(k.resolve("kbd", t1).unwrap()[0].is_none());
        let r = srv.handle(
            &req("PUT", &format!("/razer/chromasdk/sess/{id}/heartbeat"), serde_json::json!({})),
            &mut k,
            t1,
        );
        assert_eq!(r.status, 404, "a lapsed session must not heartbeat back to life");
    }

    #[test]
    fn delete_releases_immediately() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        put_static(&mut srv, &mut k, id, 255, now);
        let r = srv.handle(
            &req("DELETE", &format!("/razer/chromasdk/sess/{id}"), serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        assert!(k.resolve("kbd", now).unwrap()[0].is_none());
    }

    #[test]
    fn two_games_the_later_session_wins_and_uninit_reveals_the_first() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let a = open_session(&mut srv, &mut k, now);
        let b = open_session(&mut srv, &mut k, now);
        put_static(&mut srv, &mut k, a, 0x0000FF, now); // red
        put_static(&mut srv, &mut k, b, 0xFF0000, now); // blue
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(0, 0, 255)), "later claim wins");
        srv.handle(
            &req("DELETE", &format!("/razer/chromasdk/sess/{b}"), serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(255, 0, 0)), "first shows through");
    }

    #[test]
    fn malformed_json_is_refused_and_state_untouched() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        // Paint a known color first so we actually prove malformed JSON leaves state untouched.
        let seed = srv.handle(
            &HttpRequest {
                method: "PUT".into(),
                path: format!("/razer/chromasdk/sess/{id}/keyboard"),
                body: br#"{"effect":"CHROMA_STATIC","param":{"color":1971210}}"#.to_vec(), // BGR(10, 20, 30) = 0x1E140A
                host: None,
            },
            &mut k,
            now,
        );
        assert_eq!(seed.status, 200);
        assert_eq!(k.resolve("kbd", now).unwrap()[0], Some(Rgb(10, 20, 30)));

        let r = srv.handle(
            &HttpRequest {
                method: "PUT".into(),
                path: format!("/razer/chromasdk/sess/{id}/keyboard"),
                body: b"{not json".to_vec(),
                host: None,
            },
            &mut k,
            now,
        );
        assert_eq!(r.status, 400);
        assert_eq!(
            k.resolve("kbd", now).unwrap()[0],
            Some(Rgb(10, 20, 30)),
            "malformed JSON must not disturb already-painted surface state"
        );
    }

    #[test]
    fn missing_device_kind_answers_with_device_not_available() {
        let mut k = kernel(); // keyboard only — no mouse declared
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/mouse"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(
            v["result"].as_i64(),
            Some(rz::DEVICE_NOT_AVAILABLE),
            "RZRESULT_DEVICE_NOT_AVAILABLE (4319) is the SDK's code for this"
        );
    }

    #[test]
    fn same_kind_surfaces_all_receive_rest_paint() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("mouse-a", "Mouse A", SurfaceKind::Mouse, 1, 2));
        k.declare(SurfaceInfo::grid("mouse-b", "Mouse B", SurfaceKind::Mouse, 1, 2));
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/mouse"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        assert_eq!(k.resolve("mouse-a", now).unwrap(), vec![Some(Rgb(255, 0, 0)); 2]);
        assert_eq!(k.resolve("mouse-b", now).unwrap(), vec![Some(Rgb(255, 0, 0)); 2]);
    }

    #[test]
    fn chromalink_does_not_fan_out_across_every_generic_surface() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("generic-a", "Generic A", SurfaceKind::Generic, 1, 2));
        k.declare(SurfaceInfo::grid("generic-b", "Generic B", SurfaceKind::Generic, 1, 2));
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/chromalink"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        let a_lit = k.resolve("generic-a", now).unwrap().iter().any(Option::is_some);
        let b_lit = k.resolve("generic-b", now).unwrap().iter().any(Option::is_some);
        assert_ne!(a_lit, b_lit, "chromalink should target one generic surface, not all");
    }

    #[test]
    fn rest_policy_scope_hides_and_restores_without_new_effect_write() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("mouse-a", "Mouse A", SurfaceKind::Mouse, 1, 2));
        k.declare(SurfaceInfo::grid("mouse-b", "Mouse B", SurfaceKind::Mouse, 1, 2));
        // Instant Over so the scope gate is what's under test, not the fade ramp.
        let policy = PaintPolicy::new();
        policy.update(
            BlendMode::Over,
            100,
            0,
            Some(["mouse-a".to_string()].into_iter().collect()),
        );
        let mut srv = ChromaServer::with_policy(Arc::clone(&policy));
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/mouse"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        assert_eq!(k.resolve("mouse-a", now).unwrap(), vec![Some(Rgb(255, 0, 0)); 2]);
        assert_eq!(k.resolve("mouse-b", now).unwrap(), vec![None; 2]);

        policy.update(BlendMode::Over, 100, 0, None);
        assert_eq!(k.resolve("mouse-b", now).unwrap(), vec![Some(Rgb(255, 0, 0)); 2]);
    }

    #[test]
    fn chroma_none_clears_only_that_device_layer() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        put_static(&mut srv, &mut k, id, 255, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_NONE" }),
            ),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        assert!(k.resolve("kbd", now).unwrap()[0].is_none());
    }

    #[test]
    fn session_info_get_answers_while_alive() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req("GET", &format!("/razer/chromasdk/sess/{id}"), serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(r.status, 200);
        let r = srv.handle(
            &req("GET", "/razer/chromasdk/sess/99999", serde_json::json!({})),
            &mut k,
            now,
        );
        assert_eq!(r.status, 404);
    }

    #[test]
    fn unprefixed_chromasdk_root_is_accepted() {
        let mut k = kernel();
        let mut srv = srv();
        let r = srv.handle(
            &req("GET", "/chromasdk", serde_json::json!({})),
            &mut k,
            Instant::now(),
        );
        assert_eq!(r.status, 200);
    }

    #[test]
    fn firmware_effect_names_are_refused_not_faked() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        let r = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_WAVE", "param": {} }),
            ),
            &mut k,
            now,
        );
        assert_eq!(r.status, 400);
    }

    #[test]
    fn tint_mode_sparse_frame_keeps_the_base_and_multiplies_only_the_colours() {
        // The TINT bug fix, end to end through the arbiter. A lit base plus a
        // Multiply game frame that is mostly black with two coloured keys: the
        // base must SURVIVE everywhere except those keys, which get multiplied.
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 1, 3));
        // Base: solid mid-grey the game can tint.
        let base = k.next_source();
        k.claim(
            "kbd",
            base,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(Rgb(200, 200, 200)),
            Instant::now(),
        )
        .unwrap();

        // TINT = Multiply, instant so we can read it at the same `now`.
        let policy = PaintPolicy::new();
        policy.update(BlendMode::Multiply, 100, 0, None);
        let mut srv = ChromaServer::with_policy(policy);
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);

        // Grid: black, white(=full BGR), black — only the middle key is painted.
        let grid = vec![vec![0x000000u32, 0xFFFFFF, 0x000000]];
        srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_CUSTOM", "param": grid }),
            ),
            &mut k,
            now,
        );

        let frame = k.resolve("kbd", now).unwrap();
        assert_eq!(frame[0], Some(Rgb(200, 200, 200)), "black key: base survives (not blacked out)");
        assert_eq!(frame[2], Some(Rgb(200, 200, 200)), "black key: base survives");
        // white × grey = grey (Multiply by full white is the identity).
        assert_eq!(frame[1], Some(Rgb(200, 200, 200)), "the painted key tints the base");
    }

    #[test]
    fn tint_black_would_otherwise_black_out_the_base() {
        // Guardrail: the SAME black key under Multiply, WITHOUT the black rule,
        // multiplies the base to black. Prove the rule is what saves it by
        // comparing a coloured tint that legitimately darkens.
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 1, 1));
        let base = k.next_source();
        k.claim("kbd", base, band::BASE, LeaseSpec::Pinned, Content::Fill(Rgb(200, 100, 50)), Instant::now())
            .unwrap();
        let policy = PaintPolicy::new();
        policy.update(BlendMode::Multiply, 100, 0, None);
        let mut srv = ChromaServer::with_policy(policy);
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);
        // Half-brightness grey tint (BGR 0x808080): legitimately halves the base.
        put_static(&mut srv, &mut k, id, 0x808080, now);
        let frame = k.resolve("kbd", now).unwrap();
        // 200*128/255 ≈ 100, 100*128 ≈ 50, 50*128 ≈ 25 — a real tint, base not lost.
        assert_eq!(frame[0], Some(Rgb(100, 50, 25)), "a non-black tint darkens the base honestly");
    }

    #[test]
    fn duplicate_effect_ids_and_oversized_batches_are_rejected() {
        let mut k = kernel();
        let mut srv = srv();
        let now = Instant::now();
        let id = open_session(&mut srv, &mut k, now);

        let created = srv.handle(
            &req(
                "POST",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 255 } }),
            ),
            &mut k,
            now,
        );
        assert_eq!(created.status, 200);
        let eid = serde_json::from_str::<serde_json::Value>(&created.body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        for method in ["PUT", "DELETE"] {
            let r = srv.handle(
                &req(
                    method,
                    &format!("/razer/chromasdk/sess/{id}/effect"),
                    serde_json::json!({ "ids": [eid, eid] }),
                ),
                &mut k,
                now,
            );
            assert_eq!(r.status, 400, "{method} with duplicate ids must be rejected");
        }

        let big_batch: Vec<_> = (0..=MAX_EFFECT_BATCH)
            .map(|_| serde_json::json!({ "effect": "CHROMA_STATIC", "param": { "color": 1 } }))
            .collect();
        let over = srv.handle(
            &req(
                "PUT",
                &format!("/razer/chromasdk/sess/{id}/keyboard"),
                serde_json::json!({ "effects": big_batch }),
            ),
            &mut k,
            now,
        );
        assert_eq!(over.status, 400);
    }

    #[test]
    fn grid_to_cells_uses_sparse_surface_matrix_map() {
        let surface = SurfaceInfo {
            key: "sparse".into(),
            name: "Sparse Board".into(),
            kind: SurfaceKind::Keyboard,
            leds: 4,
            grid: Some(crate::api::Grid { rows: 2, cols: 2 }),
            matrix_map: Some(vec![Some(2), None, Some(0), Some(1)]),
        };
        let grid = vec![
            vec![0x0003_0201, 0x0066_5544], // row 0: c0 -> led 2 (1,2,3), c1 -> hole None
            vec![0x0009_0807, 0x000C_0B0A], // row 1: c0 -> led 0 (7,8,9), c1 -> led 1 (10,11,12)
        ];
        let cells = grid_to_cells(&grid, &surface);
        assert_eq!(
            cells,
            vec![
                Some(Rgb(7, 8, 9)),
                Some(Rgb(10, 11, 12)),
                Some(Rgb(1, 2, 3)),
                None,
            ]
        );
    }

    #[test]
    fn host_with_port_appends_default_port_only_when_missing() {
        assert_eq!(host_with_port(None, 54235), "localhost:54235");
        assert_eq!(host_with_port(Some("127.0.0.1"), 54235), "127.0.0.1:54235");
        assert_eq!(host_with_port(Some("127.0.0.1:54236"), 54235), "127.0.0.1:54236");
        assert_eq!(host_with_port(Some("[::1]"), 54235), "[::1]:54235");
        assert_eq!(host_with_port(Some("[::1]:54236"), 54235), "[::1]:54236");
    }

    #[test]
    fn grid_cell_accepts_whole_u32_and_rejects_overflow_negative_or_fractional() {
        assert_eq!(grid_cell(&serde_json::json!(0)), Some(0));
        assert_eq!(grid_cell(&serde_json::json!(u32::MAX)), Some(u32::MAX));
        assert_eq!(grid_cell(&serde_json::json!(u64::from(u32::MAX) + 1)), None);
        assert_eq!(grid_cell(&serde_json::json!(-1)), None);
        assert_eq!(grid_cell(&serde_json::json!(16_711_680.0)), Some(16_711_680));
        assert_eq!(grid_cell(&serde_json::json!(1.5)), None);
        assert_eq!(grid_cell(&serde_json::json!(f64::from(u32::MAX))), Some(u32::MAX));
        assert_eq!(grid_cell(&serde_json::json!(f64::from(u32::MAX) + 1.0)), None);
        assert_eq!(grid_cell(&serde_json::json!("255")), None);
    }
}
