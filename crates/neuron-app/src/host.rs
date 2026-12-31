// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Native protocol-host integration — where all the R&D piggybacks onto the
//! app it was built for.
//!
//! When CONNECTIONS is open (SYSTEM page; default OFF — opening loopback ports
//! and changing who may paint the boards stays a conscious opt-in):
//!
//! - the **bridge** owns exactly one writer per device (the fix for the
//!   seven-uncoordinated-writers race — continuous lighting has a single
//!   owner, and the app's own transient device reads are the only other
//!   toucher);
//! - the app's configured lighting stack (the `Vec<LayerDef>` the GUI edits,
//!   profiles carry, prefs persist) becomes the arbiter's **animated base
//!   layer** via [`CompositorContent`] — the SAME `Compositor` + render epoch
//!   + quantized clock as the GUI preview, so "the preview provably matches
//!   the board" still holds;
//! - the **Chroma** (`54235`, games) and **`OpenRGB`** (`6742`, tools) servers
//!   run per their own gates, so Overwatch or Home Assistant paints layers
//!   ABOVE the base and — the whole point — the base animation returns the
//!   instant they let go: no flicker, no stuck lighting, no cleanup code;
//! - the **OBS** connection (out to `4455`) runs both directions: macro verbs
//!   drive scenes/stream/recording, and OBS's own events come back through the
//!   FOLLOWER (state mirror for the GUI + `obs_get`, the leased on-air tally,
//!   the `on_obs_*` hook macros) — see [`ObsFollower`].
//!
//! One process, no IPC. Nothing here reimplements anything: it wires the
//! kernel to the compositor, the registry, and the fps knob the app already
//! had. Runtime toggling leans on the host crate's Drop discipline — tearing
//! down joins the kernel actor, every writer (releasing the only handle to
//! its device), and both accept loops; the boards keep their last latched
//! frame until the app re-applies its own stream.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use neuron_host::paint::PaintPolicy;
#[cfg(windows)]
use neuron_host::adapters::chroma_analyze::Rgb as ChromaRgb;
use neuron_host::api::{HostApi, LeaseSpec};
use neuron_host::arbiter::{band, BlendMode, Content, LayerId, SourceId};
use neuron_host::bridge::{self, Bridge, CompositorContent};
use neuron_host::bus::Value;
use neuron_host::adapters::openrgb::REMOTE_SURFACE_PREFIX;
use neuron_host::net::{
    ChromaHttpServer, HostLock, ObsCmd, ObsConnection, ObsControl, OrgbClientConn, OrgbServer,
    SelfAddrSlot, CHROMA_ADDR, OBS_ADDR, OPENRGB_ADDR,
};
use neuron_host::shell::{Host, HostHandle};

use neuron::pattern::LayerDef;

/// The app's base lighting on one surface: its arbiter layer, the band it's
/// pinned at, and the layer stack it was built from.
struct BaseLayer {
    layer: Option<LayerId>,
    band: i32,
    content: CompositorContent,
    pace: Arc<std::sync::atomic::AtomicU32>,
    seq: u64,
}

static BASE_SCENE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl BaseLayer {
    fn has_claim(&self) -> bool { self.layer.is_some() && self.content.healthy() }
}

struct HostState {
    handle: HostHandle,
    bridge: Bridge,
    base_owner: SourceId,
    /// surface key → the app's live base layer + the priority band it's pinned
    /// at (which follows the "who wins" policy; tracked so a live policy flip
    /// re-pins rather than silently keeping the old band).
    /// Priority band + base layer map.
    base: HashMap<String, BaseLayer>,
    /// Most recent scene handed to `set_lighting` or `set_remote_lighting`, mirrored to `openrgb-remote:*` surfaces.
    last_base_scene: Option<(Vec<LayerDef>, u32, neuron::pattern::TransitionHint)>,
    /// True once a dedicated remote scene (`pid == 0` / `[lighting.remote]`) was configured, so subsequent local-board saves/applies do not overwrite it.
    explicit_remote_scene: bool,
    /// Transient cue layers (`surface key` → `band::CUE`, owned by `base_owner`) cleared per target key or teardown.
    cue_layers: HashMap<String, LayerId>,
    /// External-paint policy for the CHROMA faces (REST + native SHM), fed by the "chroma games"
    /// settings lane. Separate from `openrgb_policy` so games and tools can blend differently.
    chroma_policy: Arc<PaintPolicy>,
    /// External-paint policy for `OpenRGB` clients, fed by the "openrgb tools" settings lane.
    openrgb_policy: Arc<PaintPolicy>,
    /// Why the REST (HTTP :54235) Chroma face didn't bind, if it failed.
    chroma_http_error: Option<String>,
    /// Why the NATIVE (Win32 SHM) Chroma face didn't come up, if it didn't: an elevation note
    /// (`Global\` objects need `SeCreateGlobalPrivilege`) vs "Razer's server already owns the
    /// objects". `None` = it came up, or was never asked to. Surfaced honestly in [`Status`].
    chroma_native_error: Option<String>,
    /// Next low-rate attempt to attach to sections a broker may have created after tray start.
    chroma_native_retry_at: Instant,
    /// The bus listener that pokes [`HOST_EVENTS_STAMP`] on every `host.*` signal (see
    /// [`HostEventsListener`]). Held only to keep the thread alive (underscore-named like
    /// `_host`/`_lock`); publishes nothing on teardown, so unlike the fields below its drop
    /// position isn't load-bearing.
    _host_events: HostEventsListener,
    // FIELD ORDER IS LOAD-BEARING: Rust drops fields top-to-bottom, so the
    // protocol I/O (which publishes/uses the kernel bus on teardown — the OBS
    // connection publishes obs.connected=false in its Drop) MUST come before
    // `_host` (the kernel actor). Otherwise the kernel would already be joined
    // and the teardown publish would land on a closed channel.
    orgb: Option<OrgbServer>,
    orgb_client: Option<OrgbClientConn>,
    orgb_self_slot: SelfAddrSlot,
    chroma: Option<ChromaHttpServer>,
    /// The native Chroma SHM server (games that paint over shared memory) + the bookkeeping for
    /// its fading game layers (see [`ChromaShm`]). Owns the `Global\` objects the game paints; the
    /// layers hold `Arc` clones, so the mapping is released once those layers are (drop or
    /// `release_owner`). No bus interaction on teardown, so its drop position is not
    /// load-bearing.
    chroma_shm: Option<ChromaShm>,
    /// OBS connection (outbound). Present only while the OBS gate is on.
    obs: Option<ObsConnection>,
    /// The OBS FOLLOWER — the app-side consumer of the `obs.*` bus signals
    /// (state mirror, on-air tally lease, event-hook macros). Lives and dies
    /// with the connection above; its Drop joins the thread, which releases
    /// the tally layers and resets the mirror.
    obs_follow: Option<ObsFollower>,
    // Dropped LAST: the kernel actor outlives every client above so their
    // teardown messages reach a live bus. `dropping this struct IS the teardown`.
    _host: Host,
    /// The machine-wide election token (see [`HostLock`]): held for exactly as long as this
    /// state exists, so releasing it (drop, or the process exiting) is what lets a second
    /// neuron process become the host. No bus interaction, so unlike the fields above its
    /// position in the drop order doesn't matter.
    _lock: HostLock,
}

/// `Mutex<Option<…>>`, not `OnceLock`: the SYSTEM toggle brings the host up
/// and down at runtime. Contention is nil (UI thread + the occasional preview
/// poll); writer threads never touch this — they hold their own channel
/// handles into the kernel.
static HOST: Mutex<Option<HostState>> = Mutex::new(None);
static HOST_ACTIVE: AtomicBool = AtomicBool::new(false);
static WYVRN_READY: AtomicBool = AtomicBool::new(false);
static REMOTE_SURFACES_PRESENT: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);
static HOST_STATUS_CACHE: std::sync::OnceLock<Mutex<Option<Status>>> = std::sync::OnceLock::new();

struct HostOpQueue {
    apply_prefs: bool,
    reconnect_orgb_client: bool,
    reconnect_obs: bool,
    retry_chroma_broker: bool,
    heartbeat: bool,
    refresh_status: bool,
    haptics_tests: Vec<(Option<String>, Box<dyn FnOnce(String) + Send>)>,
    status_callbacks: Vec<Box<dyn FnOnce(Status) + Send>>,
    worker_started: bool,
    shutting_down: bool,
}

impl HostOpQueue {
    fn new() -> Self {
        Self {
            apply_prefs: false,
            reconnect_orgb_client: false,
            reconnect_obs: false,
            retry_chroma_broker: false,
            heartbeat: false,
            refresh_status: false,
            haptics_tests: Vec::new(),
            status_callbacks: Vec::new(),
            worker_started: false,
            shutting_down: false,
        }
    }

    fn has_work(&self) -> bool {
        self.apply_prefs
            || self.reconnect_orgb_client
            || self.reconnect_obs
            || self.retry_chroma_broker
            || self.heartbeat
            || self.refresh_status
            || !self.haptics_tests.is_empty()
            || !self.status_callbacks.is_empty()
    }
}

static HOST_OPS: std::sync::OnceLock<Mutex<HostOpQueue>> = std::sync::OnceLock::new();
static HOST_OPS_CV: std::sync::OnceLock<std::sync::Condvar> = std::sync::OnceLock::new();

fn host_ops() -> &'static Mutex<HostOpQueue> {
    HOST_OPS.get_or_init(|| Mutex::new(HostOpQueue::new()))
}

fn host_ops_cv() -> &'static std::sync::Condvar {
    HOST_OPS_CV.get_or_init(std::sync::Condvar::new)
}

fn cache_status(st: &Status) {
    *HOST_STATUS_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(st.clone());
}

const MAX_QUEUED_STATUS_CALLBACKS: usize = 4;
const MAX_QUEUED_HAPTICS_TESTS: usize = 4;

fn push_bounded_status_cb(q: &mut HostOpQueue, cb: Box<dyn FnOnce(Status) + Send>) {
    if q.status_callbacks.len() >= MAX_QUEUED_STATUS_CALLBACKS {
        let _ = q.status_callbacks.remove(0);
    }
    q.status_callbacks.push(cb);
}

fn push_bounded_haptics_test(
    q: &mut HostOpQueue,
    target: Option<String>,
    cb: Box<dyn FnOnce(String) + Send>,
) {
    if q.haptics_tests.len() >= MAX_QUEUED_HAPTICS_TESTS {
        let _ = q.haptics_tests.remove(0);
    }
    q.haptics_tests.push((target, cb));
}

fn enqueue_host_op(f: impl FnOnce(&mut HostOpQueue)) {
    if EXITING.load(Ordering::Acquire) {
        return;
    }
    let mut should_spawn = false;
    {
        let mut q = host_ops().lock().unwrap_or_else(PoisonError::into_inner);
        if q.shutting_down {
            return;
        }
        f(&mut q);
        if !q.worker_started {
            q.worker_started = true;
            should_spawn = true;
        }
        host_ops_cv().notify_all();
    }
    if should_spawn && !crate::worker::spawn_detached("neuron-host-ops", host_ops_worker_loop) {
        let mut q = host_ops().lock().unwrap_or_else(PoisonError::into_inner);
        q.worker_started = false;
        host_ops_cv().notify_all();
    }
}

fn host_ops_worker_loop() {
    let lock = host_ops();
    let cv = host_ops_cv();
    loop {
        let (apply_prefs, reconnect_orgb, reconnect_obs_op, retry_broker, do_heartbeat, do_refresh, haptics, callbacks) = {
            let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while !q.shutting_down && !q.has_work() {
                q = cv.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            if q.shutting_down {
                return;
            }
            let apply = std::mem::take(&mut q.apply_prefs);
            let orgb = std::mem::take(&mut q.reconnect_orgb_client);
            let obs = std::mem::take(&mut q.reconnect_obs);
            let broker = std::mem::take(&mut q.retry_chroma_broker);
            let hb = std::mem::take(&mut q.heartbeat);
            let rf = std::mem::take(&mut q.refresh_status);
            let haps = std::mem::take(&mut q.haptics_tests);
            let cbs = std::mem::take(&mut q.status_callbacks);
            (apply, orgb, obs, broker, hb, rf, haps, cbs)
        };

        let mut touched_host = false;
        if apply_prefs && !EXITING.load(Ordering::Acquire) {
            apply_protocol_prefs();
            touched_host = true;
        }
        if reconnect_orgb && !EXITING.load(Ordering::Acquire) {
            reconnect_openrgb_client();
            touched_host = true;
        }
        if reconnect_obs_op && !EXITING.load(Ordering::Acquire) {
            reconnect_obs();
            touched_host = true;
        }
        if retry_broker && !EXITING.load(Ordering::Acquire) {
            retry_chroma_broker_setup();
            touched_host = true;
        }
        if do_heartbeat && !EXITING.load(Ordering::Acquire) {
            heartbeat();
        }
        for (target, cb) in haptics {
            if EXITING.load(Ordering::Acquire) {
                return;
            }
            let msg = test_haptics_pulse_for(target.as_deref());
            cb(msg);
        }
        if EXITING.load(Ordering::Acquire) {
            return;
        }
        if touched_host || do_refresh || !callbacks.is_empty() || (do_heartbeat && active()) {
            let st = status();
            for cb in callbacks {
                cb(st.clone());
            }
        }
    }
}

/// Non-blocking UI-thread host status snapshot. Never acquires `HOST` or `SHM_LIFECYCLE`;
/// returns the latest cached status computed off-thread (seeding an async refresh on first call).
pub fn status_cached() -> Status {
    if let Some(st) = HOST_STATUS_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    {
        return st;
    }
    request_status_refresh(None);
    Status {
        active: active(),
        ..Status::default()
    }
}

/// Coalesced off-thread `apply_protocol_prefs()`. Safe to call from UI toggle/slider callbacks.
pub fn request_apply_protocol_prefs(on_done: Option<Box<dyn FnOnce(Status) + Send>>) {
    enqueue_host_op(|q| {
        q.apply_prefs = true;
        if let Some(cb) = on_done {
            push_bounded_status_cb(q, cb);
        }
    });
}

/// Coalesced off-thread `reconnect_openrgb_client()`. Safe to call from UI callbacks.
pub fn request_reconnect_openrgb_client(on_done: Option<Box<dyn FnOnce(Status) + Send>>) {
    enqueue_host_op(|q| {
        q.reconnect_orgb_client = true;
        if let Some(cb) = on_done {
            push_bounded_status_cb(q, cb);
        }
    });
}

/// Coalesced off-thread `reconnect_obs()`. Safe to call from UI callbacks.
pub fn request_reconnect_obs(on_done: Option<Box<dyn FnOnce(Status) + Send>>) {
    enqueue_host_op(|q| {
        q.reconnect_obs = true;
        if let Some(cb) = on_done {
            push_bounded_status_cb(q, cb);
        }
    });
}

/// Coalesced off-thread `retry_chroma_broker_setup()`. Safe to call from UI callbacks.
pub fn request_retry_chroma_broker_setup(on_done: Option<Box<dyn FnOnce(Status) + Send>>) {
    enqueue_host_op(|q| {
        q.retry_chroma_broker = true;
        if let Some(cb) = on_done {
            push_bounded_status_cb(q, cb);
        }
    });
}

/// Coalesced off-thread 1 Hz heartbeat (base-layer recovery, remote scene sync, SHM refresh).
/// Never acquires `HOST` or `SHM_LIFECYCLE` on the UI thread.
pub fn request_heartbeat() {
    if !active() {
        return;
    }
    enqueue_host_op(|q| {
        q.heartbeat = true;
    });
}

/// Coalesced off-thread status probe that updates `HOST_STATUS_CACHE` and invokes `on_done`.
pub fn request_status_refresh(on_done: Option<Box<dyn FnOnce(Status) + Send>>) {
    enqueue_host_op(|q| {
        q.refresh_status = true;
        if let Some(cb) = on_done {
            push_bounded_status_cb(q, cb);
        }
    });
}

/// Offload a haptics test pulse (`knob::demo` / `haptics::set_wideband`) to `neuron-host-ops`.
pub fn request_test_haptics_pulse(target: Option<String>, on_done: Box<dyn FnOnce(String) + Send>) {
    enqueue_host_op(|q| {
        push_bounded_haptics_test(q, target, on_done);
    });
}

pub fn begin_shutdown() {
    EXITING.store(true, Ordering::Release);
    if let Some(lock) = HOST_OPS.get() {
        let mut q = lock.lock().unwrap_or_else(PoisonError::into_inner);
        q.shutting_down = true;
        host_ops_cv().notify_all();
    }
}

pub fn stop_writers_for_shutdown() -> Result<(), String> {
    WYVRN_FETCH_CANCEL.store(true, Ordering::Release);
    // Serialize with any in-flight `bring_up()` so shutdown cannot miss a `bridge::attach`
    // constructing outside `HOST` (preserves strict `SHM_LIFECYCLE -> HOST` lock order).
    let _shm_lifecycle = SHM_LIFECYCLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let pausers: Vec<_> = guard().as_ref().into_iter().flat_map(|state| {
        state.bridge.surfaces.iter().filter_map(|surface| state.bridge.pauser(&surface.key))
    }).collect();
    if neuron_host::writer::WriterPauser::stop_all_and_wait(&pausers, Duration::from_millis(1500)) {
        Ok(())
    } else {
        Err("a hosted lighting writer still owns its device".into())
    }
}

fn guard() -> std::sync::MutexGuard<'static, Option<HostState>> {
    HOST.lock().unwrap_or_else(PoisonError::into_inner)
}

// ── The OBS follower: mirror, tally, hooks ─────────────────────────────────
//
// The connection (net.rs) publishes OBS's own announcements as retained bus
// signals (`obs.scene`, `obs.streaming`, …). This is the app-side subscriber
// that turns those signals into behavior — without it the inbound half of the
// integration would be a radio nobody listens to.

/// The app-side mirror of OBS's announced state. Everything here arrived as an
/// obs-websocket EVENT (or the identify-time resync) — announced by OBS, never
/// assumed. Read by the SYSTEM card and the `obs_get` macro probe; written
/// only by the follower thread; reset to default when the follower stops, so
/// a closed connection can't serve stale truth.
#[derive(Clone, Debug, Default)]
pub struct ObsSnapshot {
    pub connected: bool,
    pub scene: String,
    pub streaming: bool,
    pub recording: bool,
}

static OBS_MIRROR: Mutex<ObsSnapshot> = Mutex::new(ObsSnapshot {
    connected: false,
    scene: String::new(),
    streaming: false,
    recording: false,
});

/// Last-known OBS truth (see [`ObsSnapshot`]).
pub fn obs_snapshot() -> ObsSnapshot {
    OBS_MIRROR.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Keeps [`OBS_MIRROR`] current, feeds the lighting engine's broadcast slot
/// (what the `onair` data layer renders — the user paints WHERE and HOW it
/// shows; this thread only supplies the truth), and fires the `on_obs_*` hook
/// macros. One thread; Drop stops and joins it (which clears both the mirror
/// and the broadcast slot, so nothing downstream can serve a stale "live").
struct ObsFollower {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ObsFollower {
    /// `control` is the connection's command channel — the follower uses it to
    /// demand a full re-announcement (`ObsCmd::Resync`) when the kernel is
    /// reborn underneath it (see [`follow`]).
    fn start(handle: HostHandle, control: ObsControl) -> std::io::Result<ObsFollower> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        // ObsFollower owns this handle and joins it on Drop — routed through the handle-returning
        // primitive.
        let thread = crate::worker::spawn_named("neuron-obs-follow", move || {
            follow(handle, control, &flag);
        })?;
        Ok(ObsFollower { stop, thread: Some(thread) })
    }
}

impl Drop for ObsFollower {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Push the mirror's broadcast truth into the lighting engine's slot — the
/// feed the `onair` pattern reads each frame (see `neuron::lighting::Broadcast`).
fn publish_broadcast_from(m: &ObsSnapshot) {
    neuron::lighting::publish_broadcast(neuron::lighting::Broadcast {
        connected: m.connected,
        streaming: m.streaming,
        recording: m.recording,
    });
}

fn follow(handle: HostHandle, control: ObsControl, stop: &AtomicBool) {
    use std::sync::mpsc::RecvTimeoutError;
    // Previous values for the change-only hooks: None until first observed, so
    // the identify-time resync SEEDS state without firing go-live rituals for
    // a stream that was already running when neuron connected.
    let (mut prev_scene, mut prev_stream, mut prev_record) =
        (None::<String>, None::<bool>, None::<bool>);
    let mut rx = handle.subscribe("obs");
    // Set when the subscription dies (kernel rebirth): the reborn bus starts
    // EMPTY — its retained `obs.*` values died with the old kernel — while the
    // websocket to OBS survives, still believing everything is announced. The
    // mirror would keep serving the pre-crash scene/stream/record state until
    // OBS happened to change something. So on the resubscribe that follows,
    // demand a full re-announcement from the SOURCE (`ObsCmd::Resync` →
    // connected + the identify-time trio): the truth is re-read from OBS,
    // never assumed from what we remember.
    let mut reborn = false;
    while !stop.load(Ordering::Relaxed) {
        let sig = if let Some(r) = &rx { match r.recv_timeout(Duration::from_millis(250)) {
            Ok(s) => Some(s),
            Err(RecvTimeoutError::Timeout) => None,
            // Kernel rebirth closes subscriptions — resubscribe below.
            Err(RecvTimeoutError::Disconnected) => {
                rx = None;
                reborn = true;
                continue;
            }
        } } else {
            thread::sleep(Duration::from_millis(250));
            rx = handle.subscribe("obs");
            if rx.is_some() && reborn {
                reborn = false;
                control.send(ObsCmd::Resync);
            }
            continue;
        };
        if let Some(sig) = sig {
            // Mirror first (brief lock), then feed the lighting slot, hooks
            // last — the lock never spans a fire.
            let snap = {
                let mut m = OBS_MIRROR.lock().unwrap_or_else(PoisonError::into_inner);
                match (sig.path.as_str(), &sig.value) {
                    ("obs.connected", Value::Bool(b)) => m.connected = *b,
                    ("obs.streaming", Value::Bool(b)) => m.streaming = *b,
                    ("obs.recording", Value::Bool(b)) => m.recording = *b,
                    ("obs.scene", Value::Text(s)) => m.scene.clone_from(s),
                    // obs.mute.<input> stays bus-only for now (macros can
                    // obs_request their way to it).
                    _ => {}
                }
                m.clone()
            };
            publish_broadcast_from(&snap);
            match (sig.path.as_str(), &sig.value) {
                ("obs.streaming", Value::Bool(b)) => {
                    hook_on_change("on_obs_stream", &mut prev_stream, *b);
                }
                ("obs.recording", Value::Bool(b)) => {
                    hook_on_change("on_obs_record", &mut prev_record, *b);
                }
                ("obs.scene", Value::Text(s)) => {
                    hook_on_change("on_obs_scene", &mut prev_scene, s.clone());
                }
                _ => {}
            }
        }
    }
    // Teardown: reset the mirror AND the lighting feed so nothing serves a
    // stale truth after we're gone — an `onair` layer goes dark the moment
    // the connection that vouched for it does.
    *OBS_MIRROR.lock().unwrap_or_else(PoisonError::into_inner) = ObsSnapshot::default();
    publish_broadcast_from(&ObsSnapshot::default());
}

/// Fire the named hook macro when a value CHANGES. The first observation only
/// seeds `prev` (see the resync note in [`follow`]). The macro must exist on
/// disk; fired async so the follower never blocks on it; whatever the macro
/// does is arm-gated inside the sidecar like every other fire.
fn hook_on_change<T: PartialEq>(hook: &str, prev: &mut Option<T>, now: T) {
    let changed = prev.as_ref().is_some_and(|p| *p != now);
    *prev = Some(now);
    if changed && neuron::action::input_armed() && neuron::macros::macro_host::load_macro(hook).is_some() {
        let ctx = neuron::macros::Context::capture();
        let _ = neuron::macros::macro_host().fire_async(hook, &ctx);
    }
}

// ── The host events listener: bus pokes instead of pure polling ────────────
//
// Adapters already publish `host.chroma.session`, `host.chroma.closed`,
// `host.openrgb.client`, `host.openrgb.disconnected`, `host.layer.released`
// on the bus, but nothing consumed them — the UI found out by polling on a
// fixed cadence instead. This listener is the one subscriber: it doesn't
// interpret the signals, it just proves "something host-shaped happened" so
// pollers can react sooner than their own cadence without each needing their
// own bus subscription.

/// Bumped by [`HostEventsListener`] on every bus signal published under the `host` prefix. Two
/// independent pollers read it (the lighting preview tick's foreign-owner strip, the SYSTEM
/// status refresh) — a single consumed bool would let whichever one checks first starve the
/// other, so instead this is a monotonic counter and each caller keeps its OWN last-seen value,
/// comparing via [`take_host_events_dirty`].
static HOST_EVENTS_STAMP: AtomicU64 = AtomicU64::new(0);

/// Has a `host.*` bus event landed since `last_seen`'s previous check? Updates `last_seen` to the
/// current stamp either way, so the next call only reports events newer than this one. Callers
/// own their `last_seen` cell — one per independent poller (see [`HOST_EVENTS_STAMP`]'s doc).
pub fn take_host_events_dirty(last_seen: &std::cell::Cell<u64>) -> bool {
    let now = HOST_EVENTS_STAMP.load(Ordering::Relaxed);
    let dirty = now != last_seen.get();
    last_seen.set(now);
    dirty
}

/// Subscribed at bring-up to the bus's `host` prefix (segment-aware: matches `host.chroma.session`,
/// `host.layer.released`, … but not e.g. `hostage.foo`); its only job is bumping
/// [`HOST_EVENTS_STAMP`] so pollers elsewhere can react without each running their own bus
/// consumer. Mirrors [`ObsFollower`]'s stop-flag-plus-join shutdown story; unlike the OBS follower
/// it touches no shared state on teardown (nothing to reset), so its Drop position inside
/// [`HostState`] isn't load-bearing.
struct HostEventsListener {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl HostEventsListener {
    fn start(handle: HostHandle) -> std::io::Result<HostEventsListener> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        // HostEventsListener owns this handle and joins it on Drop — routed through the
        // handle-returning primitive.
        let thread = crate::worker::spawn_named("neuron-host-events", move || {
            host_events_loop(handle, &flag);
        })?;
        Ok(HostEventsListener { stop, thread: Some(thread) })
    }
}

impl Drop for HostEventsListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The listener loop: resubscribe across a kernel rebirth (same dance as [`follow`]), and bump
/// the stamp on every signal delivered — including the retained snapshot a fresh subscribe
/// replays, which is harmless (it only makes the very first poll after bring-up see "dirty").
fn host_events_loop(handle: HostHandle, stop: &AtomicBool) {
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
    let mut rx_host = handle.subscribe("host");
    let mut rx_wyvrn = handle.subscribe("wyvrn");
    while !stop.load(Ordering::Relaxed) {
        // Drain any queued WYVRN telemetry events (`wyvrn.active_game`, `wyvrn.last_event`,
        // `wyvrn.haptic_active`, `wyvrn.event_count`) so the UI refreshes immediately without
        // waiting on a separate thread.
        if let Some(rw) = &rx_wyvrn {
            loop {
                match rw.try_recv() {
                    Ok(_) => {
                        HOST_EVENTS_STAMP.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        rx_wyvrn = None;
                        break;
                    }
                }
            }
        } else {
            rx_wyvrn = handle.subscribe("wyvrn");
        }
        if let Some(r) = &rx_host {
            match r.recv_timeout(Duration::from_millis(125)) {
                Ok(_) => {
                    HOST_EVENTS_STAMP.fetch_add(1, Ordering::Relaxed);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    rx_host = None;
                    rx_wyvrn = None;
                }
            }
        } else {
            thread::sleep(Duration::from_millis(125));
            rx_host = handle.subscribe("host");
            if rx_wyvrn.is_none() {
                rx_wyvrn = handle.subscribe("wyvrn");
            }
        }
    }
}

/// The SYSTEM card's honest readout: what's on, what actually BOUND (a taken
/// port — real Synapse, another instance — shows as serving=false even while
/// the gate is on), and how many devices the bridge speaks for.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub active: bool,
    pub devices: usize,
    pub game_devices: Vec<GameDeviceScope>,
    pub chroma_serving: bool,
    /// The NATIVE (Win32 SHM) Chroma face — neuron being the Chroma server itself:
    /// whether it's serving, and (when a game is on the keys) a pure-telemetry readout
    /// of what it's painting.
    pub chroma_native_serving: bool,
    /// True when the native Chroma broker also exposes the 15th WYVRN event-ring section.
    pub wyvrn_ready: bool,
    pub chroma_native_game: Option<NativeChroma>,
    /// Why the native (SHM) Chroma face isn't serving, when it isn't and a reason was captured:
    /// distinguishes "needs elevation" from "Razer's server already owns the objects". `None`
    /// when it IS serving, or the host is down. Drives the elevation-vs-generic status branch.
    pub chroma_native_error: Option<String>,
    pub openrgb_serving: bool,
    pub openrgb_client_live: bool,
    pub openrgb_client_devices: usize,
    pub openrgb_client_error: String,
    /// Declared `openrgb-remote:*` surfaces sorted by key, for the inline Connections drawer.
    pub openrgb_remote_devices: Vec<String>,
    /// True when `[lighting.remote]` explicitly overrides local-edit mirroring.
    pub openrgb_remote_explicit: bool,
    /// OBS has actually authenticated (vs merely attempting). Drives the
    /// "connected to OBS" vs "connecting" copy.
    pub obs_connected: bool,
    /// OBS's own announcements, from the follower's mirror: the current program
    /// scene, and whether the stream / recording are running. Empty/false when
    /// not connected — the card shows what OBS SAID, never a guess.
    pub obs_scene: String,
    pub obs_streaming: bool,
    pub obs_recording: bool,
    /// The LIVE protocol clients, per adapter: Chroma game sessions (TTL-honest)
    /// and `OpenRGB` tool connections (socket-scoped), each cross-referenced
    /// against the arbiter's claims — so the card can say "Overwatch is
    /// painting your keyboard" from the same leased truth the boards obey.
    pub chroma_http_error: Option<String>,
    /// `(present, total)` protected broker `Global\{GUID}` sections (`15/15` = WYVRN-ready,
    /// `14/15` = older broker upgrade needed, `0/15` = not installed). `(0, 0)` off Windows.
    pub chroma_shm_sections: (usize, usize),
    /// Live status of the elevated Chroma broker setup helper (empty when idle).
    #[allow(clippy::struct_field_names)]
    pub chroma_setup_status: String,
    /// True while the Chroma broker setup helper is checking or awaiting elevation.
    pub chroma_setup_busy: bool,
    /// All live native Chroma SHM client process names currently registered.
    pub chroma_shm_roster: Vec<String>,
    /// Live WYVRN (SetEventName + Sensa HD haptics) telemetry snapshot.
    pub wyvrn: WyvrnStatus,
    /// Per-surface arbiter ownership truth (honest winner + runner-up, including WYVRN).
    pub surface_owners: Vec<SurfaceOwner>,
    pub chroma_clients: Vec<ClientStatus>,
    pub openrgb_clients: Vec<ClientStatus>,
}

/// Per-device haptic participation + gain snapshot for `LIGHTING → VISITORS`.
#[derive(Clone, Debug, Default)]
pub struct HapticDeviceStatus {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub gated: bool,
    pub enabled: bool,
    pub gain: f32,
}

/// Live WYVRN game integration and Sensa HD / ERM haptics snapshot for the UI.
#[derive(Clone, Debug, Default)]
pub struct WyvrnStatus {
    pub active: bool,
    pub active_game: String,
    pub pid: u32,
    pub catalog_games: usize,
    pub overlay_present: bool,
    pub catalog_source: String,
    pub runtime_ok: bool,
    pub runtime_label: String,
    pub runtime_detail: String,
    pub synapse_running_services: u32,
    pub synapse_running_procs: u32,
    pub catalog_fetch_busy: bool,
    pub catalog_fetch_status: String,
    pub event_count: u64,
    pub last_event: String,
    pub haptic_active: bool,
    pub wideband_sinks: Vec<String>,
    pub gamepad_sinks: Vec<String>,
    pub haptic_devices: Vec<HapticDeviceStatus>,
    /// True when a wideband haptic headset is connected but `NEURON_SENSA_WRITE=1` is off.
    pub sensa_write_gated: bool,
}

/// Per-surface arbiter ownership truth row for LIGHTING → VISITORS.
#[derive(Clone, Debug, Default)]
pub struct SurfaceOwner {
    pub surface: String,
    pub winner: String,
    pub runner_up: String,
    pub live: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GameDeviceScope {
    pub id: String,
    pub name: String,
}

/// What the native Chroma (SHM) server sees a game painting right now — pure telemetry
/// (game name, lit device count, effect kind), read straight from the decoded protocol.
#[derive(Clone, Debug, Default)]
pub struct NativeChroma {
    /// The game, resolved from its PID (the Chroma registry leaves the name blank
    /// against our own server); `"a game"` if the PID can't be named.
    pub game: String,
    /// Device classes currently showing a lit frame.
    pub devices: usize,
    /// Effect kind the game is painting (`custom`, `static`, `wave`, …).
    pub effect: String,
    pub streams: Vec<NativeChromaStream>,
    /// The name of whoever is actually winning the surfaces this game is claiming, when it's
    /// nobody the game itself — cross-referenced against the ARBITER's live claims, not the raw
    /// telemetry above (which only ever describes what the SHM face decoded, never who else is on
    /// top of it). `None` when the game wins at least one of its claimed surfaces; `Some(name)`
    /// when a foreign owner (a REST Chroma client, an `OpenRGB` tool) tops every one of them — the
    /// game is connected and painting into shared memory, but the board shows someone else.
    pub covered_by: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NativeChromaStream {
    pub device: String,
    pub effect: String,
    pub timestamp_ms: u32,
    pub lit: usize,
    pub total: usize,
    pub colors: Vec<(u8, u8, u8)>,
}

/// One connected protocol client, as the CONNECTIONS card reads it.
#[derive(Clone, Debug)]
pub struct ClientStatus {
    /// The name it announced (a Chroma init title, an `OpenRGB` `SET_CLIENT_NAME`);
    /// "" = connected but never named itself.
    pub name: String,
    /// The surface kinds ("keyboard", "mouse", …) where this client currently
    /// holds the TOPMOST claim — what it is visibly painting right now.
    pub painting: Vec<String>,
    /// It holds at least one claim somewhere (painting OR layered underneath).
    /// false = connected but idle: it hasn't asked to paint anything yet.
    pub has_claim: bool,
    /// It holds a claim but its face's paint STRENGTH is 0 — connected, leased, and honestly
    /// invisible (the user dialled this family to nothing). Lets the card say "connected but
    /// muted" instead of implying it's painting.
    pub muted: bool,
}

/// Boot-time start, honoring the persisted preference (default OFF). The
/// `NEURON_HOST` env var stays as a developer override in both directions.
///
/// A failed bring-up is LOGGED but the persisted preference is left INTACT: the pref records the
/// user's INTENT, and a boot-time failure (election lost to a transient second instance, a
/// registry hiccup) shouldn't overwrite intent — the next clean launch should try again. The UI
/// shows the LIVE truth instead: `refresh_host_status` reads `active()`, never the pref, so a
/// failed boot can't paint the Connections toggle green over a dead host.
pub fn start() {
    START_ATTEMPTED.store(true, Ordering::Relaxed);
    let on = match std::env::var("NEURON_HOST") {
        Ok(v) if v == "0" || v.eq_ignore_ascii_case("off") => false,
        Ok(v) if v == "1" || v.eq_ignore_ascii_case("on") => true,
        _ => crate::prefs::host_enabled(),
    };
    if !on {
        return;
    }
    let _shm_lifecycle = SHM_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !bring_up() {
        eprintln!(
            "neuron-host: boot-time enable failed (election lost or registry error) — \
             connections stay OFF this session; the saved preference is preserved"
        );
    }
}

/// Startup-order contract probe: has `start()` run yet (regardless of whether the host actually
/// came up)? `main.rs`'s `build_window` runs `restore_lighting`, which needs the host's routing
/// decision already made — even a decided-OFF host still means the decision was made, so this
/// tracks the call, not [`active`].
static START_ATTEMPTED: AtomicBool = AtomicBool::new(false);

pub fn start_attempted() -> bool {
    START_ATTEMPTED.load(Ordering::Relaxed)
}

/// The SYSTEM master toggle. Returns a user-facing status line (house style).
/// After enabling, the caller should re-apply the current lighting so the
/// base layer lands (glue does this); after disabling, likewise — the app's
/// own stream takes back over.
pub fn set_enabled(on: bool) -> String {
    let _shm_lifecycle = SHM_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut g = guard();
    match (on, g.is_some()) {
        (true, true) => "connections already open".into(),
        (false, false) => "connections already closed".into(),
        (true, false) => {
            // Release `HOST` before constructing sockets, bridge writers, SHM, and OBS/OpenRGB
            // clients; `SHM_LIFECYCLE` remains held to serialize lifecycle transitions.
            drop(g);
            if bring_up() {
                let s = status();
                format!(
                    "connections open — {} device(s), chroma {}, openrgb {}",
                    s.devices,
                    if s.chroma_serving {
                        "serving"
                    } else {
                        "port busy"
                    },
                    if s.openrgb_serving {
                        "serving"
                    } else {
                        "port busy"
                    },
                )
            } else {
                // The pref keeps the user's opt-in (glue persists INTENT, mirroring the boot
                // path), so a transient failure — another neuron holding the election, a
                // registry hiccup — is retried next launch instead of silently un-opting.
                "connections couldn't open (another neuron may own the machine — see log); \
                 staying opted in, will retry next launch"
                    .into()
            }
        }
        (false, true) => {
            // Drop = join kernel + writers + accept loops + the OBS thread OUTSIDE `HOST` so UI
            // status queries never block on `MaskGuard::drop` / `WyvrnPump::drop`.
            neuron::obs_hook::clear_sink();
            if let Some(s) = g.as_ref() {
                if let Some(c) = s.orgb_client.as_ref() {
                    c.begin_stop();
                }
            }
            let retired = g.take();
            HOST_ACTIVE.store(false, Ordering::Release);
            WYVRN_READY.store(false, Ordering::Release);
            REMOTE_SURFACES_PRESENT.store(false, Ordering::Release);
            drop(g);
            drop(retired);
            let _ = status();
            "connections closed".into()
        }
    }
}

/// Map a paint-mode string to its arbiter blend mode. The one mapping both lanes share:
/// "replace"=>Over, "boost"=>Add, "tint"=>Multiply, anything else ("merge")=>Screen.
fn blend_from_mode_str(mode: &str) -> BlendMode {
    match mode {
        "replace" => BlendMode::Over,
        "boost" => BlendMode::Add,
        "tint" => BlendMode::Multiply,
        _ => BlendMode::Screen,
    }
}

/// Push both external-paint lanes' current prefs into their live policies. The UNIVERSAL
/// hands-off list gates BOTH (built once, applied to each); each lane additionally reads its own
/// (mode, strength, fade) from its prefs. Called on any protocol-pref change.
fn refresh_paint_policies(
    chroma_policy: &PaintPolicy,
    openrgb_policy: &PaintPolicy,
    bridge: &Bridge,
) {
    let disabled: HashSet<String> =
        crate::prefs::host_paint_disabled_devices().into_iter().collect();
    let disabled_keys: HashSet<String> =
        disabled.iter().filter_map(|id| bridge.key_for_unit(id).cloned()).collect();
    // `None` = every surface allowed; `Some(set)` = only these surfaces. Built once, shared.
    let surfaces = (!disabled.is_empty()).then(|| {
        bridge
            .surfaces
            .iter()
            .filter(|surface| !disabled_keys.contains(&surface.key))
            .map(|surface| surface.key.clone())
            .collect::<HashSet<_>>()
    });
    chroma_policy.update(
        blend_from_mode_str(&crate::prefs::host_chroma_paint_mode()),
        crate::prefs::host_chroma_paint_strength(),
        crate::prefs::host_chroma_paint_fade_ms(),
        surfaces.clone(),
    );
    let (hue_shift, saturation, brightness) = crate::prefs::host_chroma_lens();
    chroma_policy.set_lens(neuron_host::paint::Lens { hue_shift, saturation, brightness });
    openrgb_policy.update(
        blend_from_mode_str(&crate::prefs::host_openrgb_paint_mode()),
        crate::prefs::host_openrgb_paint_strength(),
        crate::prefs::host_openrgb_paint_fade_ms(),
        surfaces,
    );
}

fn game_device_scope(bridge: &Bridge) -> Vec<GameDeviceScope> {
    let mut out: Vec<GameDeviceScope> = bridge
        .unit_surfaces()
        .into_iter()
        .filter_map(|(id, key)| {
            let surface = bridge.surfaces.iter().find(|surface| surface.key == key)?;
            Some(GameDeviceScope { id, name: surface.name.clone() })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Re-apply the per-protocol gates while running: bind a newly-enabled server,
/// drop a newly-disabled one, connect/disconnect OBS. No-op when connections
/// are closed.
/// Serializes native Chroma SHM (`ShmServer` / `MaskGuard` / `WyvrnPump`) teardown and creation
/// outside `HOST` so a rapid OFF -> ON toggle or `heartbeat()` retry never races `MaskGuard::drop`
/// and falsely reports `AlreadyServing`. Lock order: ALWAYS `SHM_LIFECYCLE` before `HOST`.
static SHM_LIFECYCLE: Mutex<()> = Mutex::new(());

fn retire_native_chroma(s: &mut HostState) -> Option<ChromaShm> {
    WYVRN_READY.store(false, Ordering::Release);
    let shm = s.chroma_shm.take()?;
    s.handle.release_owner(shm.src);
    #[cfg(windows)]
    {
        if let Some(ref pump) = shm.wyvrn {
            pump.stop.store(true, Ordering::Release);
        }
        let wyvrn_id = shm.wyvrn_owner.load(Ordering::Acquire);
        if wyvrn_id != 0 {
            s.handle.release_owner(SourceId(wyvrn_id));
        }
    }
    Some(shm)
}

#[cfg(all(windows, not(test)))]
pub(crate) fn release_legacy_chroma() {
    let _lifecycle = SHM_LIFECYCLE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    if wyvrn_ring_ready(s.chroma_shm.as_ref()) {
        return;
    }
    // A limited tray holding the old native server's mutex prevents the new broker from seeding.
    let retired = retire_native_chroma(s);
    s.chroma_native_retry_at = Instant::now();
    drop(g);
    drop(retired);
}

pub fn apply_protocol_prefs() {
    let _shm_lifecycle = SHM_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut retired_clients: Vec<OrgbClientConn> = Vec::new();
    let mut retired_shm = None;
    let mut retired_chroma = None;
    let mut retired_orgb = None;
    let mut retired_obs = None;
    let mut retired_obs_follow = None;
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    refresh_paint_policies(&s.chroma_policy, &s.openrgb_policy, &s.bridge);
    let want_chroma = crate::prefs::host_chroma();
    let want_orgb = crate::prefs::host_openrgb();
    match (want_chroma, s.chroma.is_some()) {
        (true, false) => {
            match ChromaHttpServer::bind_with_policy(
                CHROMA_ADDR,
                s.handle.clone(),
                Arc::clone(&s.chroma_policy),
            ) {
                Ok(srv) => {
                    s.chroma = Some(srv);
                    s.chroma_http_error = None;
                }
                Err(err) => {
                    eprintln!("neuron-host: Chroma HTTP bind failed on {CHROMA_ADDR}: {err}");
                    s.chroma = None;
                    s.chroma_http_error = Some(err.to_string());
                }
            }
        }
        (false, true) => {
            // Off reads as off at once: release the REST sessions' layers rather than leaving
            // them to paint until their leases lapse. Drop then joins the accept loop.
            if let Some(chroma) = s.chroma.take() {
                for (owner, _) in chroma.sessions() {
                    s.handle.release_owner(owner);
                }
                retired_chroma = Some(chroma);
            }
            s.chroma_http_error = None;
        }
        (false, false) => {
            s.chroma_http_error = None;
        }
        (true, true) => {}
    }
    // The native (SHM) face of the same switch: bring the server up, or release its game
    // layers (which drops the last `Arc`, unmapping the objects) — so the game lighting
    // fades away and the user's lighting owns the board again.
    match (want_chroma, s.chroma_shm.is_some()) {
        (true, false) => {
            let mut h = s.handle.clone();
            let (shm, err) = spawn_chroma_shm(&s.bridge, &mut h, Arc::clone(&s.chroma_policy), true);
            WYVRN_READY.store(wyvrn_ring_ready(shm.as_ref()), Ordering::Release);
            s.chroma_shm = shm;
            s.chroma_native_error = err;
            s.chroma_native_retry_at = Instant::now() + Duration::from_secs(5);
        }
        (false, true) => {
            retired_shm = retire_native_chroma(s);
            s.chroma_native_error = None;
        }
        (false, false) => {
            // Chroma is off with nothing to tear down — but a PRIOR failed spawn can
            // have left a stale "needs elevation" error. An intentionally-off face has
            // no error to report, so clear it (status honesty: off must read as off).
            s.chroma_native_error = None;
        }
        _ => {} // (true, true): already serving — its error was cleared on spawn.
    }
    let was_orgb = s.orgb.is_some();
    match (want_orgb, was_orgb) {
        (true, false) => {
            s.orgb = OrgbServer::bind_with_policy_and_slot(
                OPENRGB_ADDR,
                s.handle.clone(),
                Arc::clone(&s.openrgb_policy),
                Some(s.orgb_self_slot.clone()),
            )
            .ok();
        }
        (false, true) => retired_orgb = s.orgb.take(),
        _ => {}
    }
    let orgb_just_bound = !was_orgb && s.orgb.is_some();
    match (crate::prefs::host_openrgb_client(), s.orgb_client.is_some()) {
        (true, false) => connect_orgb_client(s),
        (true, true) if orgb_just_bound => {
            if let Some(old) = s.orgb_client.take() {
                old.begin_stop();
                retired_clients.push(old);
            }
            prune_remote_base_layers(s);
            connect_orgb_client(s);
        }
        (false, true) => {
            if let Some(old) = s.orgb_client.take() {
                old.begin_stop();
                retired_clients.push(old);
            }
            prune_remote_base_layers(s);
        }
        _ => {}
    }
    match (crate::prefs::host_obs(), s.obs.is_some()) {
        (true, false) => connect_obs(s),
        (false, true) => {
            retired_obs = s.obs.take();
            retired_obs_follow = s.obs_follow.take();
            neuron::obs_hook::clear_sink();
        }
        _ => {}
    }
    drop(g);
    drop(retired_chroma);
    drop(retired_orgb);
    drop(retired_obs);
    drop(retired_obs_follow);
    drop(retired_shm);
    if !retired_clients.is_empty() {
        let _ = crate::worker::spawn_detached("neuron-orgb-retire", move || drop(retired_clients));
    }
}

/// Re-establish the OpenRGB client connection against the saved address.
pub fn reconnect_openrgb_client() {
    let mut retired: Option<OrgbClientConn> = None;
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    if s.orgb_client.is_some() || crate::prefs::host_openrgb_client() {
        if let Some(old) = s.orgb_client.take() {
            old.begin_stop();
            retired = Some(old);
        }
        prune_remote_base_layers(s);
        if crate::prefs::host_openrgb_client() {
            connect_orgb_client(s);
        }
    }
    drop(g);
    if let Some(old) = retired {
        let _ = crate::worker::spawn_detached("neuron-orgb-retire", move || drop(old));
    }
}

fn connect_orgb_client(s: &mut HostState) {
    let addr = crate::prefs::host_openrgb_client_addr();
    let blocked = Arc::new(|| {
        neuron::writes::writes_paused()
            || !neuron::ambient_workplace::active_workplace_policy_arc().allow_lighting
    });
    match OrgbClientConn::start_with_options(
        &addr,
        s.orgb_self_slot.clone(),
        s.handle.clone(),
        blocked,
    ) {
        Ok(conn) => s.orgb_client = Some(conn),
        Err(err) => eprintln!("neuron-host: OpenRGB client failed to start: {err}"),
    }
}

fn prune_remote_base_layers(s: &mut HostState) {
    let stale: Vec<String> = s
        .base
        .keys()
        .filter(|k| k.starts_with(REMOTE_SURFACE_PREFIX))
        .cloned()
        .collect();
    let mut h = s.handle.clone();
    for key in stale {
        if let Some(layer) = s.base.remove(&key).and_then(|old| old.layer) {
            h.release(layer);
        }
    }
}

/// Re-establish the OBS connection with the current password (called after the
/// password field changes, so a corrected secret takes effect without toggling
/// OBS off and on). No-op unless OBS is currently on.
pub fn reconnect_obs() {
    let (retired_obs, retired_follow) = {
        let mut g = guard();
        let Some(s) = g.as_mut() else { return };
        if s.obs.is_some() {
            let old_obs = s.obs.take();
            let old_follow = s.obs_follow.take();
            neuron::obs_hook::clear_sink();
            connect_obs(s);
            (old_obs, old_follow)
        } else {
            (None, None)
        }
    };
    drop(retired_obs);
    drop(retired_follow);
}

/// Bring up the OBS connection, install the act-verb forwarder (so any macro's
/// `obs_*` verb reaches OBS), and start the follower (so OBS's own events reach
/// the mirror, the tally, and the `on_obs_*` hook macros). The obs-websocket
/// password comes from prefs; `NEURON_OBS_PASSWORD` overrides (blank = a
/// passwordless OBS — the common local default).
fn connect_obs(s: &mut HostState) {
    let pw = crate::prefs::host_obs_password();
    let conn = match ObsConnection::start(OBS_ADDR, &pw, s.handle.clone()) {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("neuron-host: OBS listener failed to start: {err}");
            return;
        }
    };
    let control = conn.control();
    neuron::obs_hook::set_sink(Box::new(move |verb, arg| {
        // ── SENSE: `obs_get(probe)` reads the follower's mirror — no websocket
        // round-trip, and honest: everything in it was ANNOUNCED by OBS
        // (resynced at identify), never assumed. Reads are never arm-gated.
        if verb == "obs_get" {
            let m = obs_snapshot();
            let probe = arg.as_str().unwrap_or("scene");
            if probe == "connected" {
                return (true, m.connected.to_string());
            }
            if !m.connected {
                return (false, "OBS not connected".into());
            }
            return match probe {
                "scene" => (true, m.scene),
                "streaming" => (true, m.streaming.to_string()),
                "recording" => (true, m.recording.to_string()),
                other => (
                    false,
                    format!(
                        "obs_get: unknown probe '{other}' (scene|streaming|recording|connected)"
                    ),
                ),
            };
        }
        let a = arg.as_str().unwrap_or("toggle");
        let (cmd, msg): (ObsCmd, String) = match verb {
            "obs_scene" => match arg.as_str() {
                Some(name) if !name.is_empty() => {
                    (ObsCmd::SetScene(name.into()), format!("obs scene → {name}"))
                }
                _ => {
                    return (
                        false,
                        "obs_scene(name): name must be a non-empty string".into(),
                    )
                }
            },
            "obs_stream" => match a {
                "start" => (ObsCmd::StartStream, "obs stream → start".into()),
                "stop" => (ObsCmd::StopStream, "obs stream → stop".into()),
                _ => (ObsCmd::ToggleStream, "obs stream → toggle".into()),
            },
            "obs_record" => match a {
                "start" => (ObsCmd::StartRecord, "obs record → start".into()),
                "stop" => (ObsCmd::StopRecord, "obs record → stop".into()),
                // pause ⇄ resume the running recording (obs-websocket's own toggle)
                "pause" | "resume" => (
                    ObsCmd::Raw {
                        request_type: "ToggleRecordPause".into(),
                        data: String::new(),
                    },
                    "obs record → pause/resume".into(),
                ),
                _ => (ObsCmd::ToggleRecord, "obs record → toggle".into()),
            },
            // The replay buffer — the "clip that!" button. Blank/save = write the clip to disk;
            // start/stop run the buffer itself (it must be running before a save can land).
            "obs_replay" => match a {
                "start" => (
                    ObsCmd::Raw {
                        request_type: "StartReplayBuffer".into(),
                        data: String::new(),
                    },
                    "obs replay → start".into(),
                ),
                "stop" => (
                    ObsCmd::Raw {
                        request_type: "StopReplayBuffer".into(),
                        data: String::new(),
                    },
                    "obs replay → stop".into(),
                ),
                _ => (
                    ObsCmd::Raw {
                        request_type: "SaveReplayBuffer".into(),
                        data: String::new(),
                    },
                    "obs replay → save clip".into(),
                ),
            },
            "obs_mute" => {
                let name = arg.as_str().unwrap_or("Mic/Aux");
                (
                    ObsCmd::ToggleMute(name.into()),
                    format!("obs mute → {name}"),
                )
            }
            // The whole obs-websocket API, no new code per request: a bare
            // request-type string, or {"type": ..., "data": {...}}. Requests
            // are fire-and-forget (responses don't route back to the macro).
            "obs_request" => {
                let (rt, data) = match (arg.as_str(), arg.get("type").and_then(|t| t.as_str())) {
                    (Some(t), _) => (t.to_string(), String::new()),
                    (None, Some(t)) => (
                        t.to_string(),
                        arg.get("data").map(std::string::ToString::to_string).unwrap_or_default(),
                    ),
                    _ => (String::new(), String::new()),
                };
                if rt.is_empty() {
                    return (
                        false,
                        r#"obs_request: pass "RequestType" or {"type": ..., "data": {...}}"#
                            .into(),
                    );
                }
                let m = format!("obs request → {rt}");
                (ObsCmd::Raw { request_type: rt, data }, m)
            }
            other => return (false, format!("unknown obs verb '{other}'")),
        };
        // HONEST CONTROL: the sink is installed while the OBS gate is on, but the
        // gate being on doesn't mean OBS is actually there — it may be closed,
        // misconfigured, or still reconnecting, in which case `control.send` drops
        // the command (the reconnect loop even drains its queue). Gate on the same
        // announced-connection truth the `obs_get` sense path reads, so a control
        // verb reports failure when nothing was sent instead of a false "→ start".
        if !obs_snapshot().connected {
            return (
                false,
                "OBS not connected (open SYSTEM \u{2192} CONNECTIONS)".into(),
            );
        }
        control.send(cmd);
        (true, msg)
    }));
    // The follower gets the connection's control channel so a kernel rebirth can
    // demand a fresh resync from OBS (the reborn bus starts empty — see `follow`).
    let follow_control = conn.control();
    let follower = match ObsFollower::start(s.handle.clone(), follow_control) {
        Ok(follower) => follower,
        Err(err) => {
            neuron::obs_hook::clear_sink();
            eprintln!("neuron-host: OBS follower failed to start: {err}");
            return;
        }
    };
    s.obs = Some(conn);
    s.obs_follow = Some(follower);
}

/// The live native-Chroma face: the server handle (kept alive so the `Global\` objects
/// persist) and the ONE source id all its fading game layers are claimed under, so a
/// runtime toggle can release them as a unit. `Arc<ShmServer>` on Windows; a zero-sized
/// stand-in elsewhere so the [`HostState`] field type stays uniform.
#[cfg(windows)]
type ChromaShmHandle = std::sync::Arc<neuron_host::adapters::chroma_shm::server::ShmServer>;
#[cfg(not(windows))]
type ChromaShmHandle = std::sync::Arc<()>;

/// One native-Chroma game layer's re-claim recipe: enough to rebuild an identical
/// [`ChromaShmLayer`] when its lease lapses (idle expiry or a kernel rebirth), keyed to the
/// surface it paints. `id` tracks the live arbiter layer for [`refresh`](HostApi::refresh).
struct ShmLayer {
    key: String,
    device_type: u8,
    leds: usize,
    id: LayerId,
}

/// The native-Chroma face's live state. The game layers are **Heartbeat-leased**, NOT Pinned:
/// [`refresh_chroma_shm`] pushes their deadline out each host tick while a game is connected
/// (plus the fade-out grace, plus the warm pre-first-game window). Once a game that was live has
/// been gone longer than that grace, the host stops refreshing — the leases lapse and the arbiter
/// sweeps the layers, so the user's base lighting returns **structurally** (the crate's one
/// "no stuck lighting" rule), never by trust in the layer's own alpha ramp. The ramp stays as
/// the cosmetic crossfade; the lease is the safety net.
struct ChromaShm {
    handle: ChromaShmHandle,
    src: SourceId,
    /// Per-surface game layers (see [`ShmLayer`]) — empty off Windows.
    layers: Vec<ShmLayer>,
    /// The last tick a game was observed connected. Drives the fade-out grace: the host keeps
    /// refreshing until this ages past [`SHM_FADE_GRACE`], letting the crossfade finish before
    /// the leases are allowed to lapse. `None` = no game seen yet.
    last_live: Option<Instant>,
    /// Shared paint policy read live by every native Chroma layer.
    policy: Arc<PaintPolicy>,
    /// The PID [`refresh_chroma_shm`] saw active as of the last tick (`None` = no game has been
    /// seen since this face came up, or since the one that was here left). Lets it detect a fresh
    /// ACTIVATION — a game connecting, or a different game taking over from the one that was
    /// here — and raise the existing layers so the newly-active painter gets the newest (i.e. topmost
    /// within its priority band) seq, instead of forever holding the lowest seq it was born with
    /// at host bring-up. See the "seq fairness" note in `refresh_chroma_shm`.
    last_shm_game_pid: Option<u32>,
    /// The Chroma lab's read-only scene tap over the same server; stopped and joined on drop.
    #[cfg(windows)]
    _lab: Option<crate::chroma_lab::Tap>,
    /// The WYVRN SetEventName ring-buffer pump (Chroma + Sensa haptics + bus events); stopped and
    /// joined cleanly on drop before `_host` tears down.
    #[cfg(windows)]
    wyvrn: Option<WyvrnPump>,
    #[cfg(windows)]
    wyvrn_active: Arc<AtomicBool>,
    #[cfg(windows)]
    wyvrn_owner: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(windows)]
    wyvrn_status: Arc<Mutex<WyvrnStatus>>,
}

/// 30 Hz background pump that reads `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}` via
/// `ShmServer::poll_wyvrn_events`, feeds [`neuron_host::adapters::wyvrn::WyvrnAdapter`], paints
/// into `HostHandle`, and forwards evaluated Sensa HD haptics to wideband & gamepad sinks.
#[cfg(windows)]
static WYVRN_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static WYVRN_CATALOG_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static SYNAPSE_CHECK_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static SYNAPSE_WATCH_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
static WYVRN_FETCH_CANCEL: AtomicBool = AtomicBool::new(false);

/// Ask the WYVRN pump to re-check running Razer services/processes immediately and keep checking
/// once per second for 30 s (e.g. right after an elevated `--purge-synapse` UAC launch).
pub fn request_synapse_recheck() {
    #[cfg(windows)]
    {
        SYNAPSE_CHECK_EPOCH.fetch_add(1, Ordering::AcqRel);
        *SYNAPSE_WATCH_UNTIL.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Instant::now() + Duration::from_secs(30));
    }
}

#[derive(Default)]
struct WyvrnFetchState {
    busy: bool,
    status: String,
}

static WYVRN_CATALOG_FETCH: Mutex<WyvrnFetchState> = Mutex::new(WyvrnFetchState {
    busy: false,
    status: String::new(),
});

#[cfg(windows)]
fn system_rzchromatic_path() -> Option<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = vec![0u16; 512];
    // SAFETY: buf is a writable UTF-16 buffer matching the length passed.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    Some(std::path::PathBuf::from(OsString::from_wide(&buf[..n])).join("RzChromatic64.dll"))
}

/// Verify Windows Authenticode trust and confirm the embedded signer certificate simple name
/// is `"Razer USA Ltd."`, matching Razer's `VerifyLibrarySignature.cpp`.
#[cfg(windows)]
fn verify_razer_authenticode(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Cryptography::{
        CertCloseStore, CertFindCertificateInStore, CertFreeCertificateContext,
        CertGetNameStringW, CryptMsgClose, CryptMsgGetParam, CryptQueryObject,
        CERT_FIND_SUBJECT_CERT, CERT_INFO, CERT_NAME_SIMPLE_DISPLAY_TYPE,
        CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED, CERT_QUERY_FORMAT_FLAG_BINARY,
        CERT_QUERY_OBJECT_FILE, CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM,
        PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };
    use windows_sys::Win32::Security::WinTrust::{
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
        WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: wide is NUL-terminated and lives across both WinVerifyTrust calls.
    let status = unsafe {
        let mut file_info: WINTRUST_FILE_INFO = std::mem::zeroed();
        file_info.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
        file_info.pcwszFilePath = wide.as_ptr();

        let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous = WINTRUST_DATA_0 { pFile: &raw mut file_info };
        data.dwStateAction = WTD_STATEACTION_VERIFY;

        let res = WinVerifyTrust(std::ptr::null_mut(), &raw mut policy, (&raw mut data).cast());
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(std::ptr::null_mut(), &raw mut policy, (&raw mut data).cast());
        res
    };
    if status != ERROR_SUCCESS as i32 {
        return Err(format!("Authenticode trust failed ({status:#x})"));
    }

    // SAFETY: All output pointers are valid local stack slots; handles are closed before return.
    unsafe {
        let mut store = std::ptr::null_mut();
        let mut msg = std::ptr::null_mut();
        let ok = CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            wide.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut store,
            &raw mut msg,
            std::ptr::null_mut(),
        );
        if ok == 0 {
            return Err("missing embedded Authenticode signature".into());
        }
        struct Handles(*mut core::ffi::c_void, *mut core::ffi::c_void);
        impl Drop for Handles {
            fn drop(&mut self) {
                // SAFETY: Valid handles returned by CryptQueryObject; closed exactly once.
                unsafe {
                    if !self.1.is_null() {
                        CryptMsgClose(self.1);
                    }
                    if !self.0.is_null() {
                        CertCloseStore(self.0, 0);
                    }
                }
            }
        }
        let _handles = Handles(store, msg);

        let mut needed = 0u32;
        if CryptMsgGetParam(msg, CMSG_SIGNER_INFO_PARAM, 0, std::ptr::null_mut(), &raw mut needed) == 0
            || (needed as usize) < std::mem::size_of::<CMSG_SIGNER_INFO>()
            || needed > 64 * 1024
        {
            return Err("cannot read Authenticode signer info".into());
        }
        // Align buffer to u64 for CMSG_SIGNER_INFO layout.
        let mut signer_words = vec![0u64; (needed as usize).div_ceil(8)];
        if CryptMsgGetParam(
            msg,
            CMSG_SIGNER_INFO_PARAM,
            0,
            signer_words.as_mut_ptr().cast(),
            &raw mut needed,
        ) == 0
        {
            return Err("cannot decode Authenticode signer info".into());
        }
        let signer = &*signer_words.as_ptr().cast::<CMSG_SIGNER_INFO>();
        let mut cert_info: CERT_INFO = std::mem::zeroed();
        cert_info.Issuer = signer.Issuer;
        cert_info.SerialNumber = signer.SerialNumber;
        let ctx = CertFindCertificateInStore(
            store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            0,
            CERT_FIND_SUBJECT_CERT,
            (&raw const cert_info).cast(),
            std::ptr::null(),
        );
        if ctx.is_null() {
            return Err("signer certificate not found in embedded store".into());
        }
        let len = CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, std::ptr::null(), std::ptr::null_mut(), 0);
        if len <= 1 || len > 512 {
            CertFreeCertificateContext(ctx);
            return Err("cannot read signer certificate name".into());
        }
        let mut name_buf = vec![0u16; len as usize];
        let got = CertGetNameStringW(
            ctx,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            std::ptr::null(),
            name_buf.as_mut_ptr(),
            len,
        );
        CertFreeCertificateContext(ctx);
        if got <= 1 {
            return Err("cannot decode signer certificate name".into());
        }
        let end = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
        let subject = String::from_utf16_lossy(&name_buf[..end]);
        if !subject.eq_ignore_ascii_case("Razer USA Ltd.") {
            return Err(format!("unexpected signer: {subject}"));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn probe_system_rzchromatic() -> (bool, String, String) {
    use neuron_host::adapters::wyvrn::{format_file_version, probe_rzchromatic_file, RzChromaticStatus};
    let Some(path) = system_rzchromatic_path() else {
        return (
            false,
            "runtime unknown".into(),
            "cannot resolve System32\\RzChromatic64.dll".into(),
        );
    };
    match probe_rzchromatic_file(&path) {
        RzChromaticStatus::Ready { version } => {
            let v = format_file_version(version);
            match verify_razer_authenticode(&path) {
                Ok(()) => (true, String::new(), format!("runtime v{v} (Razer-signed)")),
                Err(reason) => (
                    false,
                    "runtime unsigned".into(),
                    format!("WYVRN requires Razer-signed RzChromatic64.dll >= 2.0.2.0 ({v}: {reason})"),
                ),
            }
        }
        RzChromaticStatus::Missing => (
            false,
            "runtime missing".into(),
            "WYVRN requires Razer-signed RzChromatic64.dll >= 2.0.2.0 (not installed)".into(),
        ),
        RzChromaticStatus::TooOld { version } => {
            let v = format_file_version(version);
            (
                false,
                format!("runtime {v}"),
                format!("WYVRN requires Razer-signed RzChromatic64.dll >= 2.0.2.0 (installed: {v})"),
            )
        }
        RzChromaticStatus::MissingExports { version, missing } => {
            let ver = version.map_or_else(|| "unknown".into(), format_file_version);
            (
                false,
                format!("runtime {ver}"),
                format!("WYVRN requires RzChromatic64.dll >= 2.0.2.0 ({ver} missing {})", missing.join(", ")),
            )
        }
        RzChromaticStatus::Unreadable(err) => (
            false,
            "runtime error".into(),
            format!("System32\\RzChromatic64.dll unreadable: {err}"),
        ),
    }
}

#[cfg(windows)]
fn load_wyvrn_catalog(
    stop_flag: &AtomicBool,
) -> (neuron_host::adapters::wyvrn::HapticCatalog, bool, String) {
    use neuron_host::adapters::wyvrn::HapticCatalog;
    let mut catalog = HapticCatalog::new();
    let mut sources: Vec<String> = Vec::new();
    for dir in HapticCatalog::default_windows_dirs() {
        if stop_flag.load(Ordering::Acquire) {
            return (catalog, false, String::new());
        }
        if let Ok(loaded) = HapticCatalog::index_from_dir_cancellable(&dir, Some(stop_flag)) {
            if loaded.available_game_count() > 0 {
                if !sources.iter().any(|s| s == "local") {
                    sources.push("local".into());
                }
                catalog.merge_overlay(loaded);
            }
        }
    }
    if !stop_flag.load(Ordering::Acquire) {
        if let Some(root) = neuron::wyvrn_catalog::cache_root() {
            if let Some(ver) = neuron::wyvrn_catalog::active_catalog_version(&root) {
                let cached_dir = root.join(&ver);
                if let Ok(loaded) =
                    HapticCatalog::index_from_dir_cancellable(&cached_dir, Some(stop_flag))
                {
                    if loaded.available_game_count() > 0 {
                        sources.push(format!("cached {ver}"));
                        catalog.merge_overlay(loaded);
                    }
                }
            }
        }
    }
    let mut overlay_present = false;
    if !stop_flag.load(Ordering::Acquire) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let user_wyvrn = std::path::PathBuf::from(appdata).join("neuron").join("wyvrn");
            overlay_present = user_wyvrn.is_dir();
            if let Ok(overlay) =
                HapticCatalog::index_from_dir_cancellable(&user_wyvrn, Some(stop_flag))
            {
                if overlay.available_game_count() > 0 {
                    sources.push("overlay".into());
                    catalog.merge_overlay(overlay);
                }
            }
        }
    }
    (catalog, overlay_present, sources.join(" + "))
}

#[cfg(windows)]
struct WyvrnPump {
    stop: Arc<AtomicBool>,
    epoch: u64,
    haptics: Arc<WyvrnHapticMailbox>,
    join: Option<thread::JoinHandle<()>>,
}

/// Non-blocking latest-frame mailbox decoupling `neuron-wyvrn` from blocking HID/BT I/O.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug)]
struct WyvrnHapticFrame {
    head: neuron_host::adapters::wyvrn_haps::HapticFrame,
    body: neuron_host::adapters::wyvrn_haps::HapticFrame,
    now_secs: f64,
    writes_paused: bool,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct WyvrnHapticState {
    latest: Option<WyvrnHapticFrame>,
    pending_stop: bool,
    pending_refresh: bool,
    shutdown: bool,
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct WyvrnHapticMailbox {
    inner: Mutex<WyvrnHapticState>,
    cvar: std::sync::Condvar,
    haptic_active: AtomicBool,
    cached_sinks: Mutex<(Vec<String>, Vec<String>)>,
}

#[cfg(any(windows, test))]
impl WyvrnHapticMailbox {
    fn push_frame(&self, frame: WyvrnHapticFrame) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.latest = Some(frame);
        self.cvar.notify_one();
    }

    fn request_stop(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.latest = None;
        g.pending_stop = true;
        self.cvar.notify_one();
    }

    fn request_refresh(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.pending_refresh = true;
        self.cvar.notify_one();
    }

    fn request_shutdown(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.latest = None;
        g.pending_stop = true;
        g.shutdown = true;
        self.cvar.notify_one();
    }

    fn take_pending(&self) -> (Option<WyvrnHapticFrame>, bool, bool, bool) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let frame = g.latest.take();
        let stop = std::mem::take(&mut g.pending_stop);
        let refresh = std::mem::take(&mut g.pending_refresh);
        let shutdown = g.shutdown;
        (frame, stop, refresh, shutdown)
    }
}

/// Cached Windows process handle for sub-microsecond exit checks (`Alt+F4` / crash / kill).
#[cfg(windows)]
struct WatchedProcess {
    pid: Option<u32>,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WatchedProcess {
    fn new() -> Self {
        Self { pid: None, handle: std::ptr::null_mut() }
    }

    fn close_handle(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `OpenProcess` and is nulled immediately.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }

    fn is_alive(&mut self, pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const SYNCHRONIZE: u32 = 0x0010_0000;
        if pid == 0 {
            self.close_handle();
            self.pid = None;
            return false;
        }
        if self.pid != Some(pid) {
            self.close_handle();
            self.pid = Some(pid);
            // SAFETY: Standard Win32 handle open; null handled below.
            let h = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if h.is_null() {
                // Access-denied handles fall back to the existing query-only probe.
                return unsafe { GetLastError() } == ERROR_ACCESS_DENIED
                    && neuron_host::adapters::chroma_shm::server::process_alive(pid);
            }
            self.handle = h;
        }
        if self.handle.is_null() {
            return neuron_host::adapters::chroma_shm::server::process_alive(pid);
        }
        // SAFETY: `self.handle` is a live SYNCHRONIZE process handle owned by `self`.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }

    fn clear(&mut self) {
        self.close_handle();
        self.pid = None;
    }
}

#[cfg(windows)]
impl Drop for WatchedProcess {
    fn drop(&mut self) {
        self.close_handle();
    }
}

#[cfg(windows)]
struct WyvrnSlowProbeResult {
    runtime: Option<(bool, String, String)>,
    synapse: Option<(u32, u32)>,
    catalog: Option<(u64, neuron_host::adapters::wyvrn::HapticCatalog, bool, String)>,
}

#[cfg(windows)]
#[derive(Default)]
struct WyvrnSlowProbes {
    in_flight: AtomicBool,
    result: Mutex<Option<WyvrnSlowProbeResult>>,
}

#[cfg(windows)]
fn friendly_haptic_label(path: &str, fallback: &str) -> String {
    let base = u16::from_str_radix(&neuron::controls::pid_from_path(path), 16)
        .map_or_else(
            |_| fallback.to_string(),
            |p| neuron::badge::name(neuron::registry::CanonicalPid::of(p)),
        );
    if neuron::sensa::requires_sensa_gate(path) && !neuron::sensa::sensa_writes_enabled() {
        format!("{base} (locked: NEURON_SENSA_WRITE=1)")
    } else {
        base
    }
}

fn any_sensa_gated(wb_devs: &[String]) -> bool {
    !neuron::sensa::sensa_writes_enabled()
        && wb_devs.iter().any(|d| neuron::sensa::requires_sensa_gate(d))
}

/// Partition registered haptic paths so wideband controllers (e.g. Switch Pro) receive
/// body-targeted wideband frames once instead of `Head`-only frames plus ERM clobbering.
#[cfg(any(windows, test))]
struct WyvrnHapticPlan {
    head_wb: Vec<String>,
    body_wb: Vec<String>,
    erm_pads: Vec<String>,
}

#[cfg(any(windows, test))]
fn plan_wyvrn_haptics(wb_devs: &[String], pads: &[String]) -> WyvrnHapticPlan {
    let mut head_wb = Vec::new();
    let mut body_wb = Vec::new();
    for dev in wb_devs {
        if pads.iter().any(|p| p.eq_ignore_ascii_case(dev)) {
            body_wb.push(dev.clone());
        } else {
            head_wb.push(dev.clone());
        }
    }
    let erm_pads = pads
        .iter()
        .filter(|pad| !wb_devs.iter().any(|w| w.eq_ignore_ascii_case(pad)))
        .cloned()
        .collect();
    WyvrnHapticPlan { head_wb, body_wb, erm_pads }
}

#[cfg(windows)]
fn drive_wideband_group(
    devs: &[String],
    frame: neuron_host::adapters::wyvrn_haps::HapticFrame,
    gamut: &mut neuron::haptics::HapticGamutState,
    active: &mut std::collections::HashSet<String>,
    now_secs: f64,
) {
    if devs.is_empty() {
        if !active.is_empty() {
            gamut.reset();
            for dev in active.drain() {
                let _ = neuron::haptics::set_wideband(&dev, neuron::haptics::WidebandHaptic::OFF);
            }
        }
        return;
    }
    let intent = neuron::haptics::TactileIntent {
        amp_left: frame.left.amplitude,
        amp_right: frame.right.amplitude,
        freq_left_hz: frame.left.frequency_hz,
        freq_right_hz: frame.right.frequency_hz,
        transient_l: frame.left.transient,
        transient_r: frame.right.transient,
        texture_l: frame.left.texture,
        texture_r: frame.right.texture,
        stiffness_l: frame.left.stiffness,
        stiffness_r: frame.right.stiffness,
    };
    let gain = haptics_intensity();
    let mapped = gamut.map(intent, active_wideband_profile(), now_secs);
    let base_amp = (mapped.wideband.amplitude * gain).clamp(0.0, 1.0);
    let base_tr = (mapped.wideband.transient * gain).clamp(0.0, 1.0);
    let silent = base_amp <= 0.005 && base_tr <= 0.005;
    if !silent || !active.is_empty() {
        if silent {
            gamut.reset();
            for dev in active.drain() {
                let _ = neuron::haptics::set_wideband(&dev, neuron::haptics::WidebandHaptic::OFF);
            }
        } else {
            for dev in devs {
                let (enabled, dev_gain) = haptic_device_policy(dev);
                let amp = (base_amp * dev_gain).clamp(0.0, 1.0);
                let tr = (base_tr * dev_gain).clamp(0.0, 1.0);
                if !enabled || (amp <= 0.005 && tr <= 0.005) {
                    if active.remove(dev) {
                        let _ = neuron::haptics::set_wideband(dev, neuron::haptics::WidebandHaptic::OFF);
                    }
                    continue;
                }
                let sample = neuron::haptics::WidebandHaptic {
                    amplitude: amp,
                    frequency_hz: mapped.wideband.frequency_hz,
                    transient: tr,
                };
                if neuron::haptics::set_wideband(dev, sample) {
                    active.insert(dev.clone());
                }
            }
        }
    }
}

#[cfg(windows)]
impl WyvrnPump {
    fn spawn_haptics_worker(
        mailbox: Arc<WyvrnHapticMailbox>,
        stop_flag: Arc<AtomicBool>,
        my_epoch: u64,
    ) {
        let _ = crate::worker::spawn_detached("neuron-wyvrn-haptics", move || {
            let mut pad_gamut = neuron::haptics::HapticGamutState::default();
            let mut head_wb_gamut = neuron::haptics::HapticGamutState::default();
            let mut body_wb_gamut = neuron::haptics::HapticGamutState::default();
            let mut active_head_wb: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut active_body_wb: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut active_pads: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut wb_devs = neuron::haptics::wideband_devices();
            let mut pads = neuron::haptics::devices();
            let mut haptic_plan = plan_wyvrn_haptics(&wb_devs, &pads);
            *mailbox.cached_sinks.lock().unwrap_or_else(PoisonError::into_inner) =
                (wb_devs.clone(), pads.clone());

            let zero_all = |head_g: &mut neuron::haptics::HapticGamutState,
                            body_g: &mut neuron::haptics::HapticGamutState,
                            pad_g: &mut neuron::haptics::HapticGamutState,
                            ah: &mut std::collections::HashSet<String>,
                            ab: &mut std::collections::HashSet<String>,
                            ap: &mut std::collections::HashSet<String>| {
                if !ah.is_empty() {
                    head_g.reset();
                    for dev in ah.drain() {
                        let _ = neuron::haptics::set_wideband(&dev, neuron::haptics::WidebandHaptic::OFF);
                    }
                }
                if !ab.is_empty() {
                    body_g.reset();
                    for dev in ab.drain() {
                        let _ = neuron::haptics::set_wideband(&dev, neuron::haptics::WidebandHaptic::OFF);
                    }
                }
                if !ap.is_empty() {
                    pad_g.reset();
                    for pad in ap.drain() {
                        let _ = neuron::haptics::set(&pad, neuron::haptics::Rumble::OFF);
                    }
                }
            };

            loop {
                {
                    let g = mailbox.inner.lock().unwrap_or_else(PoisonError::into_inner);
                    if g.latest.is_none() && !g.pending_stop && !g.pending_refresh && !g.shutdown {
                        let _ = mailbox.cvar.wait_timeout(g, Duration::from_millis(250));
                    }
                }
                let (frame, pending_stop, pending_refresh, shutdown) = mailbox.take_pending();
                if shutdown || stop_flag.load(Ordering::Acquire) {
                    if WYVRN_EPOCH.load(Ordering::Acquire) == my_epoch {
                        zero_all(
                            &mut head_wb_gamut,
                            &mut body_wb_gamut,
                            &mut pad_gamut,
                            &mut active_head_wb,
                            &mut active_body_wb,
                            &mut active_pads,
                        );
                    }
                    mailbox.haptic_active.store(false, Ordering::Release);
                    break;
                }
                if pending_refresh {
                    wb_devs = neuron::haptics::wideband_devices();
                    pads = neuron::haptics::devices();
                    haptic_plan = plan_wyvrn_haptics(&wb_devs, &pads);
                    *mailbox.cached_sinks.lock().unwrap_or_else(PoisonError::into_inner) =
                        (wb_devs.clone(), pads.clone());
                    active_head_wb.retain(|dev| {
                        if haptic_plan.head_wb.iter().any(|d| d == dev) {
                            true
                        } else {
                            let _ = neuron::haptics::set_wideband(dev, neuron::haptics::WidebandHaptic::OFF);
                            false
                        }
                    });
                    active_body_wb.retain(|dev| {
                        if haptic_plan.body_wb.iter().any(|d| d == dev) {
                            true
                        } else {
                            let _ = neuron::haptics::set_wideband(dev, neuron::haptics::WidebandHaptic::OFF);
                            false
                        }
                    });
                    active_pads.retain(|pad| {
                        if haptic_plan.erm_pads.iter().any(|p| p == pad) {
                            true
                        } else {
                            let _ = neuron::haptics::set(pad, neuron::haptics::Rumble::OFF);
                            false
                        }
                    });
                }
                if pending_stop {
                    zero_all(
                        &mut head_wb_gamut,
                        &mut body_wb_gamut,
                        &mut pad_gamut,
                        &mut active_head_wb,
                        &mut active_body_wb,
                        &mut active_pads,
                    );
                }
                if let Some(cmd) = frame {
                    if cmd.writes_paused {
                        zero_all(
                            &mut head_wb_gamut,
                            &mut body_wb_gamut,
                            &mut pad_gamut,
                            &mut active_head_wb,
                            &mut active_body_wb,
                            &mut active_pads,
                        );
                    } else {
                        drive_wideband_group(
                            &haptic_plan.head_wb,
                            cmd.head,
                            &mut head_wb_gamut,
                            &mut active_head_wb,
                            cmd.now_secs,
                        );
                        drive_wideband_group(
                            &haptic_plan.body_wb,
                            cmd.body,
                            &mut body_wb_gamut,
                            &mut active_body_wb,
                            cmd.now_secs,
                        );
                        if !haptic_plan.erm_pads.is_empty() {
                            let intent = neuron::haptics::TactileIntent {
                                amp_left: cmd.body.left.amplitude,
                                amp_right: cmd.body.right.amplitude,
                                freq_left_hz: cmd.body.left.frequency_hz,
                                freq_right_hz: cmd.body.right.frequency_hz,
                                transient_l: cmd.body.left.transient,
                                transient_r: cmd.body.right.transient,
                                texture_l: cmd.body.left.texture,
                                texture_r: cmd.body.right.texture,
                                stiffness_l: cmd.body.left.stiffness,
                                stiffness_r: cmd.body.right.stiffness,
                            };
                            let mapped = pad_gamut.map(
                                intent,
                                neuron::haptics::TactileProfile::QuadTriggerGamepad,
                                cmd.now_secs,
                            );
                            let gain = haptics_intensity();
                            let scaled = neuron::haptics::Rumble {
                                low: (mapped.rumble.low * gain).clamp(0.0, 1.0),
                                high: (mapped.rumble.high * gain).clamp(0.0, 1.0),
                                left_trigger: (mapped.rumble.left_trigger * gain).clamp(0.0, 1.0),
                                right_trigger: (mapped.rumble.right_trigger * gain).clamp(0.0, 1.0),
                            };
                            let silent = scaled.low <= 0.005
                                && scaled.high <= 0.005
                                && scaled.left_trigger <= 0.005
                                && scaled.right_trigger <= 0.005;
                            if !silent || !active_pads.is_empty() {
                                if silent {
                                    pad_gamut.reset();
                                    for pad in active_pads.drain() {
                                        let _ = neuron::haptics::set(&pad, neuron::haptics::Rumble::OFF);
                                    }
                                } else {
                                    for pad in &haptic_plan.erm_pads {
                                        let (enabled, dev_gain) = haptic_device_policy(pad);
                                        let dev_scaled = neuron::haptics::Rumble {
                                            low: (scaled.low * dev_gain).clamp(0.0, 1.0),
                                            high: (scaled.high * dev_gain).clamp(0.0, 1.0),
                                            left_trigger: (scaled.left_trigger * dev_gain).clamp(0.0, 1.0),
                                            right_trigger: (scaled.right_trigger * dev_gain).clamp(0.0, 1.0),
                                        };
                                        let dev_silent = !enabled
                                            || (dev_scaled.low <= 0.005
                                                && dev_scaled.high <= 0.005
                                                && dev_scaled.left_trigger <= 0.005
                                                && dev_scaled.right_trigger <= 0.005);
                                        if dev_silent {
                                            if active_pads.remove(pad) {
                                                let _ = neuron::haptics::set(pad, neuron::haptics::Rumble::OFF);
                                            }
                                            continue;
                                        }
                                        if neuron::haptics::set(pad, dev_scaled) {
                                            active_pads.insert(pad.clone());
                                        }
                                    }
                                }
                            }
                        } else if !active_pads.is_empty() {
                            pad_gamut.reset();
                            for pad in active_pads.drain() {
                                let _ = neuron::haptics::set(&pad, neuron::haptics::Rumble::OFF);
                            }
                        }
                    }
                }
                let active_now = !active_head_wb.is_empty()
                    || !active_body_wb.is_empty()
                    || !active_pads.is_empty();
                mailbox.haptic_active.store(active_now, Ordering::Release);
            }
        });
    }

    fn start(
        server: ChromaShmHandle,
        mut host: HostHandle,
        policy: Arc<PaintPolicy>,
        wyvrn_active: Arc<AtomicBool>,
        wyvrn_owner: Arc<std::sync::atomic::AtomicU64>,
        wyvrn_status: Arc<Mutex<WyvrnStatus>>,
    ) -> Option<Self> {
        use neuron_host::adapters::wyvrn::{EventRingReader, WyvrnAdapter};
        use neuron_host::adapters::wyvrn_haps::HapticTarget;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let haptics = Arc::new(WyvrnHapticMailbox::default());
        let haptics_thread = Arc::clone(&haptics);
        let probes = Arc::new(WyvrnSlowProbes::default());
        let my_epoch = WYVRN_EPOCH.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let join = crate::worker::spawn_named("neuron-wyvrn", move || {
            let mut seen_catalog_epoch = WYVRN_CATALOG_EPOCH.load(Ordering::Acquire);
            let mut seen_synapse_epoch = SYNAPSE_CHECK_EPOCH.load(Ordering::Acquire);
            let (catalog, mut overlay_present, mut catalog_source) = load_wyvrn_catalog(&stop_flag);
            if stop_flag.load(Ordering::Acquire) {
                return;
            }
            let (mut runtime_ok, mut runtime_label, mut runtime_detail) = probe_system_rzchromatic();
            let (mut syn_svcs, mut syn_procs) = crate::purge::active_razer_summary();

            let catalog_games = catalog.available_game_count();
            let mut adapter = WyvrnAdapter::with_policy(catalog, policy);
            adapter.set_cancel_flag(Arc::clone(&stop_flag));
            let mut reader = EventRingReader::new();
            let pump_origin = Instant::now();
            let mut liveness_ticks: u32 = 0;
            let mut watched_pid = WatchedProcess::new();
            let mut prev_active = false;
            Self::spawn_haptics_worker(Arc::clone(&haptics_thread), Arc::clone(&stop_flag), my_epoch);
            {
                let (wb_devs, pads) = haptics_thread
                    .cached_sinks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let mut st = wyvrn_status.lock().unwrap_or_else(PoisonError::into_inner);
                st.catalog_games = catalog_games;
                st.overlay_present = overlay_present;
                st.catalog_source.clone_from(&catalog_source);
                st.runtime_ok = runtime_ok;
                st.runtime_label.clone_from(&runtime_label);
                st.runtime_detail.clone_from(&runtime_detail);
                st.synapse_running_services = syn_svcs;
                st.synapse_running_procs = syn_procs;
                st.wideband_sinks = wb_devs.iter().map(|d| friendly_haptic_label(d, "Wideband haptics")).collect();
                st.gamepad_sinks = pads.iter().map(|d| friendly_haptic_label(d, "Gamepad")).collect();
                st.haptic_devices = collect_haptic_devices(&wb_devs, &pads);
                st.sensa_write_gated = any_sensa_gated(&wb_devs);
            }

            struct ClearWyvrnPulse;
            impl Drop for ClearWyvrnPulse {
                fn drop(&mut self) {
                    crate::flight::pulse_clear(crate::flight::organ::WYVRN);
                }
            }
            let _pulse_guard = ClearWyvrnPulse;

            while !stop_flag.load(Ordering::Acquire) {
                crate::flight::pulse(crate::flight::organ::WYVRN);
                let now = Instant::now();
                let now_secs = now.saturating_duration_since(pump_origin).as_secs_f64();
                let mut snapshot_dirty = false;

                // Check active game liveness every 33ms via a cached SYNCHRONIZE handle so Alt+F4
                // or a crash releases lighting immediately instead of waiting up to 1s or stalling.
                if let Some(pid) = adapter.active_pid() {
                    if !watched_pid.is_alive(pid) {
                        adapter.unload_game(&mut host);
                        watched_pid.clear();
                        wyvrn_active.store(false, Ordering::Release);
                        wyvrn_owner.store(0, Ordering::Release);
                        haptics_thread.request_stop();
                        snapshot_dirty = true;
                    }
                } else {
                    watched_pid.clear();
                }

                for rec in server.poll_wyvrn_events(&mut reader) {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if adapter.handle_wire_line(&rec, &mut host, now) {
                        snapshot_dirty = true;
                    }
                }

                // Refresh haptic device lists asynchronously (~1 Hz) off `neuron-wyvrn`.
                liveness_ticks = liveness_ticks.wrapping_add(1);
                if liveness_ticks.is_multiple_of(30) {
                    haptics_thread.request_refresh();
                }

                wyvrn_owner.store(adapter.owner().map_or(0, |o| o.0), Ordering::Release);
                let is_active = adapter.active_game().is_some();
                if is_active {
                    adapter.tick(&mut host, now);
                    wyvrn_active.store(adapter.has_lighting_claims(), Ordering::Release);
                    let (wb_empty, erm_empty) = {
                        let c = haptics_thread.cached_sinks.lock().unwrap_or_else(PoisonError::into_inner);
                        (c.0.is_empty(), c.1.is_empty())
                    };
                    let head = if wb_empty {
                        neuron_host::adapters::wyvrn_haps::HapticFrame::default()
                    } else {
                        adapter.sample_haptics(HapticTarget::Head, now)
                    };
                    let body = if !wb_empty || !erm_empty {
                        adapter.sample_body_haptics(now)
                    } else {
                        neuron_host::adapters::wyvrn_haps::HapticFrame::default()
                    };
                    haptics_thread.push_frame(WyvrnHapticFrame {
                        head,
                        body,
                        now_secs,
                        writes_paused: neuron::writes::writes_paused(),
                    });
                } else {
                    wyvrn_active.store(false, Ordering::Release);
                    if prev_active {
                        watched_pid.clear();
                        haptics_thread.request_stop();
                    }
                }
                prev_active = is_active;

                // Drain completed off-thread slow probes (WinVerifyTrust, SCM/ToolHelp, catalog reload).
                if let Some(res) = probes.result.lock().unwrap_or_else(PoisonError::into_inner).take() {
                    if let Some((epoch_done, fresh, ov, src)) = res.catalog {
                        if !stop_flag.load(Ordering::Acquire) {
                            seen_catalog_epoch = seen_catalog_epoch.max(epoch_done);
                            overlay_present = ov;
                            catalog_source = src;
                            adapter.reload_catalog(fresh, &mut host, now);
                            snapshot_dirty = true;
                        }
                    }
                    if let Some(rt) = res.runtime {
                        (runtime_ok, runtime_label, runtime_detail) = rt;
                        snapshot_dirty = true;
                    }
                    if let Some((svcs, procs)) = res.synapse {
                        (syn_svcs, syn_procs) = (svcs, procs);
                        let watching_synapse = SYNAPSE_WATCH_UNTIL
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .is_some_and(|until| now < until);
                        if syn_svcs == 0 && syn_procs == 0 && watching_synapse {
                            *SYNAPSE_WATCH_UNTIL.lock().unwrap_or_else(PoisonError::into_inner) = None;
                        }
                        snapshot_dirty = true;
                    }
                }

                if snapshot_dirty || liveness_ticks.is_multiple_of(10) {
                    let epoch_now = WYVRN_CATALOG_EPOCH.load(Ordering::Acquire);
                    let need_catalog = epoch_now != seen_catalog_epoch;
                    let need_runtime = need_catalog
                        || (!runtime_ok && liveness_ticks.is_multiple_of(90))
                        || (runtime_ok && liveness_ticks.is_multiple_of(900));
                    let syn_epoch_now = SYNAPSE_CHECK_EPOCH.load(Ordering::Acquire);
                    let watching_synapse = SYNAPSE_WATCH_UNTIL
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_some_and(|until| now < until);
                    let need_synapse = syn_epoch_now != seen_synapse_epoch
                        || (watching_synapse && liveness_ticks.is_multiple_of(30))
                        || liveness_ticks.is_multiple_of(300);
                    if (need_catalog || need_runtime || need_synapse)
                        && !probes.in_flight.swap(true, Ordering::AcqRel)
                    {
                        if need_synapse {
                            seen_synapse_epoch = syn_epoch_now;
                        }
                        let probes_bg = Arc::clone(&probes);
                        let stop_bg = Arc::clone(&stop_flag);
                        let spawned = crate::worker::spawn_detached("neuron-wyvrn-probe", move || {
                            struct ClearInFlight(Arc<WyvrnSlowProbes>);
                            impl Drop for ClearInFlight {
                                fn drop(&mut self) {
                                    self.0.in_flight.store(false, Ordering::Release);
                                }
                            }
                            let _guard = ClearInFlight(Arc::clone(&probes_bg));
                            let catalog = if need_catalog {
                                let (fresh, ov, src) = load_wyvrn_catalog(&stop_bg);
                                (!stop_bg.load(Ordering::Acquire)).then_some((epoch_now, fresh, ov, src))
                            } else {
                                None
                            };
                            let runtime = (need_runtime && !stop_bg.load(Ordering::Acquire))
                                .then(probe_system_rzchromatic);
                            let synapse = (need_synapse && !stop_bg.load(Ordering::Acquire))
                                .then(crate::purge::active_razer_summary);
                            *probes_bg.result.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some(WyvrnSlowProbeResult { runtime, synapse, catalog });
                        });
                        if !spawned {
                            probes.in_flight.store(false, Ordering::Release);
                        }
                    }

                    let (wb_devs, pads) = haptics_thread
                        .cached_sinks
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    let mut st = wyvrn_status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.active = is_active;
                    st.active_game = adapter.active_game().unwrap_or_default().to_string();
                    st.pid = adapter.active_pid().unwrap_or(0);
                    st.catalog_games = adapter.catalog_game_count();
                    st.overlay_present = overlay_present;
                    st.catalog_source.clone_from(&catalog_source);
                    st.runtime_ok = runtime_ok;
                    st.runtime_label.clone_from(&runtime_label);
                    st.runtime_detail.clone_from(&runtime_detail);
                    st.synapse_running_services = syn_svcs;
                    st.synapse_running_procs = syn_procs;
                    st.event_count = adapter.event_count();
                    st.last_event = adapter.last_event().unwrap_or_default().to_string();
                    st.haptic_active = haptics_thread.haptic_active.load(Ordering::Acquire);
                    st.wideband_sinks = wb_devs.iter().map(|d| friendly_haptic_label(d, "Wideband haptics")).collect();
                    st.gamepad_sinks = pads.iter().map(|d| friendly_haptic_label(d, "Gamepad")).collect();
                    st.haptic_devices = collect_haptic_devices(&wb_devs, &pads);
                    st.sensa_write_gated = any_sensa_gated(&wb_devs);
                }
                thread::sleep(Duration::from_millis(33));
            }

            // Clean teardown: release arbiter layers immediately and signal haptics worker to zero
            // active motors (never blocks `neuron-wyvrn` on a stalled Bluetooth handle).
            watched_pid.clear();
            wyvrn_active.store(false, Ordering::Release);
            wyvrn_owner.store(0, Ordering::Release);
            {
                let mut st = wyvrn_status.lock().unwrap_or_else(PoisonError::into_inner);
                st.active = false;
                st.active_game.clear();
                st.pid = 0;
                st.haptic_active = false;
            }
            adapter.unload_game(&mut host);
            haptics_thread.request_shutdown();
        })
        .ok()?;
        Some(Self { stop, epoch: my_epoch, haptics, join: Some(join) })
    }
}

#[cfg(windows)]
impl Drop for WyvrnPump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.haptics.request_shutdown();
        if let Some(j) = self.join.take() {
            if neuron_host::worker::join_bounded(j, Duration::from_millis(500), "neuron-wyvrn").is_none()
                && WYVRN_EPOCH.load(Ordering::Acquire) == self.epoch
            {
                // Fail-safe: if the pump thread timed out, stop all motors.
                neuron::haptics::stop_all();
            }
        }
    }
}

/// The Heartbeat TTL on each game layer. This lease is refreshed ONLY by the app's UI-thread
/// heartbeat (~1s), which a fullscreen game occluding neuron's window can stall for seconds at a
/// time. A too-short TTL then lapses a STILL-LIVE game: the arbiter sweeps its layer, the surface
/// briefly resolves to the base (a visible full-board dip), then the next heartbeat re-claims —
/// the periodic in-game flash. So the TTL is generous (survives realistic UI-scheduling jitter);
/// the ≈0.45s alpha fade — not the lease — does the cosmetic teardown when a game genuinely
/// leaves, and once the host stops refreshing (game gone past the grace) an alpha-0 layer paints
/// nothing while it lingers, so a longer structural backstop costs only a few seconds of a
/// dormant, invisible layer. See also the alpha-preserving re-claim in `refresh_chroma_shm`.
const SHM_LEASE_TTL: Duration = Duration::from_secs(12);
/// Keep refreshing the game leases this long after a game was last seen, so the layer's own
/// crossfade-out completes before the leases lapse. Comfortably shorter than [`SHM_LEASE_TTL`].
const SHM_FADE_GRACE: Duration = Duration::from_millis(1200);

/// Stand up the native Chroma SHM server and claim a self-fading game layer per bridged
/// surface at `band::SESSION`, all under ONE source. CREATE-ONLY on purpose: we become
/// the sole Chroma server or we stand down — we never read alongside a live Razer server,
/// which would double-write the LEDs. Returns `None` when the fixed sections are absent
/// or Razer owns the objects; the layers lie dormant (alpha 0, the user's lighting
/// untouched) until a game connects, then crossfade in. Windows-only; a stub elsewhere.
///
/// The layers are **Heartbeat-leased** (see [`ChromaShm`]) and claimed alive now, so a game
/// that connects immediately paints without waiting for the first host tick; [`refresh_chroma_shm`]
/// then keeps them alive only while a game is present.
#[cfg(windows)]
fn spawn_chroma_shm(
    bridge: &Bridge,
    h: &mut HostHandle,
    policy: Arc<PaintPolicy>,
    log_error: bool,
) -> (Option<ChromaShm>, Option<String>) {
    use neuron_host::adapters::chroma_shm::server::{ChromaShmLayer, CreateError, ShmServer};
    use neuron_host::api::SurfaceKind;
    use std::sync::Arc;

    if crate::chroma_setup::waiting_for_sections()
        && !neuron_host::adapters::chroma_shm::server::seeded_sections_present()
    {
        return (None, None);
    }

    // Surface the underlying I/O error separately from another live server's mask claim.
    let server: ChromaShmHandle = match ShmServer::create() {
        Ok(s) => Arc::new(s),
        Err(e) => {
            if log_error {
                eprintln!("neuron-host: native Chroma (SHM) server not started — {e}");
            }
            let reason = match e {
                CreateError::AlreadyServing => {
                    "another Chroma server (Razer Synapse) already owns the native connection".to_string()
                }
                CreateError::Io(err) => {
                    if err.raw_os_error() == Some(1314) {
                        crate::chroma_setup::request();
                    }
                    format!("native Chroma unavailable ({err}); Global objects need a protected broker")
                }
            };
            return (None, Some(reason));
        }
    };
    let src = h.next_source();
    let now = Instant::now();
    let mut layers = Vec::new();
    for surf in &bridge.surfaces {
        let device_type = match surf.kind {
            SurfaceKind::Keyboard => 0x01,
            SurfaceKind::Mouse => 0x02,
            SurfaceKind::Headset => 0x04,
            SurfaceKind::Mousepad => 0x08,
            SurfaceKind::Keypad => 0x10,
            SurfaceKind::Generic => 0x80,
        };
        // First claim: start faded OUT (0.0) so the game crossfades IN over the base when it
        // first connects — the never-live layer paints nothing until a game appears.
        let layer = ChromaShmLayer::new(
            Arc::clone(&server),
            surf.key.clone(),
            device_type,
            surf.leds,
            Arc::clone(&policy),
            0.0,
        );
        if let Some(id) = h.claim(
            &surf.key,
            src,
            band::SESSION,
            LeaseSpec::Ttl(SHM_LEASE_TTL),
            Content::Live(Box::new(layer)),
            now,
        ) {
            layers.push(ShmLayer {
                key: surf.key.clone(),
                device_type,
                leds: surf.leds,
                id,
            });
        }
    }
    let lab = crate::chroma_lab::start(Arc::clone(&server));
    let wyvrn_active = Arc::new(AtomicBool::new(false));
    let wyvrn_owner = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let wyvrn_status = Arc::new(Mutex::new(WyvrnStatus::default()));
    let wyvrn = if server.wyvrn_event_head().is_some() {
        WyvrnPump::start(
            Arc::clone(&server),
            h.clone(),
            Arc::clone(&policy),
            Arc::clone(&wyvrn_active),
            Arc::clone(&wyvrn_owner),
            Arc::clone(&wyvrn_status),
        )
    } else {
        None
    };
    (
        Some(ChromaShm {
            handle: server,
            src,
            layers,
            last_live: None,
            policy,
            last_shm_game_pid: None,
            _lab: lab,
            wyvrn,
            wyvrn_active,
            wyvrn_owner,
            wyvrn_status,
        }),
        None,
    )
}

#[cfg(not(windows))]
fn spawn_chroma_shm(
    _bridge: &Bridge,
    _h: &mut HostHandle,
    _policy: Arc<PaintPolicy>,
    _log_error: bool,
) -> (Option<ChromaShm>, Option<String>) {
    (None, None)
}

/// Keep the native-Chroma game layers honest against the arbiter's lease model. Each host tick
/// it refreshes their Heartbeat leases while a game is live (or within the fade-out grace after
/// one left, or before any game has yet connected — see `keep` below), and re-claims any that a
/// lease lapse or kernel rebirth swept. Once a game that WAS live has been gone past the grace,
/// the host stops refreshing entirely: the leases lapse, the arbiter sweeps the layers, and the
/// user's base returns — structurally, not by trusting the layer's own alpha ramp. This is the
/// invariant the arbiter states in one line: everything session-shaped keeps proving it exists
/// (here, by the game's live PID) or it goes. Windows-only; a no-op stub elsewhere.
/// Did the native game change since the last tick — a fresh connect (`None` → `Some`) or a
/// different game taking over from the one that was here (`Some(old)` → `Some(new)`, `old != new`)?
/// Deliberately NOT true for `Some` → `None` (a game leaving): that must keep the existing layer's
/// fade-out running, not restart it. Pure so `refresh_chroma_shm`'s same-band promotion (see
/// there) is unit-testable without a live arbiter.
fn shm_game_activated(previous: Option<u32>, current: Option<u32>) -> bool {
    matches!(current, Some(pid) if previous != Some(pid))
}

#[cfg(windows)]
fn refresh_chroma_shm(s: &mut HostState, now: Instant) {
    use neuron_host::adapters::chroma_shm::server::ChromaShmLayer;
    use std::sync::Arc;
    let Some(shm) = s.chroma_shm.as_mut() else { return };
    // Is a native game painting RIGHT NOW? Drives both liveness (below) and the alpha a
    // re-claimed layer is born at (a swept-mid-paint layer must NOT restart its fade-in).
    let current_pid = shm.handle.first_live_client().map(|app| app.id);
    let present = current_pid.is_some();
    if present {
        shm.last_live = Some(now);
    }
    // SEQ FAIRNESS: which PID (if any) is the active game, by the same "first registered app"
    // convention `native_chroma_status` names by. The SHM layers are all claimed dormant at host
    // bring-up, so absent this check a native game holds the LOWEST seq in the SESSION band
    // forever — any REST/OpenRGB client connecting later permanently composites on top of it,
    // even while the game is the thing actually on screen. Detecting the PID transition below and
    // raising the existing layers gives the newly active game the band's newest
    // seq, so "whoever most recently became active sits on top" holds the way a user expects.
    let wyvrn_owns = shm.wyvrn_active.load(Ordering::Acquire);
    let activated = !wyvrn_owns && shm_game_activated(shm.last_shm_game_pid, current_pid);
    if wyvrn_owns {
        // Clear cached PID while WYVRN owns lighting so a concurrent SHM game re-promotes cleanly
        // once WYVRN yields.
        shm.last_shm_game_pid = None;
    } else {
        shm.last_shm_game_pid = current_pid;
    }
    // Whether to keep the leases alive this tick:
    //   • no game has EVER connected (`last_live` None) → keep warm. A never-live layer paints
    //     nothing (its alpha is provably 0 with no game input to decode), so holding its lease
    //     is harmless AND means a game that connects later shows instantly, with no expire/
    //     re-claim race flashing the base mid-connect.
    //   • a game is here or left within the fade grace → keep, so the ≈0.45s crossfade finishes.
    // Otherwise (a game WAS live and is now gone past the grace) stop refreshing: the leases
    // lapse and the arbiter sweeps the layers. That is exactly the dangerous "stale last frame"
    // case — a game painted, then left — and it's resolved structurally, not by the alpha ramp.
    let keep = match shm.last_live {
        None => true,
        Some(t) => now.duration_since(t) < SHM_FADE_GRACE,
    };
    if !keep {
        return;
    }
    // Clone the handle/src out so the layer loop can borrow `shm.layers` mutably without
    // aliasing the fields it reads.
    let handle = Arc::clone(&shm.handle);
    let src = shm.src;
    let policy = Arc::clone(&shm.policy);
    let mut h = s.handle.clone();
    for l in &mut shm.layers {
        // A quick handoff must keep the old device coverage until its replacement
        // paints or the fade clears it. Refresh and raise the existing content in place.
        let retained = if activated { h.promote(l.id, now) } else { h.refresh(l.id, now) };
        if !retained {
            // Born at the CURRENT on-screen alpha: 1.0 if a game is live (it was swept
            // mid-paint by a UI-stall lease lapse — DON'T dip the board to black and fade it
            // back), 0.0 otherwise (fading out, or a never-live kernel-rebirth re-claim).
            let layer = ChromaShmLayer::new(
                Arc::clone(&handle),
                l.key.clone(),
                l.device_type,
                l.leds,
                Arc::clone(&policy),
                if present && !activated { 1.0 } else { 0.0 },
            );
            if let Some(id) = h.claim(
                &l.key,
                src,
                band::SESSION,
                LeaseSpec::Ttl(SHM_LEASE_TTL),
                Content::Live(Box::new(layer)),
                now,
            ) {
                l.id = id;
            }
        }
    }
}

#[cfg(not(windows))]
fn refresh_chroma_shm(_s: &mut HostState, _now: Instant) {}

/// Lock-minimized host initialization: caller MUST hold `SHM_LIFECYCLE` so concurrent bring-ups
/// and teardowns stay serialized while `HOST` remains unlocked across socket binds, bridge attach,
/// SHM setup, and OBS/OpenRGB startup, then acquires `HOST` briefly only to publish the completed state.
fn bring_up() -> bool {
    if EXITING.load(Ordering::Acquire) {
        return false;
    }
    {
        let g = guard();
        if g.is_some() {
            return true;
        }
    }
    let Some((state, wyvrn_ok)) = build_host_state() else {
        return false;
    };
    let mut g = guard();
    if EXITING.load(Ordering::Acquire) || g.is_some() {
        if state.obs.is_some() {
            neuron::obs_hook::clear_sink();
        }
        drop(g);
        drop(state);
        return false;
    }
    *g = Some(state);
    WYVRN_READY.store(wyvrn_ok, Ordering::Release);
    HOST_ACTIVE.store(true, Ordering::Release);
    let snapshot = status_of(g.as_ref());
    drop(g);
    cache_status(&snapshot);
    true
}

fn build_host_state() -> Option<(HostState, bool)> {
    if EXITING.load(Ordering::Acquire) {
        return None;
    }
    // THE machine-wide ownership check, ahead of everything else: the protocol ports are the
    // wrong token for it (a Chroma/OpenRGB squatter — usually real Synapse — should only take
    // down that one adapter), but TWO NEURON HOSTS both attaching device writers is exactly the
    // double-writer race this crate exists to kill. If another neuron process already holds the
    // election, nothing below may run: no bridge, no writers, no adapters.
    let Some(lock) = HostLock::acquire() else {
        eprintln!(
            "neuron-host: another neuron host owns this machine (election port busy) — host disabled, no device writers started"
        );
        return None;
    };
    let reg = neuron::registry::shared();
    let host = match Host::spawn() {
        Ok(host) => host,
        Err(err) => {
            eprintln!("neuron-host: kernel failed to start: {err}");
            return None;
        }
    };
    let handle = host.handle();
    let mut h = host.handle();
    let host_events = match HostEventsListener::start(host.handle()) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("neuron-host: event listener failed to start: {err}");
            return None;
        }
    };
    if EXITING.load(Ordering::Acquire) {
        return None;
    }
    let base_owner = h.next_source();
    let bridge = match bridge::attach(&reg, &handle, 30) {
        Ok(bridge) => bridge,
        Err(err) => {
            eprintln!("neuron-host: device writer failed to start: {err}");
            return None;
        }
    };
    if EXITING.load(Ordering::Acquire) {
        return None;
    }
    // Two paint policies by design — one for the Chroma faces (games), one for OpenRGB (tools) —
    // so the settings page can blend each family differently. Both fed from prefs now.
    let chroma_policy = PaintPolicy::new();
    let openrgb_policy = PaintPolicy::new();
    refresh_paint_policies(&chroma_policy, &openrgb_policy, &bridge);

    // Per-protocol gates; a failed bind here means a squatter on THAT protocol only (often real
    // Synapse) — a second neuron instance is already excluded by the election above. Each
    // adapter degrades independently to serving=false, shown honestly in the SYSTEM card, never
    // a silent green light.
    let (chroma, chroma_http_error) = if crate::prefs::host_chroma() {
        match ChromaHttpServer::bind_with_policy(
            CHROMA_ADDR,
            host.handle(),
            Arc::clone(&chroma_policy),
        ) {
            Ok(srv) => (Some(srv), None),
            Err(err) => {
                eprintln!("neuron-host: Chroma HTTP bind failed on {CHROMA_ADDR}: {err}");
                (None, Some(err.to_string()))
            }
        }
    } else {
        (None, None)
    };
    let orgb_self_slot = SelfAddrSlot::new();
    let orgb = crate::prefs::host_openrgb()
        .then(|| {
            OrgbServer::bind_with_policy_and_slot(
                OPENRGB_ADDR,
                host.handle(),
                Arc::clone(&openrgb_policy),
                Some(orgb_self_slot.clone()),
            )
            .ok()
        })
        .flatten();
    if EXITING.load(Ordering::Acquire) {
        return None;
    }
    // The NATIVE face of the same "chroma (games)" feature: native games speak Win32
    // shared memory, not REST, so serving them means BEING the SHM server — gated by the
    // same `host_chroma` switch as the REST face above. Capture why it declined (elevation vs
    // Razer already serving) for the honest SYSTEM readout.
    let (chroma_shm, chroma_native_error) = if crate::prefs::host_chroma() {
        spawn_chroma_shm(&bridge, &mut h, Arc::clone(&chroma_policy), true)
    } else {
        (None, None)
    };

    eprintln!(
        "neuron-host: connections open — {} device(s) bridged, chroma={} (rest={}, native={}), openrgb={}, obs={}",
        bridge.surfaces.len(),
        chroma.is_some() || chroma_shm.is_some(),
        chroma.is_some(),
        chroma_shm.is_some(),
        orgb.is_some(),
        crate::prefs::host_obs(),
    );
    let mut state = HostState {
        handle,
        bridge,
        base_owner,
        base: HashMap::new(),
        last_base_scene: None,
        explicit_remote_scene: false,
        cue_layers: HashMap::new(),
        chroma_policy,
        openrgb_policy,
        chroma_http_error,
        chroma_native_error,
        chroma_native_retry_at: Instant::now() + Duration::from_secs(5),
        _host_events: host_events,
        _host: host,
        orgb,
        orgb_client: None,
        orgb_self_slot,
        chroma,
        chroma_shm,
        obs: None,
        obs_follow: None,
        _lock: lock,
    };
    if !EXITING.load(Ordering::Acquire) {
        if crate::prefs::host_openrgb_client() {
            connect_orgb_client(&mut state);
        }
        if crate::prefs::host_obs() {
            connect_obs(&mut state);
        }
    }
    let wyvrn_ok = wyvrn_ring_ready(state.chroma_shm.as_ref());
    Some((state, wyvrn_ok))
}

/// Whose paint the native SHM game is actually showing under, if anyone: given the topmost
/// claim's owner (paired with its label, when the adapter named it) for each surface the SHM face
/// holds a claim on, decide whether the game wins anywhere. If it does, `None` — uncontested (or
/// at least not fully covered). If it wins NOWHERE and some other FOREIGN owner (a REST Chroma
/// client, an `OpenRGB` tool — foreign means "not the app's base" throughout this module, see
/// [`board_owner`]) tops at least one of those surfaces, `Some(name)` — the game is connected and
/// painting into shared memory, but the board shows a rival client. The app's own base winning is
/// deliberately NOT coverage: that's the "my lighting always wins" suppressed case, which the
/// board-owner readout already tells honestly, not another app sitting on the game. Pure so it's
/// unit-testable without a live arbiter.
fn covered_by_decision(
    tops: &[(SourceId, Option<String>)],
    shm_src: SourceId,
    base_owner: SourceId,
) -> Option<String> {
    if tops.iter().any(|(owner, _)| *owner == shm_src) {
        return None;
    }
    tops.iter()
        .find(|(owner, _)| *owner != shm_src && *owner != base_owner)
        .map(|(_, label)| {
            label.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| "another app".into())
        })
}

/// Pull the native Chroma face's live telemetry off the SHM server for the readout:
/// `(serving, what a game is painting)`. Cross-references the arbiter's live claims (via
/// `handle`/`now`) so the readout can say who's actually on top, not just what the SHM face
/// decoded (see [`covered_by_decision`]). Windows-only (the server is); a no-op stub elsewhere so
/// [`Status`] stays platform-uniform.
#[cfg(windows)]
fn native_chroma_status(
    chroma_shm: Option<&ChromaShm>,
    handle: &HostHandle,
    base_owner: SourceId,
    now: Instant,
) -> (bool, Option<NativeChroma>) {
    fn dominant_colors(cells: &[ChromaRgb]) -> Vec<(u8, u8, u8)> {
        let mut counts: Vec<((u8, u8, u8), usize)> = Vec::new();
        for &(r, g, b) in cells {
            if (r | g | b) == 0 {
                continue;
            }
            let bucket = (r & 0xf0, g & 0xf0, b & 0xf0);
            if let Some((_, count)) = counts.iter_mut().find(|(c, _)| *c == bucket) {
                *count += 1;
            } else {
                counts.push((bucket, 1));
            }
        }
        counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        counts.into_iter().take(3).map(|(color, _)| color).collect()
    }

    match chroma_shm {
        Some(shm) => {
            let server = &shm.handle;
            let game = server
                .first_live_client()
                .and_then(|app| {
                    use neuron_host::adapters::chroma_shm::Effect;
                    let since = server.client_registration_tick(app.id);
                    let frames: Vec<_> = server.frames().into_iter()
                        .filter(|frame| since.is_none_or(|tick| frame.tick_ms >= tick))
                        .collect();
                    let mut lit = frames.iter().filter(|frame| {
                        frame.cells.iter().any(|&(r, g, b)| (r | g | b) != 0)
                            || frame.cells.is_empty() && frame.effect != Effect::None
                    });
                    let first = lit.next()?;
                    // DeviceClass::ALL starts with the keyboard, so the first lit frame
                    // provides its effect when it is painting.
                    let devices = 1 + lit.count();
                    let effect = first.effect.name();
                    let game = crate::purge::process_name(app.id)
                        .unwrap_or_else(|| "a game".to_string());
                    let streams = frames.into_iter()
                        .map(|frame| {
                            let cells = frame.cells_at(0);
                            let lit = cells.iter().filter(|&&(r, g, b)| (r | g | b) != 0).count();
                            NativeChromaStream {
                                device: frame.class.name().to_string(),
                                effect: frame.effect.name().to_string(),
                                timestamp_ms: u32::try_from(frame.tick_ms & u64::from(u32::MAX)).unwrap_or(0),
                                lit,
                                total: frame.len(),
                                colors: dominant_colors(&cells),
                            }
                        })
                        .filter(|stream| stream.lit > 0)
                        .collect();
                    // The topmost owner (+ label, when named) of every surface the SHM face
                    // claims — including surfaces the game isn't currently painting, which is
                    // harmless: `covered_by_decision` only reports coverage when the SHM owner
                    // wins NOWHERE, and a surface the game never touches can't flip that verdict
                    // (it can only ever ADD a foreign winner, never remove the game's own win
                    // elsewhere).
                    let wyvrn_id = shm.wyvrn_owner.load(Ordering::Acquire);
                    let tops: Vec<(SourceId, Option<String>)> = shm
                        .layers
                        .iter()
                        .filter_map(|l| {
                            handle
                                .claims(&l.key, now)
                                .into_iter()
                                .find(|c| wyvrn_id == 0 || c.owner != SourceId(wyvrn_id))
                                .map(|c| (c.owner, c.label))
                        })
                        .collect();
                    let covered_by = covered_by_decision(&tops, shm.src, base_owner);
                    Some(NativeChroma { game, devices, effect: effect.to_lowercase(), streams, covered_by })
                });
            (true, game)
        }
        None => (false, None),
    }
}

#[cfg(windows)]
fn wyvrn_ring_ready(chroma_shm: Option<&ChromaShm>) -> bool {
    chroma_shm.is_some_and(|shm| shm.handle.wyvrn_event_head().is_some())
}

#[cfg(not(windows))]
fn wyvrn_ring_ready(_chroma_shm: Option<&ChromaShm>) -> bool {
    false
}

/// True when the native Chroma broker exposes the 15th WYVRN event-ring section.
/// Lock-free atomic read (called at 15 fps by Chroma Lab UI).
pub fn wyvrn_ready() -> bool {
    WYVRN_READY.load(Ordering::Acquire)
}

#[cfg(not(windows))]
fn native_chroma_status(
    _chroma_shm: Option<&ChromaShm>,
    _handle: &HostHandle,
    _base_owner: SourceId,
    _now: Instant,
) -> (bool, Option<NativeChroma>) {
    (false, None)
}

#[cfg(windows)]
type ChromaShmProbe = (ChromaShmHandle, Arc<Mutex<WyvrnStatus>>);

#[cfg(not(windows))]
type ChromaShmProbe = ();

#[cfg(windows)]
fn chroma_shm_roster_and_wyvrn(probe: Option<&ChromaShmProbe>) -> (Vec<String>, WyvrnStatus) {
    let Some((handle, wyvrn_status)) = probe else {
        let wb = neuron::haptics::wideband_devices();
        let pads = neuron::haptics::devices();
        return (
            Vec::new(),
            WyvrnStatus {
                wideband_sinks: wb.iter().map(|d| friendly_haptic_label(d, "Wideband haptics")).collect(),
                gamepad_sinks: pads.iter().map(|d| friendly_haptic_label(d, "Gamepad")).collect(),
                haptic_devices: collect_haptic_devices(&wb, &pads),
                sensa_write_gated: any_sensa_gated(&wb),
                ..WyvrnStatus::default()
            },
        );
    };
    let mut roster: Vec<String> = Vec::new();
    for app in handle.registered_apps() {
        if neuron_host::adapters::chroma_shm::server::process_alive(app.id) {
            let name = crate::purge::process_name(app.id)
                .unwrap_or_else(|| format!("pid {}", app.id));
            if !roster.iter().any(|existing| existing == &name) {
                roster.push(name);
            }
        }
    }
    let wyvrn = wyvrn_status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    (roster, wyvrn)
}

#[cfg(not(windows))]
fn chroma_shm_roster_and_wyvrn(_probe: Option<&ChromaShmProbe>) -> (Vec<String>, WyvrnStatus) {
    (Vec::new(), WyvrnStatus::default())
}

#[cfg(windows)]
fn broker_sections_and_setup() -> ((usize, usize), String, bool) {
    (
        neuron_host::adapters::chroma_shm::server::seeded_sections_count(),
        crate::chroma_setup::status_line(),
        crate::chroma_setup::in_progress(),
    )
}

#[cfg(not(windows))]
fn broker_sections_and_setup() -> ((usize, usize), String, bool) {
    ((0, 0), String::new(), false)
}

fn format_claim_owner(
    claim: &neuron_host::shell::Claim,
    base_owner: SourceId,
    shm_src: Option<SourceId>,
    shm_game: Option<&str>,
    wyvrn_owner: Option<SourceId>,
    wyvrn_game: Option<&str>,
) -> String {
    if claim.owner == base_owner {
        return "your lighting".into();
    }
    if wyvrn_owner.is_some_and(|w| claim.owner == w) {
        return match wyvrn_game.filter(|g| !g.is_empty()) {
            Some(g) => format!("WYVRN · {g}"),
            None => "WYVRN".into(),
        };
    }
    if shm_src.is_some_and(|s| claim.owner == s) {
        return match shm_game.filter(|g| !g.is_empty()) {
            Some(g) => format!("{g} (native)"),
            None => "Chroma (native)".into(),
        };
    }
    claim
        .label
        .as_deref()
        .filter(|l| !l.is_empty())
        .unwrap_or("visitor")
        .to_string()
}

/// Trigger or retry elevated installation/upgrade of the protected Chroma broker (Windows).
pub fn retry_chroma_broker_setup() {
    #[cfg(windows)]
    {
        crate::chroma_setup::retry();
        let mut g = guard();
        if let Some(s) = g.as_mut() {
            s.chroma_native_retry_at = Instant::now();
        }
    }
}

/// Opt-in download of Razer's public SHA-256-verified WYVRN `hapticFolders` catalog.
/// Never runs automatically; only triggered by explicit user click.
pub fn fetch_wyvrn_catalog() {
    #[cfg(windows)]
    {
        {
            let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
            if st.busy {
                return;
            }
            st.busy = true;
            st.status = "starting catalog fetch…".into();
        }
        let spawned = crate::worker::spawn_detached("wyvrn-catalog-fetch", move || {
            let Some(root) = neuron::wyvrn_catalog::cache_root() else {
                let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
                st.busy = false;
                st.status = "cannot resolve local app data directory".into();
                return;
            };
            WYVRN_FETCH_CANCEL.store(false, Ordering::Release);
            let mut progress = |msg: &str| {
                let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
                st.status = msg.to_string();
            };
            let res = neuron::wyvrn_catalog::fetch_catalog_into(
                neuron::wyvrn_catalog::MANIFEST_URL,
                &root,
                &WYVRN_FETCH_CANCEL,
                &mut progress,
            );
            match res {
                Ok(fetched) => {
                    let expected_tag = format!("cached {}", fetched.version);
                    let already_loaded = fetched.from_cache
                        && guard()
                            .as_ref()
                            .and_then(|s| s.chroma_shm.as_ref())
                            .is_some_and(|shm| {
                                let wst = shm.wyvrn_status.lock().unwrap_or_else(PoisonError::into_inner);
                                wst.catalog_games > 0
                                    && wst.catalog_source.split(" + ").any(|part| part == expected_tag)
                            });
                    if !already_loaded {
                        WYVRN_CATALOG_EPOCH.fetch_add(1, Ordering::AcqRel);
                    }
                    let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
                    st.busy = false;
                    st.status = if fetched.from_cache {
                        format!("catalog {} is up to date", fetched.version)
                    } else {
                        format!("catalog {} installed", fetched.version)
                    };
                }
                Err(err) => {
                    let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
                    st.busy = false;
                    st.status = format!("catalog fetch failed: {err}");
                }
            }
        });
        if !spawned {
            let mut st = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
            st.busy = false;
            st.status = "could not spawn catalog fetch worker".into();
        }
    }
}

/// Fire a short, safe tactile test pulse across connected haptic sinks (respecting `writes_paused`
/// and `NEURON_SENSA_WRITE` for Kraken V4 Pro only; Switch Pro HD Rumble runs directly).
pub fn test_haptics_pulse() -> String {
    test_haptics_pulse_for(None)
}

/// Like [`test_haptics_pulse`], optionally scoped to one device path.
pub fn test_haptics_pulse_for(target: Option<&str>) -> String {
    if neuron::writes::writes_paused() {
        return "device writes are paused".into();
    }
    let matches_target = |d: &String| match target {
        Some(t) => d.eq_ignore_ascii_case(t),
        None => haptic_device_policy(d).0,
    };
    let pads: Vec<String> = neuron::haptics::devices().into_iter().filter(matches_target).collect();
    let wb: Vec<String> = neuron::haptics::wideband_devices().into_iter().filter(matches_target).collect();
    if pads.is_empty() && wb.is_empty() {
        return if target.is_some() {
            "no haptic backend for this device".into()
        } else {
            "no haptic devices connected".into()
        };
    }
    let mut fired: Vec<String> = Vec::new();
    for pad in &pads {
        neuron::knob::demo(pad);
        let who = u16::from_str_radix(&neuron::controls::pid_from_path(pad), 16)
            .map_or_else(|_| "gamepad".into(), |p| neuron::badge::name(neuron::registry::CanonicalPid::of(p)));
        fired.push(who);
    }
    let mut sensa_gated = false;
    let wb_direct: Vec<String> = wb
        .into_iter()
        .filter(|dev| {
            if neuron::sensa::requires_sensa_gate(dev) && !neuron::sensa::sensa_writes_enabled() {
                sensa_gated = true;
                return false;
            }
            // Avoid overlapping pulses when a wideband controller (e.g. Switch Pro) was already pulsed via `knob::demo`.
            !pads.iter().any(|p| p.eq_ignore_ascii_case(dev))
        })
        .collect();
    static WB_TEST_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !wb_direct.is_empty() {
        let gen = WB_TEST_GEN.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let global_gain = haptics_intensity();
        let freq_hz = match active_wideband_profile() {
            neuron::haptics::TactileProfile::WidebandLra { resonant_hz, .. } => f32::from(resonant_hz),
            _ => 110.0,
        };
        let mut any_wb = false;
        for dev in &wb_direct {
            let dev_gain = global_gain * haptic_device_policy(dev).1;
            if dev_gain <= 0.005 {
                continue;
            }
            let pulse = neuron::haptics::WidebandHaptic {
                amplitude: (0.45 * dev_gain).clamp(0.0, 1.0),
                frequency_hz: freq_hz,
                transient: (0.5 * dev_gain).clamp(0.0, 1.0),
            };
            let _ = neuron::haptics::set_wideband(dev, pulse);
            any_wb = true;
        }
        if !any_wb {
            return if fired.is_empty() {
                "wideband intensity is 0% (muted)".into()
            } else {
                format!("pulsed {} · wideband intensity is 0% (muted)", fired.join(" + "))
            };
        }
        let wb_clone = wb_direct.clone();
        let _ = crate::worker::spawn_detached("wideband-test-pulse-off", move || {
            thread::sleep(Duration::from_millis(160));
            if WB_TEST_GEN.load(Ordering::Acquire) != gen {
                return;
            }
            for dev in &wb_clone {
                let _ = neuron::haptics::set_wideband(dev, neuron::haptics::WidebandHaptic::OFF);
            }
        });
        for dev in &wb_direct {
            let who = u16::from_str_radix(&neuron::controls::pid_from_path(dev), 16)
                .map_or_else(|_| "Wideband haptics".into(), |p| neuron::badge::name(neuron::registry::CanonicalPid::of(p)));
            fired.push(who);
        }
    }
    if !fired.is_empty() && sensa_gated {
        format!("pulsed {} · Sensa headset actuators locked (unverified on hardware; opt in via NEURON_SENSA_WRITE=1)", fired.join(" + "))
    } else if !fired.is_empty() {
        format!("pulsed {}", fired.join(" + "))
    } else {
        "Sensa headset actuators locked (unverified on hardware) · opt in via NEURON_SENSA_WRITE=1".into()
    }
}

fn status_of(g: Option<&HostState>) -> Status {
    match g {
        Some(s) => {
            let obs = obs_snapshot();
            let now = Instant::now();
            // One claims read per surface, shared by every client lookup below.
            let boards: Vec<(&'static str, Vec<neuron_host::shell::Claim>)> = s
                .bridge
                .surfaces
                .iter()
                .map(|i| (kind_word(i.kind), s.handle.claims(&i.key, now)))
                .collect();
            // A face is MUTED when the user dialled its paint strength to 0: any client of that
            // face holding a claim is honestly invisible. `alpha()` is strength/100, so ==0.0
            // exactly means strength 0.
            let chroma_muted = s.chroma_policy.alpha() == 0.0;
            let openrgb_muted = s.openrgb_policy.alpha() == 0.0;
            let chroma_clients = s
                .chroma
                .as_ref()
                .map(|c| client_statuses(c.sessions(), &boards, chroma_muted))
                .unwrap_or_default();
            let openrgb_clients = s
                .orgb
                .as_ref()
                .map(|o| client_statuses(o.clients(), &boards, openrgb_muted))
                .unwrap_or_default();
            let (chroma_native_serving, chroma_native_game) =
                native_chroma_status(s.chroma_shm.as_ref(), &s.handle, s.base_owner, now);
            let wyvrn_ready = wyvrn_ring_ready(s.chroma_shm.as_ref());
            let mut remote_entries: Vec<(String, String)> = s
                .handle
                .clone()
                .surfaces()
                .into_iter()
                .filter(|i| i.key.starts_with(REMOTE_SURFACE_PREFIX))
                .map(|i| {
                    let label = if i.name.trim().is_empty() {
                        i.key.clone()
                    } else {
                        i.name
                    };
                    let noun = if i.leds == 1 { "led" } else { "leds" };
                    (i.key, format!("{label} · {} {noun}", i.leds))
                })
                .collect();
            remote_entries.sort_by(|a, b| a.0.cmp(&b.0));
            let openrgb_remote_devices = remote_entries.into_iter().map(|(_, d)| d).collect();
            // `status()` fills roster, wyvrn, broker sections, and labels active WYVRN owners outside `HOST`.
            #[cfg(windows)]
            let (shm_src, wyvrn_owner_id) = s.chroma_shm.as_ref().map_or((None, None), |shm| {
                let wid = shm.wyvrn_owner.load(Ordering::Acquire);
                (Some(shm.src), (wid != 0).then_some(SourceId(wid)))
            });
            #[cfg(not(windows))]
            let (shm_src, wyvrn_owner_id): (Option<SourceId>, Option<SourceId>) = (None, None);
            let shm_game_name = chroma_native_game.as_ref().map(|g| g.game.as_str());
            let surface_owners: Vec<SurfaceOwner> = s
                .bridge
                .surfaces
                .iter()
                .zip(boards.iter())
                .map(|(surf, (_, claims))| {
                    let winner = claims.first().map_or_else(
                        || "idle".into(),
                        |c| format_claim_owner(c, s.base_owner, shm_src, shm_game_name, wyvrn_owner_id, None),
                    );
                    let runner_up = claims
                        .get(1)
                        .map(|c| format_claim_owner(c, s.base_owner, shm_src, shm_game_name, wyvrn_owner_id, None))
                        .unwrap_or_default();
                    let live = claims.first().is_some_and(|c| c.owner != s.base_owner);
                    SurfaceOwner {
                        surface: surf.name.clone(),
                        winner,
                        runner_up,
                        live,
                    }
                })
                .collect();
            Status {
                active: true,
                devices: s.bridge.surfaces.len(),
                game_devices: game_device_scope(&s.bridge),
                chroma_serving: s.chroma.is_some(),
                chroma_native_serving,
                wyvrn_ready,
                chroma_native_game,
                chroma_http_error: if s.chroma.is_some() {
                    None
                } else {
                    s.chroma_http_error.clone()
                },
                chroma_shm_sections: (0, 0),
                chroma_setup_status: String::new(),
                chroma_setup_busy: false,
                chroma_shm_roster: Vec::new(),
                wyvrn: WyvrnStatus::default(),
                surface_owners,
                // Only meaningful WHILE the native face isn't serving; cleared once it is.
                chroma_native_error: if chroma_native_serving {
                    None
                } else {
                    s.chroma_native_error.clone()
                },
                openrgb_serving: s.orgb.is_some(),
                openrgb_client_live: s
                    .orgb_client
                    .as_ref()
                    .is_some_and(OrgbClientConn::is_connected),
                openrgb_client_devices: s
                    .orgb_client
                    .as_ref()
                    .map_or(0, OrgbClientConn::device_count),
                openrgb_client_error: s
                    .orgb_client
                    .as_ref()
                    .map(OrgbClientConn::last_error)
                    .unwrap_or_default(),
                openrgb_remote_devices,
                openrgb_remote_explicit: s.explicit_remote_scene,
                obs_connected: s.obs.as_ref().is_some_and(neuron_host::net::ObsConnection::is_connected),
                obs_scene: obs.scene,
                obs_streaming: obs.streaming,
                obs_recording: obs.recording,
                chroma_clients,
                openrgb_clients,
            }
        }
        None => Status::default(),
    }
}

/// Cross-reference an adapter's client roster against the arbiter's claims:
/// a client is PAINTING a surface when it holds the topmost claim there (the
/// same ordering `resolve` composites by), and merely PRESENT when it has any
/// claim at all (layered underneath — the who-wins suppressed case).
fn client_statuses(
    roster: Vec<(SourceId, String)>,
    boards: &[(&'static str, Vec<neuron_host::shell::Claim>)],
    muted_face: bool,
) -> Vec<ClientStatus> {
    roster
        .into_iter()
        .map(|(owner, name)| {
            let mut painting: Vec<String> = Vec::new();
            let mut has_claim = false;
            for (kind, claims) in boards {
                if claims.iter().any(|c| c.owner == owner) {
                    has_claim = true;
                }
                if claims.first().is_some_and(|c| c.owner == owner)
                    && !painting.iter().any(|k| k == kind)
                {
                    painting.push((*kind).to_string());
                }
            }
            ClientStatus {
                name,
                painting,
                has_claim,
                // Its whole face is dialled to strength 0 — connected, yet painting nothing on
                // screen. NB: a strength-0 layer's alpha is 0, so the arbiter's visibility floor
                // drops it from `claims()` entirely (hence `has_claim` is false here) — that's
                // exactly why muted keys off the face policy, not the (now-invisible) claim.
                muted: muted_face,
            }
        })
        .collect()
}

/// The user's word for a surface kind (the CONNECTIONS card speaks devices,
/// not enum variants).
fn kind_word(kind: neuron_host::api::SurfaceKind) -> &'static str {
    use neuron_host::api::SurfaceKind;
    match kind {
        SurfaceKind::Keyboard => "keyboard",
        SurfaceKind::Mouse => "mouse",
        SurfaceKind::Mousepad => "mousepad",
        SurfaceKind::Headset => "headset",
        SurfaceKind::Keypad => "keypad",
        SurfaceKind::Generic => "device",
    }
}

/// The SYSTEM card readout.
pub fn status() -> Status {
    let (mut out, shm_probe): (Status, Option<ChromaShmProbe>) = {
        let g = guard();
        let out = status_of(g.as_ref());
        #[cfg(windows)]
        let probe = g.as_ref().and_then(|s| {
            s.chroma_shm
                .as_ref()
                .map(|shm| (Arc::clone(&shm.handle), Arc::clone(&shm.wyvrn_status)))
        });
        #[cfg(not(windows))]
        let probe: Option<ChromaShmProbe> = None;
        (out, probe)
    };
    // Probe OS process roster, WYVRN status, broker sections, and setup state outside HOST.
    let (roster, mut wyvrn) = chroma_shm_roster_and_wyvrn(shm_probe.as_ref());
    {
        let f = WYVRN_CATALOG_FETCH.lock().unwrap_or_else(PoisonError::into_inner);
        wyvrn.catalog_fetch_busy = f.busy;
        wyvrn.catalog_fetch_status.clone_from(&f.status);
    }
    if !wyvrn.active_game.is_empty() {
        let labeled = format!("WYVRN · {}", wyvrn.active_game);
        for owner in &mut out.surface_owners {
            if owner.winner == "WYVRN" {
                owner.winner.clone_from(&labeled);
            }
            if owner.runner_up == "WYVRN" {
                owner.runner_up.clone_from(&labeled);
            }
        }
    }
    let (sections, setup_status, setup_busy) = broker_sections_and_setup();
    out.chroma_shm_roster = roster;
    out.wyvrn = wyvrn;
    out.chroma_shm_sections = sections;
    out.chroma_setup_status = setup_status;
    out.chroma_setup_busy = setup_busy;
    cache_status(&out);
    out
}

/// Is the host live (i.e. should the app route lighting through it rather
/// than stream on its own anim thread)? Lock-free atomic read.
pub fn active() -> bool {
    HOST_ACTIVE.load(Ordering::Acquire)
}

/// Resolve which surface keys an operation addressed at `(pid, unit)` touches.
/// A named unit resolves to EXACTLY its own surface — or nothing if that unit isn't bridged;
/// falling back to a pid sibling would silently retarget a different physical device. An empty
/// unit is a pid-level operation (per-model config with no unit in hand) and fans out to every
/// surface the pid maps to, applied to each unit explicitly.
fn surface_keys(bridge: &neuron_host::bridge::Bridge, pid: u16, unit: &str) -> Vec<String> {
    if !unit.is_empty() {
        return bridge
            .key_for_unit(unit)
            .map(|k| vec![k.clone()])
            .unwrap_or_default();
    }
    bridge.keys_for_pid(pid).to_vec()
}

/// Does the host currently hold a base-lighting layer for this board?
/// (Drives the app's "compositing" indicator without the app owning a stream.)
/// `unit` names the physical board; empty = "any of the pid's boards".
pub fn has_lighting(pid: u16, unit: &str) -> bool {
    let g = guard();
    let Some(s) = g.as_ref() else { return false };
    if pid == 0 && unit.is_empty() {
        return s.base.iter().any(|(k, b)| k.starts_with(REMOTE_SURFACE_PREFIX) && b.has_claim());
    }
    surface_keys(&s.bridge, pid, unit)
        .iter()
        .any(|key| s.base.get(key).is_some_and(BaseLayer::has_claim))
}

/// Who is actually in control of a board right now — the ownership truth no
/// last-writer-wins tool can even represent, because only an arbiter has the
/// concept of "connected but suppressed".
#[derive(Clone, Debug, PartialEq)]
pub enum BoardOwner {
    /// Your own lighting is showing (no foreign claim, or one that lost).
    Yours,
    /// A named client is painting ON TOP of your base right now.
    Painting(String),
    /// A named client is connected but your base wins (the "my lighting always
    /// wins" policy) — it's here, and it's honestly not showing.
    Suppressed(String),
}

fn board_owner_from_claims(claims: &[neuron_host::shell::Claim], base_owner: SourceId) -> BoardOwner {
    let name = |c: &neuron_host::shell::Claim| {
        c.label
            .clone()
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "another app".into())
    };
    // Transient DPI/confirmation cues run at `band::CUE` under `base_owner`; exclude them so a
    // brief flash never makes an actively painting foreign client appear suppressed.
    let visible: Vec<&neuron_host::shell::Claim> =
        claims.iter().filter(|c| c.priority != band::CUE).collect();
    // The FIRST foreign claim in `visible`. Claims are sorted winner-first (priority, seq desc),
    // so everything ABOVE it in the list is necessarily OURS (the base owner). Its POSITION is the
    // truth, read from the LIVE arbiter, never from a remembered band.
    let Some(idx) = visible.iter().position(|c| c.owner != base_owner) else {
        return BoardOwner::Yours; // no foreign claim → your lighting owns this surface
    };
    let top = visible[idx];
    if idx == 0 {
        BoardOwner::Painting(name(top))
    } else {
        BoardOwner::Suppressed(name(top))
    }
}

/// The LIGHTING page's truth, in one call. Walks the arbiter's claims for the
/// selected board (topmost-first) and reports whether the winner is yours or a
/// foreign client — and, distinctly, whether a foreign client is present but
/// LOST to your base (policy = my lighting wins). Names come from the kernel's
/// per-owner labels, set by the adapter the instant the client announced
/// itself (a Chroma session's title, an `OpenRGB` client's name); an unnamed
/// client reads as "another app".
pub fn board_owner(pid: u16, unit: &str) -> BoardOwner {
    let g = guard();
    let Some(s) = g.as_ref() else {
        return BoardOwner::Yours;
    };
    let now = Instant::now();

    // A named unit reads ITS OWN surface's truth — the selected board's strip must not report
    // an identical twin's foreign claim as if it were here. A pid-level read (empty unit) scans
    // every surface and reports the most urgent finding: Painting outranks Suppressed outranks
    // Yours.
    let mut best = BoardOwner::Yours;
    for key in surface_keys(&s.bridge, pid, unit) {
        let claims = s.handle.claims(&key, now);
        let status = board_owner_from_claims(&claims, s.base_owner);
        if matches!(status, BoardOwner::Painting(_)) {
            return status; // nothing else can outrank this
        }
        if matches!(best, BoardOwner::Yours) {
            best = status;
        }
    }
    best
}

/// An exclusive window over one device's feature-report channel: while this
/// guard lives, the pid's host writer is PARKED (frames stop) so a transient
/// open — the DEVICE page's getter sweep, a read-back-verified setter, the
/// backup snapshot — can't have its replies clobbered by streaming lighting
/// writes. That race is what left every readout at "—" while lighting
/// streamed: the writer's `set_feature` overwrote the getter's pending reply
/// and every read timed out. Frames resume on drop (the writer re-bases its
/// deadline — no burst). `None` when the host is off or the device isn't
/// bridged: no stream, no race, nothing to gate.
///
/// Holds every writer pauser gated by one guard — usually one, but a pid that maps to two
/// identical devices (see `Bridge::keys_for_pid`) parks BOTH. That's a deliberate superset:
/// parking a twin's writer for the duration of a read costs a few skipped frames, while a
/// too-narrow gate that guessed wrong would re-introduce the reply-clobber race. Reads stay
/// pid-gated even though writes are unit-addressed.
pub struct IoGate(Vec<neuron_host::writer::WriterPauser>);

impl Drop for IoGate {
    fn drop(&mut self) {
        for p in &self.0 {
            p.release();
        }
    }
}

pub fn io_gate(pid: u16) -> Option<IoGate> {
    let pausers = io_pausers(pid)?;
    neuron_host::writer::WriterPauser::engage_all(&pausers);
    Some(IoGate(pausers))
}

/// Interactive settings require an acknowledgement before taking the wire.
pub fn require_io_gate(pid: u16) -> anyhow::Result<Option<IoGate>> {
    let Some(pausers) = io_pausers(pid) else { return Ok(None) };
    anyhow::ensure!(
        neuron_host::writer::WriterPauser::try_engage_all(&pausers),
        "lighting writer is busy; retry the device setting"
    );
    Ok(Some(IoGate(pausers)))
}

fn io_pausers(pid: u16) -> Option<Vec<neuron_host::writer::WriterPauser>> {
    let pausers: Vec<_> = {
        let g = guard();
        let s = g.as_ref()?;
        s.bridge
            .keys_for_pid(pid)
            .iter()
            .filter_map(|k| s.bridge.pauser(k))
            .collect()
    };
    // The host lock is released before callers wait for a writer.
    (!pausers.is_empty()).then_some(pausers)
}

/// Gate EVERY bridged device at once — for whole-fleet reads (the profile
/// capture, the backup sweep) that walk devices core-side where per-pid
/// gating can't reach.
pub fn io_gate_all() -> Vec<IoGate> {
    let pausers: Vec<_> = {
        let g = guard();
        match g.as_ref() {
            Some(s) => s
                .bridge
                .surfaces
                .iter()
                .filter_map(|i| s.bridge.pauser(&i.key))
                .collect(),
            None => Vec::new(),
        }
    };
    if pausers.is_empty() {
        return Vec::new();
    }
    neuron_host::writer::WriterPauser::engage_all(&pausers);
    vec![IoGate(pausers)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LightingRoute { Hosted, LocalEligible, HostOwnedUnavailable }

pub fn owns_surface(pid: u16, unit: &str) -> bool {
    guard().as_ref().is_some_and(|s| !surface_keys(&s.bridge, pid, unit).is_empty())
}

pub fn has_remote_surfaces() -> bool {
    active() && REMOTE_SURFACES_PRESENT.load(Ordering::Acquire)
}

/// True when the OpenRGB client adapter already owns at least one surface or is currently active
/// and enabled (so initial scene seeding/restoration before TCP handshake completes can still land
/// in `last_base_scene` and `[lighting.remote]`).
pub fn remote_lighting_eligible() -> bool {
    has_remote_surfaces() || (active() && crate::prefs::host_openrgb_client())
}

pub fn base_scene(pid: u16, unit: &str) -> Option<neuron::pattern::LiveSceneHandle> {
    let g = guard();
    let s = g.as_ref()?;
    surface_keys(&s.bridge, pid, unit).iter().find_map(|key| {
        let base = s.base.get(key)?;
        base.has_claim().then(|| base.content.handle())
    })
}

/// Set the dedicated remote (`[lighting.remote]`) scene for `openrgb-remote:*` surfaces.
pub fn set_remote_lighting(defs: Vec<LayerDef>, fps: u32, hint: neuron::pattern::TransitionHint) -> LightingRoute {
    set_lighting_board(0, "", defs, fps, hint, true)
}

/// Route a board scene per physical surface, optionally mirroring local board scenes onto remotes
/// when no explicit remote scene is active.
pub fn set_lighting_board(
    pid: u16,
    unit: &str,
    defs: Vec<LayerDef>,
    fps: u32,
    hint: neuron::pattern::TransitionHint,
    mirror_remotes: bool,
) -> LightingRoute {
    if neuron::writes::writes_paused() {
        return LightingRoute::HostOwnedUnavailable;
    }
    let clamped_fps = fps.clamp(1, neuron::lighting::MAX_STREAM_FPS);
    let call_seq = BASE_SCENE_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let want_band = if crate::prefs::host_base_always_wins() {
        band::OVERRIDE
    } else {
        band::BASE
    };

    struct PendingClaim {
        key: String,
        target: neuron::pattern::SurfaceIdentity,
        pace: Arc<std::sync::atomic::AtomicU32>,
        prev_gen: Option<u64>,
    }

    let (total, mut accepted, pending) = {
        let mut g = guard();
        let Some(s) = g.as_mut() else { return LightingRoute::LocalEligible };
        let remote_only = pid == 0 && unit.is_empty();
        if remote_only || (mirror_remotes && !s.explicit_remote_scene) {
            s.last_base_scene = Some((defs.clone(), fps, hint));
            if remote_only {
                s.explicit_remote_scene = true;
            }
            let remote_infos = s.handle.surfaces();
            let remote_claimed = sync_remote_base_scenes(s, &remote_infos, true, Instant::now());
            if remote_only {
                return if remote_claimed > 0 || crate::prefs::host_openrgb_client() {
                    LightingRoute::Hosted
                } else {
                    LightingRoute::LocalEligible
                };
            }
        }
        let keys: Vec<String> = surface_keys(&s.bridge, pid, unit);
        if keys.is_empty() {
            return LightingRoute::LocalEligible;
        }
        let total = keys.len();
        let mut accepted = 0;
        let mut pending = Vec::new();
        for key in keys {
            let Some((rows, cols)) = s.bridge.grid_of(&key) else {
                continue;
            };
            let Some(pace) = s.bridge.pace(&key) else {
                continue;
            };
            if let Some(existing) = s.base.get_mut(&key) {
                if existing.band == want_band && existing.content.healthy() {
                    if let Err(error) = existing.content.update_scene(defs.clone(), hint) {
                        eprintln!("neuron-host: scene rejected for {key}: {error}");
                        continue;
                    }
                    existing.seq = call_seq;
                    pace.store(clamped_fps, Ordering::Relaxed);
                    if existing.layer.is_some() {
                        accepted += 1;
                    }
                    continue;
                }
            }
            let prev_gen = s.base.get(&key).map(|b| b.content.handle().generation());
            let target = neuron::pattern::SurfaceIdentity {
                pid,
                unit: unit.to_string(),
                plane: key.clone(),
                dimensions: (rows, cols),
            };
            pending.push(PendingClaim { key, target, pace, prev_gen });
        }
        (total, accepted, pending)
    };

    if pending.is_empty() {
        return if accepted == total {
            LightingRoute::Hosted
        } else {
            LightingRoute::HostOwnedUnavailable
        };
    }

    // Phase 2: construct new `CompositorContent` instances outside `HOST`.
    let mut built = Vec::with_capacity(pending.len());
    for item in pending {
        match CompositorContent::new_bound(defs.clone(), item.target.clone(), Arc::clone(&item.pace)) {
            Ok(live) => built.push((item, live)),
            Err(error) => {
                eprintln!("neuron-host: invalid scene for {}: {error:?}", item.key);
            }
        }
    }

    if neuron::writes::writes_paused() {
        return LightingRoute::HostOwnedUnavailable;
    }

    // Phase 3: re-acquire `HOST`, verify each surface & generation, and claim the new layers.
    let mut g = guard();
    let Some(s) = g.as_mut() else { return LightingRoute::LocalEligible };
    let now = Instant::now();
    let live_band = if crate::prefs::host_base_always_wins() {
        band::OVERRIDE
    } else {
        band::BASE
    };
    let mut h = s.handle.clone();
    for (item, live) in built {
        let Some(cur_dims) = s.bridge.grid_of(&item.key) else { continue };
        let Some(cur_pace) = s.bridge.pace(&item.key) else { continue };
        if cur_dims != item.target.dimensions || !Arc::ptr_eq(&cur_pace, &item.pace) {
            continue;
        }
        if let Some(existing) = s.base.get_mut(&item.key) {
            if existing.seq > call_seq {
                // A newer caller already updated or claimed this surface while we built outside `HOST`.
                if existing.layer.is_some() {
                    accepted += 1;
                }
                continue;
            }
            if Some(existing.content.handle().generation()) != item.prev_gen
                && existing.band == live_band
                && existing.content.healthy()
            {
                if existing.content.update_scene(defs.clone(), hint).is_ok() {
                    existing.seq = call_seq;
                    cur_pace.store(clamped_fps, Ordering::Relaxed);
                    if existing.layer.is_some() {
                        accepted += 1;
                    }
                }
                continue;
            }
        }
        if let Some(layer) = s.base.remove(&item.key).and_then(|old| old.layer) {
            h.release(layer);
        }
        let content = Content::Live(Box::new(live.clone()));
        let layer = h.claim(
            &item.key,
            s.base_owner,
            live_band,
            LeaseSpec::Pinned,
            content,
            now,
        );
        if layer.is_some() {
            cur_pace.store(clamped_fps, Ordering::Relaxed);
            accepted += 1;
        }
        s.base.insert(
            item.key,
            BaseLayer {
                layer,
                band: live_band,
                content: live,
                pace: cur_pace,
                seq: call_seq,
            },
        );
    }
    if accepted == total {
        LightingRoute::Hosted
    } else {
        LightingRoute::HostOwnedUnavailable
    }
}

#[cfg(test)]
fn set_lighting_board_state(
    s: &mut HostState,
    pid: u16,
    unit: &str,
    defs: Vec<LayerDef>,
    fps: u32,
    hint: neuron::pattern::TransitionHint,
    mirror_remotes: bool,
) -> LightingRoute {
    let remote_only = pid == 0 && unit.is_empty();
    if remote_only || (mirror_remotes && !s.explicit_remote_scene) {
        s.last_base_scene = Some((defs.clone(), fps, hint));
        if remote_only {
            s.explicit_remote_scene = true;
        }
        let remote_infos = s.handle.surfaces();
        let remote_claimed = sync_remote_base_scenes(s, &remote_infos, true, Instant::now());
        if remote_only {
            return if remote_claimed > 0 || crate::prefs::host_openrgb_client() {
                LightingRoute::Hosted
            } else {
                LightingRoute::LocalEligible
            };
        }
    }
    let keys: Vec<String> = surface_keys(&s.bridge, pid, unit);
    if keys.is_empty() {
        return LightingRoute::LocalEligible;
    }
    let total = keys.len();
    // Normally the user's lighting is the BASE layer and games sit above it at SESSION. When
    // "my lighting always wins" is on, the base claims the OVERRIDE band instead, outranking every
    // visitor (they keep painting underneath but never show — the suppressed case). A live toggle
    // re-applies the stack (see the glue callback), and the band-change path below (release +
    // re-claim when the band differs) re-pins each surface at the new priority.
    let want_band = if crate::prefs::host_base_always_wins() {
        band::OVERRIDE
    } else {
        band::BASE
    };
    let now = Instant::now();
    let mut accepted = 0;
    for key in keys {
        let Some((rows, cols)) = s.bridge.grid_of(&key) else {
            continue;
        };
        let Some(pace) = s.bridge.pace(&key) else {
            continue;
        };
        pace.store(
            fps.clamp(1, neuron::lighting::MAX_STREAM_FPS),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut h = s.handle.clone();
        if let Some(existing) = s.base.get(&key) {
            // Reuse the layer (no flicker) only if it's already at the right band;
            // a band change or a vanished layer (kernel rebirth) falls through to
            // a fresh claim.
            // Heartbeat checks claim liveness; ordinary edits never wait on the actor's render work.
            if existing.band == want_band && existing.content.healthy() {
                if let Err(error) = existing.content.update_scene(defs.clone(), hint) {
                    eprintln!("neuron-host: scene rejected for {key}: {error}");
                    continue;
                }
                if existing.layer.is_some() { accepted += 1; }
                continue;
            }
        }
        let target = neuron::pattern::SurfaceIdentity { pid, unit: unit.to_string(), plane: key.clone(), dimensions: (rows, cols) };
        let live = match CompositorContent::new_bound(defs.clone(), target, Arc::clone(&pace)) {
            Ok(live) => live,
            Err(error) => { eprintln!("neuron-host: invalid scene for {key}: {error:?}"); continue; }
        };
        if let Some(layer) = s.base.remove(&key).and_then(|old| old.layer) { h.release(layer); }
        let content = Content::Live(Box::new(live.clone()));
        let layer = h.claim(
            &key,
            s.base_owner,
            want_band,
            LeaseSpec::Pinned,
            content,
            now,
        );
        if layer.is_some() { accepted += 1; }
        s.base.insert(key, BaseLayer { layer, band: want_band, content: live, pace, seq: 0 });
    }
    if accepted == total { LightingRoute::Hosted } else { LightingRoute::HostOwnedUnavailable }
}

/// Live re-pace a board's base (the fps slider), no restart. `unit` names the board; empty
/// re-paces every surface the pid maps to. Mirrors `AppRuntime::set_anim_fps`.
pub fn set_fps(pid: u16, unit: &str, fps: u32) {
    let g = guard();
    if let Some(s) = g.as_ref() {
        if pid == 0 && unit.is_empty() {
            let clamped = fps.clamp(1, neuron::lighting::MAX_STREAM_FPS);
            for (k, b) in &s.base {
                if k.starts_with(REMOTE_SURFACE_PREFIX) {
                    b.pace.store(clamped, std::sync::atomic::Ordering::Relaxed);
                }
            }
            return;
        }
        for key in surface_keys(&s.bridge, pid, unit) {
            if !s.bridge.set_fps(&key, fps) {
                eprintln!("neuron-host: no writer for surface {key}");
            }
        }
    }
}

/// Drop a board's base layer — the board goes unclaimed and the writer leaves its last frame
/// latched (onboard-first). Used when the app clears a stack. `unit` names the board; empty
/// drops every surface the pid maps to.
pub fn clear_lighting(pid: u16, unit: &str) {
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    if pid == 0 && unit.is_empty() {
        s.last_base_scene = None;
        s.explicit_remote_scene = false;
        let keys: Vec<String> = s
            .base
            .keys()
            .filter(|k| k.starts_with(REMOTE_SURFACE_PREFIX))
            .cloned()
            .collect();
        for key in keys {
            if let Some(layer) = s.base.remove(&key).and_then(|b| b.layer) { s.handle.clone().release(layer); }
        }
        return;
    }
    let keys: Vec<String> = surface_keys(&s.bridge, pid, unit);
    for key in keys {
        if let Some(layer) = s.base.remove(&key).and_then(|b| b.layer) { s.handle.clone().release(layer); }
    }
}

/// Drop EVERY board's base layer — the host-side twin of [`clear_lighting`] for the app's global
/// stop path (writes-paused kill-switch / Observe stance). Without this, a board composited
/// through the host would be invisible to "stop every stream": its base layer would stay claimed
/// and the writer would keep painting while local streams were all cut. No-op when the host is
/// inactive (nothing owns the base).
pub fn clear_all_lighting() {
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    s.last_base_scene = None;
    s.explicit_remote_scene = false;
    let mut h = s.handle.clone();
    for (_key, b) in s.base.drain() {
        if let Some(layer) = b.layer { h.release(layer); }
    }
    for (_key, layer) in s.cue_layers.drain() {
        h.release(layer);
    }
}

#[derive(Clone)]
struct FadeCue {
    rgb: neuron_host::arbiter::Rgb,
    leds: usize,
    started: Instant,
    duration: Duration,
    alpha_now: f32,
}

impl FadeCue {
    fn new(rgb: neuron_host::arbiter::Rgb, leds: usize, started: Instant, duration: Duration) -> Self {
        Self {
            rgb,
            leds,
            started,
            duration: duration.max(Duration::from_millis(1)),
            alpha_now: 1.0,
        }
    }

    fn eval_alpha(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f32();
        let total = self.duration.as_secs_f32().max(0.001);
        let t = (elapsed / total).clamp(0.0, 1.0);
        if t <= 0.55 {
            1.0
        } else {
            (1.0 - (t - 0.55) / 0.45).clamp(0.0, 1.0)
        }
    }
}

impl neuron_host::arbiter::LiveContent for FadeCue {
    fn render(&mut self, now: Instant) -> Vec<Option<neuron_host::arbiter::Rgb>> {
        self.alpha_now = self.eval_alpha(now);
        vec![Some(self.rgb); self.leds]
    }

    fn boxed_clone(&self) -> Box<dyn neuron_host::arbiter::LiveContent> {
        Box::new(self.clone())
    }

    fn alpha(&self) -> f32 {
        self.alpha_now
    }
}

fn flash_dpi_cue_on(
    h: &mut HostHandle,
    base_owner: SourceId,
    cue_layers: &mut HashMap<String, LayerId>,
    target_keys: &[String],
    rgb: (u8, u8, u8),
    duration: Duration,
    mut on_claimed: impl FnMut(&str),
) -> bool {
    if target_keys.is_empty() {
        return false;
    }
    let all = h.surfaces();
    let now = Instant::now();
    let duration = duration.clamp(Duration::from_millis(100), Duration::from_secs(3));
    let color = neuron_host::arbiter::Rgb(rgb.0, rgb.1, rgb.2);
    let mut claimed_any = false;
    for key in target_keys {
        // Release only the replaced target surface so concurrent cues on twin/other boards stay alive.
        if let Some(old) = cue_layers.remove(key) {
            h.release(old);
        }
        let has_lower_claim = h.claims(key, now).iter().any(|c| c.priority != band::CUE);
        if !has_lower_claim {
            continue;
        }
        let Some(leds) = all.iter().find(|i| i.key == *key).map(|i| i.leds).filter(|n| *n > 0) else {
            continue;
        };
        let content = Content::Live(Box::new(FadeCue::new(color, leds, now, duration)));
        if let Some(id) = h.claim(
            key,
            base_owner,
            band::CUE,
            LeaseSpec::Ttl(duration),
            content,
            now,
        ) {
            cue_layers.insert(key.clone(), id);
            on_claimed(key);
            claimed_any = true;
        }
    }
    claimed_any
}

/// Briefly pulse target host surfaces with `rgb` at `band::CUE` under `base_owner` (never flagged
/// as a foreign app in `board_owner`). Returns `true` when this call claimed at least one
/// actively lit surface.
pub fn flash_dpi_cue(
    pid: u16,
    unit: &str,
    rgb: (u8, u8, u8),
    duration: Duration,
    all_surfaces: bool,
) -> bool {
    if neuron::writes::writes_paused() {
        return false;
    }
    let mut g = guard();
    let Some(s) = g.as_mut() else { return false };
    let mut h = s.handle.clone();
    let target_keys: Vec<String> = if all_surfaces {
        h.surfaces().into_iter().map(|i| i.key).collect()
    } else if pid != 0 || !unit.is_empty() {
        surface_keys(&s.bridge, pid, unit)
    } else {
        Vec::new()
    };
    let wake_for = duration.clamp(Duration::from_millis(100), Duration::from_secs(3))
        + Duration::from_millis(100);
    let bridge = &s.bridge;
    let base_owner = s.base_owner;
    let cue_layers = &mut s.cue_layers;
    flash_dpi_cue_on(&mut h, base_owner, cue_layers, &target_keys, rgb, duration, |key| {
        bridge.wake_surface(key, wake_for);
    })
}

/// Includes pending base claims so a safety stop also cancels their recovery intent.
pub fn any_lighting() -> bool {
    let g = guard();
    g.as_ref().is_some_and(|s| !s.base.is_empty())
}

/// Recover the app's base lighting after a contained kernel rebirth. A kernel
/// fault is caught and the actor is reborn from its surface seed, but EVERY lease
/// is swept — leases are never reborn, sessions must re-claim (the app is a
/// session here, `base_owner`). So the app's animated base layers silently vanish
/// from the arbiter while the device writers keep running and leave the last
/// frame latched: local lighting freezes until something forces a fresh
/// `set_lighting`. This is that force. For each tracked base layer it probes
/// liveness — a `refresh` on a Pinned lease is a pure existence check (`false` =
/// the layer is gone) — and re-claims any that vanished from the RETAINED defs,
/// rebuilding an identical `Content::Live` so the base resumes on its own.
///
/// Called ~1s from the app heartbeat. A no-op when the host is off or every base
/// is still alive (the common case: one cheap round-trip per base surface). A
/// rebirth in progress makes the probe block until the reborn kernel answers —
/// the same brief, once-per-fault stall any host call sees during rebirth.
pub fn heartbeat() {
    // Try-lock SHM_LIFECYCLE before HOST so a retry tick skips cleanly when an OFF teardown is
    // in flight, without ever blocking the UI heartbeat or inverting lock order.
    let shm_lifecycle = SHM_LIFECYCLE.try_lock().ok();
    #[cfg(not(windows))]
    let _ = &shm_lifecycle;
    #[allow(unused_mut)]
    let mut retired_shm: Option<ChromaShm> = None;
    let mut g = guard();
    let Some(s) = g.as_mut() else { return };
    let now = Instant::now();
    #[cfg(windows)]
    if shm_lifecycle.is_some()
        && crate::prefs::host_chroma()
        && (s.chroma_shm.is_none()
            || s.chroma_shm.as_ref().is_some_and(|shm| {
                shm.wyvrn.is_none() && shm.handle.wyvrn_event_head().is_none()
            }))
        && now >= s.chroma_native_retry_at
    {
        s.chroma_native_retry_at = now + Duration::from_secs(5);
        if neuron_host::adapters::chroma_shm::server::seeded_sections_present() {
            retired_shm = retire_native_chroma(s);
            let mut h = s.handle.clone();
            let (shm, err) = spawn_chroma_shm(
                &s.bridge, &mut h, Arc::clone(&s.chroma_policy), false,
            );
            WYVRN_READY.store(wyvrn_ring_ready(shm.as_ref()), Ordering::Release);
            s.chroma_shm = shm;
            s.chroma_native_error = err;
        }
    }
    let infos = s.handle.surfaces();
    let has_remote = infos.iter().any(|i| i.key.starts_with(REMOTE_SURFACE_PREFIX) && i.leds > 0);
    REMOTE_SURFACES_PRESENT.store(has_remote, Ordering::Release);
    let _ = sync_remote_base_scenes(s, &infos, false, now);
    if neuron::writes::writes_paused() {
        return;
    }
    let mut h = s.handle.clone();
    // Base layers whose kernel claim no longer exists — swept by a rebirth.
    let dead: Vec<String> = s
        .base
        .iter()
        .filter(|(_, b)| !b.content.healthy() || b.layer.is_none_or(|layer| !h.refresh(layer, now)))
        .map(|(k, _)| k.clone())
        .collect();
    for key in dead {
        // Drop the stale bookkeeping first, then re-establish from the retained
        // defs — same stack, same band, a fresh compositor. Reuses the exact
        // claim path `set_lighting` uses; the per-surface fps atomic persists in
        // the bridge, so pace carries across the rebirth untouched.
        let Some(mut old) = s.base.remove(&key) else { continue };
        if let Some(layer) = old.layer.take() { h.release(layer); }
        let remote_info = if key.starts_with(REMOTE_SURFACE_PREFIX) {
            let Some(info) = infos.iter().find(|i| i.key == key) else { continue };
            Some(info)
        } else {
            None
        };
        let (rows, cols, pace) = if let Some(info) = remote_info {
            let (r, c) = remote_dims(info);
            let fps = s
                .last_base_scene
                .as_ref()
                .map_or(30, |(_, f, _)| *f)
                .clamp(1, neuron::lighting::MAX_STREAM_FPS);
            (r, c, Arc::new(std::sync::atomic::AtomicU32::new(fps)))
        } else {
            let Some((rows, cols)) = s.bridge.grid_of(&key) else { s.base.insert(key, old); continue };
            let Some(pace) = s.bridge.pace(&key) else { s.base.insert(key, old); continue };
            (rows, cols, pace)
        };
        let defs = old.content.handle().desired_definitions().to_vec();
        let mut target = old.content.handle().target().clone();
        target.dimensions = (rows, cols);
        let live = match CompositorContent::new_bound(defs.clone(), target, Arc::clone(&pace)) {
            Ok(live) => live,
            Err(error) => { eprintln!("neuron-host: recovery scene failed: {error}"); s.base.insert(key, old); continue; }
        };
        let content = if let Some(info) = remote_info {
            make_remote_content(info, live.clone())
        } else {
            Content::Live(Box::new(live.clone()))
        };
        let layer = h.claim(&key, s.base_owner, old.band, LeaseSpec::Pinned, content, now);
        s.base.insert(key, BaseLayer { layer, band: old.band, content: live, pace, seq: old.seq });
    }
    // The native-Chroma game layers ride the SAME tick: refresh their Heartbeat leases while a
    // game is live (or fading out), re-claim any a rebirth swept, and let them lapse — base back —
    // once no game remains. This is what keeps the SESSION-band game layer inside the arbiter's
    // "session-shaped ⇒ Heartbeat" invariant rather than pinned-forever.
    refresh_chroma_shm(s, now);
    drop(g);
    drop(retired_shm);
}

#[derive(Clone)]
struct MappedRemoteContent {
    live: CompositorContent,
    info: neuron_host::api::SurfaceInfo,
}

impl neuron_host::arbiter::LiveContent for MappedRemoteContent {
    fn render(&mut self, now: Instant) -> Vec<Option<neuron_host::arbiter::Rgb>> {
        let rendered = self.live.render(now);
        let mut out = vec![None; self.info.leds];
        if let Some(g) = self.info.grid {
            let mut touched = vec![false; self.info.leds];
            let (mut sum_r, mut sum_g, mut sum_b, mut count) = (0u64, 0u64, 0u64, 0u64);
            for r in 0..g.rows {
                for c in 0..g.cols {
                    let Some(cell) = rendered.get(r * g.cols + c).copied().flatten() else {
                        continue;
                    };
                    sum_r += u64::from(cell.0);
                    sum_g += u64::from(cell.1);
                    sum_b += u64::from(cell.2);
                    count += 1;
                    if let Some(idx) = self.info.led_at(r, c) {
                        if let Some(slot) = out.get_mut(idx) {
                            *slot = Some(cell);
                            touched[idx] = true;
                        }
                    }
                }
            }
            if let (Some(r), Some(g), Some(b)) = (
                sum_r.checked_div(count),
                sum_g.checked_div(count),
                sum_b.checked_div(count),
            ) {
                let mean = neuron_host::arbiter::Rgb(r as u8, g as u8, b as u8);
                for (slot, was_mapped) in out.iter_mut().zip(touched) {
                    if !was_mapped {
                        *slot = Some(mean);
                    }
                }
            }
        } else {
            for (dst, src) in out.iter_mut().zip(rendered) {
                *dst = src;
            }
        }
        out
    }

    fn boxed_clone(&self) -> Box<dyn neuron_host::arbiter::LiveContent> {
        Box::new(self.clone())
    }
}

fn make_remote_content(
    info: &neuron_host::api::SurfaceInfo,
    live: CompositorContent,
) -> Content {
    Content::Live(Box::new(MappedRemoteContent {
        live,
        info: info.clone(),
    }))
}

fn remote_dims(info: &neuron_host::api::SurfaceInfo) -> (u8, u8) {
    if let Some(g) = info.grid {
        return (
            g.rows.clamp(1, usize::from(u8::MAX)) as u8,
            g.cols.clamp(1, usize::from(u8::MAX)) as u8,
        );
    }
    let rows = info.leds.div_ceil(usize::from(u8::MAX)).clamp(1, usize::from(u8::MAX));
    let cols = info.leds.div_ceil(rows).clamp(1, usize::from(u8::MAX));
    (rows as u8, cols as u8)
}

fn sync_remote_base_scenes(
    s: &mut HostState,
    infos: &[neuron_host::api::SurfaceInfo],
    force_update: bool,
    now: Instant,
) -> usize {
    let stale: Vec<String> = s
        .base
        .keys()
        .filter(|k| k.starts_with(REMOTE_SURFACE_PREFIX) && !infos.iter().any(|i| &i.key == *k))
        .cloned()
        .collect();
    for key in stale {
        if let Some(layer) = s.base.remove(&key).and_then(|old| old.layer) {
            s.handle.clone().release(layer);
        }
    }
    if neuron::writes::writes_paused() {
        return 0;
    }
    let Some((defs, fps, hint)) = s.last_base_scene.clone() else {
        return 0;
    };
    let want_band = if crate::prefs::host_base_always_wins() {
        band::OVERRIDE
    } else {
        band::BASE
    };
    let pace_fps = fps.clamp(1, neuron::lighting::MAX_STREAM_FPS);
    let mut h = s.handle.clone();
    let mut claimed = 0usize;
    for info in infos
        .iter()
        .filter(|i| i.key.starts_with(REMOTE_SURFACE_PREFIX) && i.leds > 0)
    {
        let (rows, cols) = remote_dims(info);
        if let Some(existing) = s.base.get(&info.key) {
            if existing.band == want_band
                && existing.has_claim()
                && existing.content.handle().target().dimensions == (rows, cols)
            {
                if force_update {
                    existing.pace.store(pace_fps, std::sync::atomic::Ordering::Relaxed);
                    if let Err(error) = existing.content.update_scene(defs.clone(), hint) {
                        eprintln!("neuron-host: remote scene rejected for {}: {error}", info.key);
                        continue;
                    }
                }
                claimed += 1;
                continue;
            }
        }
        let target = neuron::pattern::SurfaceIdentity {
            pid: 0,
            unit: info.key.clone(),
            plane: info.key.clone(),
            dimensions: (rows, cols),
        };
        let pace = Arc::new(std::sync::atomic::AtomicU32::new(pace_fps));
        let live = match CompositorContent::new_bound(defs.clone(), target, Arc::clone(&pace)) {
            Ok(live) => live,
            Err(error) => {
                eprintln!(
                    "neuron-host: invalid remote scene for {}: {error:?}",
                    info.key
                );
                continue;
            }
        };
        if let Some(layer) = s.base.remove(&info.key).and_then(|old| old.layer) {
            h.release(layer);
        }
        let content = make_remote_content(info, live.clone());
        let layer = h.claim(
            &info.key,
            s.base_owner,
            want_band,
            LeaseSpec::Pinned,
            content,
            now,
        );
        if layer.is_some() {
            claimed += 1;
        }
        s.base.insert(
            info.key.clone(),
            BaseLayer {
                layer,
                band: want_band,
                content: live,
                pace,
                seq: 0,
            },
        );
    }
    claimed
}

static HAPTICS_PROFILE_IDX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static HAPTICS_INTENSITY_PERMILLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);
static HAPTIC_POLICY: Mutex<Option<(HashSet<String>, HashMap<String, f32>)>> = Mutex::new(None);

/// Refresh in-memory per-device haptic permissions and gains from saved prefs.
pub fn apply_haptic_prefs() {
    let disabled: HashSet<String> = crate::prefs::host_haptic_disabled_devices()
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let gains: HashMap<String, f32> = crate::prefs::host_haptic_device_gains()
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 }))
        .collect();
    *HAPTIC_POLICY.lock().unwrap_or_else(PoisonError::into_inner) = Some((disabled, gains));
}

/// Update one device's in-memory haptic gain immediately (while prefs save is debounced).
pub fn set_haptic_device_gain_live(id: &str, gain: f32) {
    let key = id.to_ascii_lowercase();
    let clamped = if gain.is_finite() { gain.clamp(0.0, 1.0) } else { 1.0 };
    let mut g = HAPTIC_POLICY.lock().unwrap_or_else(PoisonError::into_inner);
    let (_, gains) = g.get_or_insert_with(|| {
        let d = crate::prefs::host_haptic_disabled_devices()
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let m = crate::prefs::host_haptic_device_gains()
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 }))
            .collect();
        (d, m)
    });
    if (clamped - 1.0).abs() <= 0.001 {
        gains.remove(&key);
    } else {
        gains.insert(key, clamped);
    }
}

fn haptic_device_policy(id: &str) -> (bool, f32) {
    let key = id.to_ascii_lowercase();
    let mut g = HAPTIC_POLICY.lock().unwrap_or_else(PoisonError::into_inner);
    let (disabled, gains) = g.get_or_insert_with(|| {
        let d = crate::prefs::host_haptic_disabled_devices()
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let m = crate::prefs::host_haptic_device_gains()
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 }))
            .collect();
        (d, m)
    });
    let enabled = !disabled.contains(&key);
    let gain = gains.get(&key).copied().unwrap_or(1.0);
    (enabled, gain)
}

fn collect_haptic_devices(wb_devs: &[String], pads: &[String]) -> Vec<HapticDeviceStatus> {
    let mut out = Vec::new();
    for dev in wb_devs {
        let is_pad = pads.iter().any(|p| p.eq_ignore_ascii_case(dev));
        let kind = if is_pad { "HD rumble" } else { "wideband" };
        let fallback = if is_pad { "Controller" } else { "Wideband haptics" };
        let base = u16::from_str_radix(&neuron::controls::pid_from_path(dev), 16)
            .map_or_else(|_| fallback.to_string(), |p| neuron::badge::name(neuron::registry::CanonicalPid::of(p)));
        let gated = neuron::sensa::requires_sensa_gate(dev) && !neuron::sensa::sensa_writes_enabled();
        let (enabled, gain) = haptic_device_policy(dev);
        out.push(HapticDeviceStatus {
            id: dev.clone(),
            name: base,
            kind: kind.to_string(),
            gated,
            enabled,
            gain,
        });
    }
    for pad in pads {
        if wb_devs.iter().any(|w| w.eq_ignore_ascii_case(pad)) {
            continue;
        }
        let base = u16::from_str_radix(&neuron::controls::pid_from_path(pad), 16)
            .map_or_else(|_| "Gamepad".to_string(), |p| neuron::badge::name(neuron::registry::CanonicalPid::of(p)));
        let (enabled, gain) = haptic_device_policy(pad);
        out.push(HapticDeviceStatus {
            id: pad.clone(),
            name: base,
            kind: "rumble".to_string(),
            gated: false,
            enabled,
            gain,
        });
    }
    out
}

pub fn set_haptics_profile(idx: i32) {
    let clamped = match idx {
        1 => 1,
        2 => 2,
        _ => 0,
    };
    HAPTICS_PROFILE_IDX.store(clamped, Ordering::Release);
}

pub fn haptics_profile_idx() -> i32 {
    match HAPTICS_PROFILE_IDX.load(Ordering::Acquire) {
        1 => 1,
        2 => 2,
        _ => 0,
    }
}

pub fn set_haptics_intensity(scale: f32) {
    let clamped = if scale.is_finite() { scale.clamp(0.0, 1.0) } else { 1.0 };
    HAPTICS_INTENSITY_PERMILLE.store((clamped * 1000.0).round() as u32, Ordering::Release);
}

pub fn haptics_intensity() -> f32 {
    (HAPTICS_INTENSITY_PERMILLE.load(Ordering::Acquire) as f32 / 1000.0).clamp(0.0, 1.0)
}

fn active_wideband_profile() -> neuron::haptics::TactileProfile {
    match HAPTICS_PROFILE_IDX.load(Ordering::Acquire) {
        1 => neuron::haptics::TactileProfile::WidebandLra { min_hz: 45, max_hz: 200, resonant_hz: 110 },
        2 => neuron::haptics::TactileProfile::WidebandLra { min_hz: 30, max_hz: 280, resonant_hz: 105 },
        _ => neuron::haptics::TactileProfile::KRAKEN_V4_PRO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_base_retains_desired_scene_without_claiming_live_output() {
        let pace = Arc::new(std::sync::atomic::AtomicU32::new(30));
        let content = CompositorContent::new(vec![LayerDef::default()], 1, 2,
            Arc::clone(&pace)).unwrap();
        let pending = BaseLayer { layer: None, band: band::BASE, content, pace, seq: 0 };
        let handle = pending.content.handle();
        assert!(!pending.has_claim());
        assert!(handle.latest().is_none());
        let scene = vec![LayerDef { spectrum: neuron::spectrum::Spectrum::solid(
            neuron::lighting::Rgb::new(0, 150, 100)), ..Default::default() }];
        pending.content.update_scene(scene.clone(), neuron::pattern::TransitionHint::Edit).unwrap();
        assert!(!pending.has_claim());
        assert!(neuron::pattern::same_scene_contents(&handle.desired_definitions(), &scene));
        let restored = CompositorContent::new_bound(handle.desired_definitions().to_vec(),
            handle.target().clone(), Arc::new(std::sync::atomic::AtomicU32::new(30))).unwrap();
        assert!(neuron::pattern::same_scene_contents(&restored.handle().accepted_definitions(), &scene));
    }

    /// The one blend mapping both paint lanes share (Chroma games + OpenRGB tools).
    #[test]
    fn blend_from_mode_str_maps_every_mode() {
        assert_eq!(blend_from_mode_str("replace"), BlendMode::Over);
        assert_eq!(blend_from_mode_str("boost"), BlendMode::Add);
        assert_eq!(blend_from_mode_str("tint"), BlendMode::Multiply);
        assert_eq!(blend_from_mode_str("merge"), BlendMode::Screen);
        // unknown ⇒ the merge default, never a panic
        assert_eq!(blend_from_mode_str("garbage"), BlendMode::Screen);
        assert_eq!(blend_from_mode_str(""), BlendMode::Screen);
    }

    /// A game's own claim winning anywhere means it's not covered, regardless of what else is
    /// going on elsewhere on its other (untouched) surfaces.
    #[test]
    fn covered_by_decision_none_when_shm_wins_anywhere() {
        let (shm, base, other) = (SourceId(1), SourceId(0), SourceId(2));
        let tops = vec![(shm, None), (other, Some("Aurora".into()))];
        assert_eq!(covered_by_decision(&tops, shm, base), None);
    }

    /// The game wins nowhere and a named foreign owner tops one of its surfaces: covered, by name.
    #[test]
    fn covered_by_decision_names_the_foreign_winner() {
        let (shm, base, other) = (SourceId(1), SourceId(0), SourceId(2));
        let tops = vec![(other, Some("OpenRGB Tool".into()))];
        assert_eq!(covered_by_decision(&tops, shm, base), Some("OpenRGB Tool".into()));
    }

    /// An unlabeled foreign winner still reads as coverage — falls back to "another app" rather
    /// than surfacing nothing.
    #[test]
    fn covered_by_decision_falls_back_to_another_app() {
        let (shm, base, other) = (SourceId(1), SourceId(0), SourceId(2));
        let tops = vec![(other, None), (other, Some(String::new()))];
        assert_eq!(covered_by_decision(&tops, shm, base), Some("another app".into()));
    }

    /// The app's OWN base winning (the "my lighting always wins" OVERRIDE pin) is the suppressed
    /// case, not coverage — "underneath another app" must never describe the user's own lighting.
    #[test]
    fn covered_by_decision_ignores_the_apps_own_base() {
        let (shm, base) = (SourceId(1), SourceId(0));
        let tops = vec![(base, None), (base, None)];
        assert_eq!(covered_by_decision(&tops, shm, base), None);
    }

    /// No claims at all (nobody tops any surface) ⇒ nobody to blame, not covered.
    #[test]
    fn covered_by_decision_none_when_nothing_claims_anything() {
        let (shm, base) = (SourceId(1), SourceId(0));
        assert_eq!(covered_by_decision(&[], shm, base), None);
    }

    /// The activation edges that matter: a fresh connect, and a different game taking over.
    #[test]
    fn shm_game_activated_on_connect_and_on_game_change() {
        assert!(shm_game_activated(None, Some(42)));
        assert!(shm_game_activated(Some(42), Some(99)));
    }

    /// The edges that must NOT re-claim: no change, and — critically — the game leaving (its
    /// layer must keep running its existing fade-out, not restart via a fresh claim).
    #[test]
    fn shm_game_activated_not_on_steady_state_or_exit() {
        assert!(!shm_game_activated(Some(42), Some(42)));
        assert!(!shm_game_activated(Some(42), None));
        assert!(!shm_game_activated(None, None));
    }

    #[test]
    fn fade_cue_outranks_override_and_fades_out() {
        use neuron_host::arbiter::LiveContent;
        const { assert!(band::CUE > band::OVERRIDE) };
        let t0 = Instant::now();
        let dur = Duration::from_secs(1);
        let mut cue = FadeCue::new(neuron_host::arbiter::Rgb(10, 20, 30), 2, t0, dur);
        let px = cue.render(t0 + Duration::from_millis(400));
        assert_eq!(px.len(), 2);
        assert!((cue.alpha() - 1.0).abs() < 1e-4, "holds opaque during initial window");
        cue.render(t0 + Duration::from_millis(775));
        assert!(cue.alpha() > 0.3 && cue.alpha() < 0.7, "fades smoothly after hold: {}", cue.alpha());
        cue.render(t0 + Duration::from_secs(1));
        assert!(cue.alpha().abs() < 1e-4, "reaches zero at duration end");
    }

    #[test]
    fn board_owner_ignores_cue_band_claims_under_base_owner() {
        use neuron_host::shell::Claim;
        let (base, game) = (SourceId(1), SourceId(2));
        let claims = vec![
            Claim { owner: base, priority: band::CUE, label: None },
            Claim { owner: game, priority: band::SESSION, label: Some("Overwatch".into()) },
            Claim { owner: base, priority: band::BASE, label: None },
        ];
        assert_eq!(
            board_owner_from_claims(&claims, base),
            BoardOwner::Painting("Overwatch".into())
        );

        let suppressed = vec![
            Claim { owner: base, priority: band::CUE, label: None },
            Claim { owner: base, priority: band::OVERRIDE, label: None },
            Claim { owner: game, priority: band::SESSION, label: Some("Aurora".into()) },
        ];
        assert_eq!(
            board_owner_from_claims(&suppressed, base),
            BoardOwner::Suppressed("Aurora".into())
        );
    }

    #[test]
    fn flash_dpi_cue_skips_unlit_surfaces_and_isolates_per_surface_cues() {
        use neuron_host::api::{SurfaceInfo, SurfaceKind};
        use neuron_host::arbiter::Rgb as ArbRgb;
        use neuron_host::shell::Host;

        let host = Host::spawn().expect("host spawns");
        let mut h = host.handle();
        let now = Instant::now();
        h.declare(SurfaceInfo::grid("mouse-a", "Mouse A", SurfaceKind::Mouse, 1, 2));
        h.declare(SurfaceInfo::grid("mouse-b", "Mouse B", SurfaceKind::Mouse, 1, 2));
        h.declare(SurfaceInfo::grid("unlit-c", "Unlit C", SurfaceKind::Mouse, 1, 2));

        let base_owner = h.next_source();
        let mut cue_layers = HashMap::new();
        // Neither surface has an active base claim yet → cue must not claim unlit boards.
        assert!(!flash_dpi_cue_on(
            &mut h,
            base_owner,
            &mut cue_layers,
            &["unlit-c".into()],
            (255, 0, 0),
            Duration::from_millis(500),
            |_| {},
        ));
        assert!(h.claims("unlit-c", now).is_empty());

        let _ = h.claim(
            "mouse-a",
            base_owner,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(ArbRgb(1, 2, 3)),
            now,
        );
        let _ = h.claim(
            "mouse-b",
            base_owner,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(ArbRgb(4, 5, 6)),
            now,
        );

        assert!(flash_dpi_cue_on(
            &mut h,
            base_owner,
            &mut cue_layers,
            &["mouse-a".into()],
            (255, 10, 20),
            Duration::from_millis(500),
            |_| {},
        ));
        assert!(flash_dpi_cue_on(
            &mut h,
            base_owner,
            &mut cue_layers,
            &["mouse-b".into()],
            (10, 255, 20),
            Duration::from_millis(500),
            |_| {},
        ));
        assert_eq!(cue_layers.len(), 2, "flashing mouse-b keeps mouse-a cue alive");
        assert!(h.claims("mouse-a", now).iter().any(|c| c.priority == band::CUE));
        assert!(h.claims("mouse-b", now).iter().any(|c| c.priority == band::CUE));

        // Flashing an unlit surface after lit ones still returns false for that call.
        assert!(!flash_dpi_cue_on(
            &mut h,
            base_owner,
            &mut cue_layers,
            &["unlit-c".into()],
            (255, 0, 0),
            Duration::from_millis(500),
            |_| {},
        ));
        assert_eq!(cue_layers.len(), 2);
    }

    #[test]
    fn mapped_remote_content_projects_sparse_matrix_and_aux_mean_fill() {
        use neuron_host::api::{Grid, SurfaceInfo, SurfaceKind};
        use neuron_host::arbiter::{LiveContent, Rgb as ArbRgb};

        let target = neuron::pattern::SurfaceIdentity {
            pid: 0,
            unit: "openrgb-remote:0:sparse".into(),
            plane: "openrgb-remote:0:sparse".into(),
            dimensions: (2, 2),
        };
        // Static solid cyan so every matrix cell produces predictable RGB (10, 200, 150).
        let scene = vec![LayerDef {
            spectrum: neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(10, 200, 150)),
            ..Default::default()
        }];
        let live = CompositorContent::new_bound(
            scene,
            target,
            Arc::new(std::sync::atomic::AtomicU32::new(30)),
        )
        .unwrap();
        let info = SurfaceInfo {
            key: "openrgb-remote:0:sparse".into(),
            name: "Sparse Strip+Grid".into(),
            kind: SurfaceKind::Keyboard,
            leds: 4, // 3 mapped cells (0,1,2) + 1 auxiliary unmapped LED (index 3)
            grid: Some(Grid { rows: 2, cols: 2 }),
            matrix_map: Some(vec![Some(2), None, Some(0), Some(1)]),
        };
        let mut mapped = MappedRemoteContent { live, info };
        let out = mapped.render(Instant::now());
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], Some(ArbRgb(10, 200, 150)));
        assert_eq!(out[1], Some(ArbRgb(10, 200, 150)));
        assert_eq!(out[2], Some(ArbRgb(10, 200, 150)));
        assert_eq!(
            out[3],
            Some(ArbRgb(10, 200, 150)),
            "unmapped auxiliary LED receives scene mean fill"
        );
    }

    #[test]
    fn remote_scene_isolation_keeps_explicit_and_selected_scenes_across_local_mirror() {
        use neuron_host::api::{SurfaceInfo, SurfaceKind};
        use neuron_host::arbiter::Rgb as ArbRgb;
        use neuron_host::paint::PaintPolicy;
        use neuron_host::shell::Host;

        let host = Host::spawn().expect("host spawns");
        let mut h = host.handle();
        let remote_key = format!("{REMOTE_SURFACE_PREFIX}0:lamp");
        h.declare(SurfaceInfo::grid(
            &remote_key,
            "Remote Lamp",
            SurfaceKind::Generic,
            1,
            2,
        ));
        let base_owner = h.next_source();
        let bridge = neuron_host::bridge::attach(
            &neuron::registry::Registry { devices: Vec::new() },
            &h,
            30,
        )
        .expect("empty bridge");
        let host_events = HostEventsListener {
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            thread: None,
        };
        let mut s = HostState {
            handle: h,
            bridge,
            base_owner,
            base: HashMap::new(),
            last_base_scene: None,
            explicit_remote_scene: false,
            cue_layers: HashMap::new(),
            chroma_policy: PaintPolicy::opaque(),
            openrgb_policy: PaintPolicy::opaque(),
            chroma_http_error: None,
            chroma_native_error: None,
            chroma_native_retry_at: Instant::now(),
            _host_events: host_events,
            orgb: None,
            orgb_client: None,
            orgb_self_slot: SelfAddrSlot::new(),
            chroma: None,
            chroma_shm: None,
            obs: None,
            obs_follow: None,
            _lock: HostLock::acquire_at("127.0.0.1:0").expect("lock"),
            _host: host,
        };

        let scene_a = vec![LayerDef {
            spectrum: neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(200, 10, 10)),
            ..Default::default()
        }];
        let scene_b = vec![LayerDef {
            spectrum: neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(10, 10, 220)),
            ..Default::default()
        }];
        let scene_c = vec![LayerDef {
            spectrum: neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(10, 210, 10)),
            ..Default::default()
        }];

        // 1. Selected local board mirrors to remotes when no explicit remote scene is active.
        let _ = set_lighting_board_state(
            &mut s,
            0x0221,
            "kbd",
            scene_a.clone(),
            30,
            neuron::pattern::TransitionHint::Edit,
            true,
        );
        assert!(!s.explicit_remote_scene);
        assert_eq!(
            s.handle.resolve(&remote_key, Instant::now()).unwrap(),
            vec![Some(ArbRgb(200, 10, 10)), Some(ArbRgb(200, 10, 10))]
        );

        // 2. Secondary local board restore (`mirror_remotes = false`) must not clobber selected remote scene.
        let _ = set_lighting_board_state(
            &mut s,
            0x00A7,
            "mouse",
            scene_b,
            30,
            neuron::pattern::TransitionHint::Switch,
            false,
        );
        assert!(neuron::pattern::same_scene_contents(
            &s.base[&remote_key].content.handle().desired_definitions(),
            &scene_a,
        ));
        assert_eq!(
            s.handle.resolve(&remote_key, Instant::now()).unwrap(),
            vec![Some(ArbRgb(200, 10, 10)), Some(ArbRgb(200, 10, 10))]
        );

        // 3. Explicit remote scene (`pid = 0, unit = ""`) sets explicit_remote_scene and resists local mirror.
        assert_eq!(
            set_lighting_board_state(
                &mut s,
                0,
                "",
                scene_c.clone(),
                24,
                neuron::pattern::TransitionHint::Edit,
                true,
            ),
            LightingRoute::Hosted
        );
        assert!(s.explicit_remote_scene);
        let _ = set_lighting_board_state(
            &mut s,
            0x0221,
            "kbd",
            scene_a,
            30,
            neuron::pattern::TransitionHint::Edit,
            true,
        );
        assert!(
            neuron::pattern::same_scene_contents(
                &s.base[&remote_key].content.handle().desired_definitions(),
                &scene_c,
            ),
            "explicit remote scene must survive subsequent local board mirror updates"
        );
    }

    #[test]
    fn wyvrn_haptic_plan_separates_headset_wideband_controller_wideband_and_erm() {
        let wb = vec![
            r"\\?\hid#vid_1532&pid_0568#kraken".to_string(),
            r"\\?\hid#vid_057e&pid_2009#switch".to_string(),
        ];
        let pads = vec![
            r"\\?\hid#vid_057e&pid_2009#switch".to_string(),
            r"\\?\hid#vid_24c6&pid_543a#powera".to_string(),
        ];
        let plan = plan_wyvrn_haptics(&wb, &pads);
        assert_eq!(plan.head_wb, vec![r"\\?\hid#vid_1532&pid_0568#kraken"]);
        assert_eq!(plan.body_wb, vec![r"\\?\hid#vid_057e&pid_2009#switch"]);
        assert_eq!(plan.erm_pads, vec![r"\\?\hid#vid_24c6&pid_543a#powera"]);
    }

    #[test]
    fn wyvrn_haptic_mailbox_coalesces_frames_and_prioritizes_stop_all() {
        let mb = WyvrnHapticMailbox::default();
        let f1 = WyvrnHapticFrame {
            head: neuron_host::adapters::wyvrn_haps::HapticFrame::default(),
            body: neuron_host::adapters::wyvrn_haps::HapticFrame::default(),
            now_secs: 1.0,
            writes_paused: false,
        };
        let f2 = WyvrnHapticFrame { now_secs: 2.0, ..f1 };
        mb.push_frame(f1);
        mb.push_frame(f2);
        let (got, stop, refresh, shutdown) = mb.take_pending();
        assert_eq!(got.map(|f| f.now_secs), Some(2.0));
        assert!(!stop && !refresh && !shutdown);

        mb.push_frame(f1);
        mb.request_stop();
        let (got, stop, _, shutdown) = mb.take_pending();
        assert!(got.is_none());
        assert!(stop && !shutdown);

        mb.request_refresh();
        mb.request_shutdown();
        let (got, stop, refresh, shutdown) = mb.take_pending();
        assert!(got.is_none() && stop && refresh && shutdown);
    }

    #[cfg(windows)]
    #[test]
    fn authenticode_rejects_unsigned_file() {
        let tmp = std::env::temp_dir().join(format!("neuron-unsigned-rz-{}.dll", std::process::id()));
        std::fs::write(&tmp, b"not a signed dll").unwrap();
        let res = verify_razer_authenticode(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert!(res.is_err(), "unsigned file must fail Authenticode verification");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "reads host System32\\RzChromatic64.dll"]
    fn live_system32_rzchromatic_probe() {
        let path = system_rzchromatic_path().expect("System32\\RzChromatic64.dll path");
        let pe = neuron_host::adapters::wyvrn::probe_rzchromatic_file(&path);
        let sig = verify_razer_authenticode(&path);
        let ui = probe_system_rzchromatic();
        eprintln!("path={path:?}\npe={pe:?}\nsig={sig:?}\nui={ui:?}");
        assert!(path.is_file(), "expected System32\\RzChromatic64.dll on this test machine");
    }

    /// Neuron on Caffeine responsiveness invariant: even when both `SHM_LIFECYCLE` and `HOST` are
    /// held locked across a slow teardown/bring-up, UI-thread queries (`active`, `status_cached`)
    /// and coalesced requests (`request_heartbeat`, `request_apply_protocol_prefs`,
    /// `request_status_refresh`) must return immediately without blocking.
    #[test]
    fn ui_host_queries_and_requests_never_block_under_mutex_contention() {
        let _shm = SHM_LIFECYCLE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _host = guard();

        let start = Instant::now();
        for _ in 0..50 {
            let _ = active();
            let _ = status_cached();
            request_heartbeat();
            request_apply_protocol_prefs(None);
            request_reconnect_openrgb_client(None);
            request_reconnect_obs(None);
            request_status_refresh(Some(Box::new(|_| {})));
        }
        let queued_cbs = host_ops()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status_callbacks
            .len();
        assert!(
            queued_cbs <= MAX_QUEUED_STATUS_CALLBACKS,
            "status_callbacks grew unboundedly: {queued_cbs}"
        );
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "50x UI host calls under full HOST+SHM_LIFECYCLE contention took {elapsed:?} — blocked!"
        );
    }

    #[test]
    fn host_lock_free_read_contention_stress() {
        use std::sync::Barrier;

        let barrier = Arc::new(Barrier::new(6));
        let stop = Arc::new(AtomicBool::new(false));
        let max_reader_ns = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let mut handles = Vec::new();
        // 4 UI-style reader threads hammering lock-free host queries.
        for _ in 0..4 {
            let b = Arc::clone(&barrier);
            let s = Arc::clone(&stop);
            let m = Arc::clone(&max_reader_ns);
            handles.push(std::thread::spawn(move || {
                b.wait();
                while !s.load(Ordering::Acquire) {
                    let t0 = Instant::now();
                    let _ = status_cached();
                    let _ = wyvrn_ready();
                    let _ = active();
                    let _ = REMOTE_SURFACES_PRESENT.load(Ordering::Acquire);
                    let ns = t0.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
                    m.fetch_max(ns, Ordering::Relaxed);
                }
            }));
        }

        // 2 writer threads holding SHM_LIFECYCLE for 60ms and flipping cached status / atomics.
        for writer_id in 0..2u64 {
            let b = Arc::clone(&barrier);
            let s = Arc::clone(&stop);
            handles.push(std::thread::spawn(move || {
                b.wait();
                for iter in 0..4u64 {
                    if s.load(Ordering::Acquire) {
                        break;
                    }
                    let _shm = SHM_LIFECYCLE
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let mut st = Status::default();
                    st.active = (iter + writer_id) % 2 == 0;
                    cache_status(&st);
                    std::thread::sleep(Duration::from_millis(30));
                }
            }));
        }

        std::thread::sleep(Duration::from_millis(260));
        stop.store(true, Ordering::Release);

        for (i, h) in handles.into_iter().enumerate() {
            assert!(
                neuron_host::worker::join_bounded(h, Duration::from_secs(3), "host-stress").is_some(),
                "stress thread {i} deadlocked"
            );
        }

        let worst = Duration::from_nanos(max_reader_ns.load(Ordering::Relaxed));
        assert!(
            worst < Duration::from_millis(50),
            "lock-free host readers stalled for {worst:?} while SHM_LIFECYCLE was held"
        );
    }

}
