// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The socket pump — deliberately dumb I/O at the very edge.
//!
//! All protocol intelligence lives in the pure adapter codecs; this module
//! only moves bytes between sockets and [`OrgbConn::feed`]. That split is the
//! whole testing strategy: everything interesting was already proven without
//! a socket, so the pump can be boring — accept, read, feed, write, and on
//! ANY exit call `disconnected()` so the connection's paint footprint releases
//! (the `OpenRGB` equivalent of a heartbeat lapse; teardown stays the default
//! path even when a client is kill -9'd).
//!
//! Binding is loopback-only by design (local-first: the network surface of
//! the host is the machine's own processes unless the user explicitly asks
//! for LAN exposure). A failed bind on the well-known port is a FEATURE — it
//! means another neuron host already owns this machine, and the caller should
//! become its client instead, preserving a single host instance per machine.

use std::collections::{BTreeMap, HashMap};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TrySendError};

use crate::adapters::chroma::{ChromaServer, HttpRequest, HttpResponse};
use crate::adapters::obs::{ObsClient, ObsEvent};
use crate::adapters::openrgb::{
    decode_header, encode_client_name, encode_controller_count, encode_controller_data,
    encode_direct_mode_update, encode_protocol_version, encode_set_custom_mode,
    encode_update_leds, encode_update_mode, ids as orgb_ids, parse_controller, OrgbConn,
    RemoteController, RemoteMode, MODE_FLAG_HAS_PER_LED_COLOR,
};
use crate::api::HostApi;
use crate::arbiter::Rgb;
use crate::bus::Value;
use crate::paint::PaintPolicy;
use crate::shell::HostHandle;
use crate::writer::{FrameSink, Writer};
use crate::ws::{WsIn, WsStream};

/// `OpenRGB`'s well-known SDK port.
pub const OPENRGB_ADDR: &str = "127.0.0.1:6742";

/// obs-websocket's default port.
pub const OBS_ADDR: &str = "127.0.0.1:4455";

/// The Chroma SDK's well-known REST port — the one Chroma clients talk to.
pub const CHROMA_ADDR: &str = "127.0.0.1:54235";

/// The host ELECTION port — a loopback listener held (never accepted on) for the process
/// lifetime as the machine-wide "one neuron host" token. Deliberately NOT one of the protocol
/// ports: Chroma/OpenRGB being taken means that ADAPTER has a squatter (often real Synapse) and
/// only that adapter degrades; the election failing means ANOTHER NEURON HOST owns this machine
/// and nothing device-facing may start — the double-writer race the host exists to kill.
pub const HOST_ELECT_ADDR: &str = "127.0.0.1:47615";

/// The held election token. Dropping it releases ownership (process exit does too).
pub struct HostLock {
    _listener: TcpListener,
}

impl HostLock {
    /// Acquire the machine-wide election lock at [`HOST_ELECT_ADDR`]. `None` = another neuron
    /// host already owns this machine (the caller must not attach bridges, spawn writers, or
    /// bind adapters).
    #[must_use]
    pub fn acquire() -> Option<HostLock> {
        HostLock::acquire_at(HOST_ELECT_ADDR)
    }

    /// For tests: acquire on an explicit addr.
    #[must_use]
    pub fn acquire_at(addr: &str) -> Option<HostLock> {
        let listener = TcpListener::bind(addr).ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(HostLock {
            _listener: listener,
        })
    }
}

/// The live `OpenRGB` client roster: connection id → (kernel owner, announced
/// name). Maintained by the pump (insert on accept, name on `SET_CLIENT_NAME`,
/// remove on EVERY exit path — the same discipline as the claim release), so
/// the status card reads who's connected without asking the sockets anything.
type OrgbRoster = Arc<Mutex<HashMap<u64, (crate::arbiter::SourceId, String)>>>;

/// Bound on [`OrgbServer`]'s teardown (see its `Drop`). The blocking `accept()` loop wakes via
/// [`wake_blocking_accept`] (loopback self-connect); connection threads race concurrently toward
/// exit with a 250ms read timeout and 500ms write timeout, with margin for the accept thread to
/// reap them. This bound is NOT additive across connected clients.
const ORGB_SERVER_DROP_DEADLINE: Duration = Duration::from_secs(1);

/// Caps per-socket workers and their buffers when local clients connect without speaking.
const MAX_ADAPTER_CLIENTS: usize = 32;

#[derive(Clone)]
struct ClientSlots(Arc<AtomicUsize>);

impl ClientSlots {
    fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    fn reserve(&self) -> Option<ClientSlot> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_ADAPTER_CLIENTS).then_some(active + 1)
            })
            .ok()
            .map(|_| ClientSlot(self.0.clone()))
    }
}

struct ClientSlot(Arc<AtomicUsize>);

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared bound-address slot populated by [`OrgbServer`] while listening and cleared on Drop,
/// so [`OrgbClientConn`] blocks self-dial accurately across binds and drops.
#[derive(Clone, Default)]
pub struct SelfAddrSlot(Arc<Mutex<Option<SocketAddr>>>);

impl SelfAddrSlot {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, addr: SocketAddr) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(addr);
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[must_use]
    pub fn get(&self) -> Option<SocketAddr> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A running `OpenRGB` TCP server. Dropping it stops the accept loop, joins
/// every connection thread, and thereby releases every client's claims.
pub struct OrgbServer {
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
    addr: SocketAddr,
    roster: OrgbRoster,
    self_slot: Option<SelfAddrSlot>,
}

impl OrgbServer {
    /// Bind and serve with the default `OpenRGB` paint policy ([`PaintPolicy::opaque`]
    /// — show the client's paint as sent). `addr` is usually [`OPENRGB_ADDR`];
    /// tests pass `127.0.0.1:0` for an ephemeral port. A bind failure is returned
    /// as-is — on the well-known port it means "another host instance owns this
    /// machine; connect as a client instead".
    pub fn bind(addr: &str, handle: HostHandle) -> std::io::Result<OrgbServer> {
        OrgbServer::bind_with_policy(addr, handle, PaintPolicy::opaque())
    }

    /// Bind and serve, wiring every connection to a shared [`PaintPolicy`] (the
    /// `OpenRGB` family's blend/strength/fade/scope settings). The app passes the
    /// policy it also drives from the settings page.
    pub fn bind_with_policy(
        addr: &str,
        handle: HostHandle,
        policy: Arc<PaintPolicy>,
    ) -> std::io::Result<OrgbServer> {
        Self::bind_with_policy_and_slot(addr, handle, policy, None)
    }

    /// Bind and serve while keeping `self_slot` synced with the bound address until Drop.
    pub fn bind_with_policy_and_slot(
        addr: &str,
        handle: HostHandle,
        policy: Arc<PaintPolicy>,
        self_slot: Option<SelfAddrSlot>,
    ) -> std::io::Result<OrgbServer> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        if let Some(slot) = &self_slot {
            slot.set(local);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let roster: OrgbRoster = Arc::new(Mutex::new(HashMap::new()));
        let shared = roster.clone();
        let accept = match crate::worker::spawn_named("neuron-orgb-accept", move || {
            accept_loop(listener, handle, stop_flag, shared, policy);
        }) {
            Ok(t) => t,
            Err(e) => {
                if let Some(slot) = &self_slot {
                    slot.clear();
                }
                return Err(e);
            }
        };
        Ok(OrgbServer {
            stop,
            accept: Some(accept),
            addr: local,
            roster,
            self_slot,
        })
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The connected clients (owner + announced name; "" until it names
    /// itself), for the status card.
    pub fn clients(&self) -> Vec<(crate::arbiter::SourceId, String)> {
        self.roster
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
}

/// Unblock a kernel-blocking `TcpListener::accept()` on shutdown by initiating a
/// short loopback self-connect (eliminates 50 ms idle polling sleeps).
fn wake_blocking_accept(addr: SocketAddr) {
    let target = match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::from(([127, 0, 0, 1], v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port()))
        }
        other => other,
    };
    for _ in 0..3 {
        if TcpStream::connect_timeout(&target, Duration::from_millis(100)).is_ok() {
            break;
        }
    }
}

impl Drop for OrgbServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake_blocking_accept(self.addr);
        if let Some(t) = self.accept.take() {
            crate::worker::join_bounded(t, ORGB_SERVER_DROP_DEADLINE, "neuron-orgb-accept");
        }
        if let Some(slot) = &self.self_slot {
            slot.clear();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    handle: HostHandle,
    stop: Arc<AtomicBool>,
    roster: OrgbRoster,
    policy: Arc<PaintPolicy>,
) {
    let mut conns: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut next_conn: u64 = 1;
    let slots = ClientSlots::new();
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if stop.load(Ordering::Acquire) {
                    drop(stream);
                    break;
                }
                let Some(slot) = slots.reserve() else {
                    drop(stream);
                    continue;
                };
                let handle = handle.clone();
                let stop = stop.clone();
                let roster = roster.clone();
                let policy = Arc::clone(&policy);
                let conn_id = next_conn;
                next_conn += 1;
                if let Ok(t) = crate::worker::spawn_named("neuron-orgb-conn", move || {
                    let _slot = slot;
                    serve_conn(stream, handle, stop, roster, conn_id, policy);
                }) {
                    conns.push(t);
                }
                // Opportunistically reap finished connections so a long-lived
                // server doesn't accumulate handles.
                conns.retain(|t| !t.is_finished());
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    for t in conns {
        let _ = t.join();
    }
}

fn serve_conn(
    mut stream: TcpStream,
    mut handle: HostHandle,
    stop: Arc<AtomicBool>,
    roster: OrgbRoster,
    conn_id: u64,
    policy: Arc<PaintPolicy>,
) {
    // Blocking reads with a short timeout so the stop flag is honored within
    // ~100ms without a busy loop. The write side needs its own bound: a client that stops
    // draining its receive buffer (connected but never reading) would otherwise let
    // `write_all` below block this thread forever — the stop flag is never rechecked mid-write.
    // 500ms is generous for any real local client and keeps the connection's worst-case exit
    // inside `ORGB_SERVER_DROP_DEADLINE`.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_nodelay(true);
    let mut conn = OrgbConn::new(&mut handle, policy);
    // On the roster from the first byte (named "" until SET_CLIENT_NAME) — a
    // connected-but-mute client still shows as connected, honestly.
    roster
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(conn_id, (conn.owner(), String::new()));
    // The read/feed loop runs inside catch_unwind: OpenRGB claims are PINNED (socket-scoped, no
    // TTL), so the `disconnected` release below is the ONLY thing standing between a panicking
    // packet handler and a permanently stranded claim — the stuck-lighting bug this crate exists
    // to kill. A panic here must still fall through to the release, exactly like the writer and
    // kernel contain theirs.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut buf = [0u8; 4096];
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break, // orderly EOF
                Ok(n) => {
                    let reply = conn.feed(&buf[..n], &mut handle, Instant::now());
                    // Mirror a just-announced client name into the roster (cheap:
                    // only writes when it actually changed).
                    if !conn.client_name().is_empty() {
                        let mut r = roster.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(slot) = r.get_mut(&conn_id) {
                            if slot.1 != conn.client_name() {
                                slot.1 = conn.client_name().to_string();
                            }
                        }
                    }
                    if !reply.is_empty() && stream.write_all(&reply).is_err() {
                        break;
                    }
                    // Also check hotplug on the ACTIVE path, not just the idle tick below:
                    // a client that streams continuously (an effect at 30+fps) never lets
                    // the read time out, so the idle branch would never fire for it. The
                    // fingerprint guard makes this idempotent — it only writes when the
                    // surface list actually changed — and DEVICE_LIST_UPDATED is an async
                    // push the client already expects at any time.
                    let hotplug = conn.check_hotplug(&mut handle);
                    if !hotplug.is_empty() && stream.write_all(&hotplug).is_err() {
                        break;
                    }
                }
                // Windows surfaces read timeouts as TimedOut, Unix as WouldBlock.
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    // Idle tick (~10Hz): recover this connection's paint if a
                    // kernel rebirth swept its claims. A silent client never
                    // sends fresh traffic, so this is the only path back for it.
                    conn.reassert(&mut handle, Instant::now());
                    // Same tick: push DEVICE_LIST_UPDATED if the surface list
                    // changed since last time, so a listening client (Home
                    // Assistant, an effect script) re-requests controller data
                    // instead of polling.
                    let hotplug = conn.check_hotplug(&mut handle);
                    if !hotplug.is_empty() && stream.write_all(&hotplug).is_err() {
                        break;
                    }
                }
                Err(_) => break, // reset/abort — same teardown as EOF
            }
        }
    }));
    // EVERY exit path — EOF, reset, stop flag, or a contained panic — releases the client's
    // footprint AND its roster entry. This line is the pump's one real responsibility.
    roster
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&conn_id);
    conn.disconnected(&mut handle);
}

/// A running Chroma REST server: minimal HTTP/1.1 over std TCP, feeding the
/// pure [`ChromaServer`] state machine. Unlike `OpenRGB`, a Chroma "session"
/// is NOT a TCP connection (games may reconnect per request) — lifecycle is
/// the 15s heartbeat lease inside the state machine, so this pump has no
/// disconnect duty at all; it only moves requests and responses.
/// Bound on [`ChromaHttpServer`]'s teardown — same reasoning as [`ORGB_SERVER_DROP_DEADLINE`]
/// (nonblocking accept polled ≤50ms, connections bounded by a 100ms read timeout plus a 500ms
/// write timeout).
const CHROMA_SERVER_DROP_DEADLINE: Duration = Duration::from_secs(1);
/// How long a Chroma connection may sit between requests before its slot is given back. Clients
/// reconnect on a closed keep-alive socket; the 15 s session lease is unaffected.
const CHROMA_KEEPALIVE_IDLE: Duration = Duration::from_mins(1);
/// How long half a request may wait for the rest of it.
const CHROMA_PARTIAL_IDLE: Duration = Duration::from_secs(10);

pub struct ChromaHttpServer {
    stop: Arc<AtomicBool>,
    accept: Option<thread::JoinHandle<()>>,
    addr: SocketAddr,
    /// The shared state machine — kept so [`sessions`](Self::sessions) can read
    /// the live session roster for the status card.
    server: Arc<Mutex<ChromaServer>>,
}

impl ChromaHttpServer {
    pub fn bind(addr: &str, handle: HostHandle) -> std::io::Result<ChromaHttpServer> {
        ChromaHttpServer::bind_with_policy(addr, handle, PaintPolicy::new())
    }

    pub fn bind_with_policy(
        addr: &str,
        handle: HostHandle,
        policy: Arc<PaintPolicy>,
    ) -> std::io::Result<ChromaHttpServer> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let server = Arc::new(Mutex::new(ChromaServer::with_policy(policy)));
        let shared = server.clone();
        let accept = crate::worker::spawn_named("neuron-chroma-accept", move || {
            chroma_accept_loop(listener, handle, shared, stop_flag);
        })?;
        Ok(ChromaHttpServer {
            stop,
            accept: Some(accept),
            addr: local,
            server,
        })
    }

    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The LIVE Chroma sessions (owner + game title) — TTL-honest (see
    /// [`ChromaServer::sessions`]): a game that stopped heartbeating stops
    /// being reported the moment its lease would lapse.
    pub fn sessions(&self) -> Vec<(crate::arbiter::SourceId, String)> {
        self.server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions(Instant::now())
    }
}

impl Drop for ChromaHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake_blocking_accept(self.addr);
        if let Some(t) = self.accept.take() {
            crate::worker::join_bounded(t, CHROMA_SERVER_DROP_DEADLINE, "neuron-chroma-accept");
        }
    }
}

fn chroma_accept_loop(
    listener: TcpListener,
    handle: HostHandle,
    server: Arc<Mutex<ChromaServer>>,
    stop: Arc<AtomicBool>,
) {
    let mut conns: Vec<thread::JoinHandle<()>> = Vec::new();
    let slots = ClientSlots::new();
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if stop.load(Ordering::Acquire) {
                    drop(stream);
                    break;
                }
                let Some(slot) = slots.reserve() else {
                    drop(stream);
                    continue;
                };
                let handle = handle.clone();
                let server = server.clone();
                let stop = stop.clone();
                if let Ok(t) = crate::worker::spawn_named("neuron-chroma-conn", move || {
                    let _slot = slot;
                    serve_chroma_conn(stream, handle, server, stop);
                }) {
                    conns.push(t);
                }
                conns.retain(|t| !t.is_finished());
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    let drain_budget = CHROMA_SERVER_DROP_DEADLINE.saturating_sub(Duration::from_millis(150));
    let deadline = Instant::now() + drain_budget;
    let total = conns.len();
    for (idx, t) in conns.into_iter().enumerate() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            eprintln!(
                "neuron-host: chroma shutdown budget elapsed; detaching {} remaining connection(s)",
                total - idx
            );
            break;
        }
        crate::worker::join_bounded(t, rem, "neuron-chroma-conn");
    }
}

fn serve_chroma_conn(
    mut stream: TcpStream,
    mut handle: HostHandle,
    server: Arc<Mutex<ChromaServer>>,
    stop: Arc<AtomicBool>,
) {
    // Same read/write bounding as the OpenRGB pump (see `serve_conn`): the read timeout keeps
    // the stop flag honored between requests, and the write timeout keeps `write_http_response`
    // below from blocking forever on a client that stopped draining its receive buffer.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_nodelay(true);
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut idle_since = Instant::now();
    let mut partial_since = None;
    // Keep-alive loop: serve requests until EOF/error/stop/idle. Session lifecycle
    // is the lease, not this socket.
    'conn: loop {
        // Read until a full header block is buffered.
        let (req, consumed) = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let now = Instant::now();
            if chroma_request_expired(idle_since, partial_since, now) {
                return;
            }
            match parse_http_request(&buf) {
                Ok(Some(parsed)) => break parsed,
                Ok(None) => {}
                Err(status) => {
                    let resp = HttpResponse { status, body: format!("{{\"result\":{status}}}") };
                    let _ = write_http_response(&mut stream, &resp);
                    return;
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return, // EOF between requests: normal
                Ok(n) => {
                    const MAX_TOTAL_BUF: usize = 2 * ((16 << 10) + (1 << 20));
                    if buf.len().saturating_add(n) > MAX_TOTAL_BUF {
                        let resp = HttpResponse { status: 413, body: r#"{"result":413}"#.to_string() };
                        let _ = write_http_response(&mut stream, &resp);
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    partial_since.get_or_insert_with(Instant::now);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        };
        buf.drain(..consumed);
        shrink_idle_buf(&mut buf);

        let resp = {
            let mut srv = server.lock().unwrap_or_else(PoisonError::into_inner);
            srv.handle(&req, &mut handle, Instant::now())
        };
        // Discovery breadcrumb: anything that didn't succeed is worth seeing
        // while we learn what real game clients actually send (unknown paths,
        // shapes we refused). Steady-state success stays quiet.
        if resp.status != 200 {
            handle.publish(
                "host.chroma.http",
                Value::Text(format!("{} {} -> {}", req.method, req.path, resp.status)),
            );
        }
        if write_http_response(&mut stream, &resp).is_err() || should_close_http(resp.status) {
            break 'conn;
        }
        idle_since = Instant::now();
        partial_since = (!buf.is_empty()).then_some(idle_since);
    }
}

fn chroma_request_expired(idle_since: Instant, partial_since: Option<Instant>, now: Instant) -> bool {
    match partial_since {
        Some(started) => now.saturating_duration_since(started) >= CHROMA_PARTIAL_IDLE,
        None => now.saturating_duration_since(idle_since) >= CHROMA_KEEPALIVE_IDLE,
    }
}

/// Parse one HTTP/1.1 request from the front of `buf`. Returns the request and how many bytes it
/// consumed, `Ok(None)` while incomplete, or `Err` for a head that can never become a request
/// or the HTTP status for rejected syntax, framing, or browser-origin headers.
fn parse_http_request(buf: &[u8]) -> Result<Option<(HttpRequest, usize)>, u16> {
    const BAD_REQUEST: u16 = 400;
    const MAX_HEADER: usize = 16 * 1024;
    let Some(header_end) = buf[..buf.len().min(MAX_HEADER)].windows(4)
        .position(|w| w == b"\r\n\r\n").map(|i| i + 4) else {
        return if buf.len() >= MAX_HEADER { Err(431) } else { Ok(None) };
    };
    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| BAD_REQUEST)?;
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().ok_or(BAD_REQUEST)?.split_whitespace();
    let method = request_line.next().ok_or(BAD_REQUEST)?.to_uppercase();
    // Strip any query string; the Chroma routes are path-only.
    let path = request_line.next().ok_or(BAD_REQUEST)?.split('?').next().unwrap_or("").to_string();
    let mut content_length = None;
    let mut host = None;
    let mut content_type = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if content_length.is_some() {
                    return Err(BAD_REQUEST);
                }
                content_length = Some(value.trim().parse::<usize>().map_err(|_| BAD_REQUEST)?);
            } else if name.eq_ignore_ascii_case("host") {
                if host.is_some() {
                    return Err(BAD_REQUEST);
                }
                host = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("origin") || name.eq_ignore_ascii_case("sec-fetch-site") {
                return Err(403);
            } else if name.eq_ignore_ascii_case("content-type") {
                if content_type.replace(value.trim()).is_some() {
                    return Err(BAD_REQUEST);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") && !value.trim().eq_ignore_ascii_case("identity") {
                return Err(BAD_REQUEST);
            }
        }
    }
    // A DNS-rebound browser still sends the foreign name as Host.
    if !host_is_loopback(host.as_deref()) {
        return Err(403);
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > (1 << 20) {
        return Err(413);
    }
    // Empty-body PUTs (e.g. Chroma /heartbeat from clients that default Content-Type) stay allowed.
    if content_length > 0
        && matches!(method.as_str(), "POST" | "PUT")
        && content_type.is_some_and(|value| {
            !value.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json")
        })
    {
        return Err(415);
    }
    let total = header_end + content_length;
    if buf.len() < total {
        return Ok(None);
    }
    let body = buf[header_end..total].to_vec();
    Ok(Some((HttpRequest { method, path, body, host }, total)))
}

/// A `Host` naming this machine's loopback, with or without a port. A request without one (an
/// HTTP/1.0 client) is not from a browser, which always sends it. `chromasdk.io` is the name
/// Razer's web SDK uses for the local server; its owner points it at 127.0.0.1.
fn host_is_loopback(host: Option<&str>) -> bool {
    let Some(host) = host else { return true };
    let name = if let Some(rest) = host.strip_prefix('[') {
        let Some((inner, tail)) = rest.split_once(']') else {
            return false;
        };
        if !tail.is_empty()
            && !tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        inner
    } else if let Some((name, port)) = host.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
            return false;
        }
        name
    } else {
        host
    };
    if name == "127.0.0.1" || name == "::1" {
        return true;
    }
    let dns_name = name.strip_suffix('.').unwrap_or(name);
    dns_name.eq_ignore_ascii_case("localhost") || dns_name.eq_ignore_ascii_case("chromasdk.io")
}

fn should_close_http(status: u16) -> bool {
    matches!(status, 400 | 403 | 413 | 415 | 431)
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let reason = match resp.status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let conn = if should_close_http(resp.status) {
        "close"
    } else {
        "keep-alive"
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        resp.status,
        reason,
        resp.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(resp.body.as_bytes())
}

// ── OBS integration (obs-websocket client) ────────────────────────────────
// Unlike the servers above, this connects OUT to OBS. It's the honest
// replacement for the fake-keystroke scene-switch hack: real requests that
// work minimized, plus OBS's own events on the bus. The connection is a
// single owning thread — poll (idle-timeout on the first byte) interleaved
// with draining the outbound command queue — so reads and writes never race.

/// A control command for the OBS connection. Fire-and-forget; queued while
/// disconnected and (harmlessly) dropped if OBS never comes back.
#[derive(Clone, Debug)]
pub enum ObsCmd {
    SetScene(String),
    StartStream,
    StopStream,
    ToggleStream,
    StartRecord,
    StopRecord,
    ToggleRecord,
    /// Toggle mute on a named input (e.g. "Mic/Aux").
    ToggleMute(String),
    /// An arbitrary request — `request_type` + a JSON object literal — so a
    /// power user can reach anything obs-websocket exposes without new code.
    Raw {
        request_type: String,
        data: String,
    },
    /// Re-announce everything: republish the retained `obs.connected` and
    /// re-issue the status-resync trio (the same one Identified sends), so the
    /// responses re-populate the bus. Sent by the app's OBS follower when the
    /// host kernel is REBORN underneath a still-connected websocket — the new
    /// bus starts empty, and without this the mirror/tally/hooks would serve
    /// the pre-crash state until OBS happened to change something. Truth is
    /// re-announced by OBS itself, never assumed from memory.
    Resync,
}

/// Bound on [`ObsConnection`]'s teardown. `WsStream::connect`'s handshake and every frame send
/// now carry a 750ms read/write timeout each (see `ws.rs`), and `sleep_interruptible`'s backoff
/// already rechecks `stop` every 100ms — so most of `obs_run`/`obs_session` is bounded well under
/// a second. The one residual gap: `WsStream::poll` intentionally reads the REST of an
/// already-started frame with no timeout (documented in `ws.rs`, so a slow network can't split a
/// frame across an idle timeout) — a peer that starts a frame and then goes silent mid-frame
/// would still stall this thread past 750ms. That pathological case is exactly what the
/// `join_bounded` backstop exists for, hence the generous margin here rather than trying to prove
/// a tighter bound.
const OBS_CONNECTION_DROP_DEADLINE: Duration = Duration::from_millis(1500);

/// A running OBS connection: a background thread that connects (with backoff),
/// authenticates, publishes events to the bus, and services commands. Dropping
/// it stops the thread. Cloneable [`ObsControl`] is how callers send commands.
pub struct ObsConnection {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    control: ObsControl,
    /// True once the websocket has authenticated (Identified), false whenever
    /// the session drops. Lets the GUI show "connected to OBS" vs "connecting"
    /// instead of a perpetual "reaching". Same truth as the `obs.connected`
    /// bus signal, in a form the status card can poll without subscribing.
    connected: Arc<AtomicBool>,
    /// A handle kept solely so Drop can publish the retained `obs.connected =
    /// false`: teardown-by-construction, so every path that drops the
    /// connection (toggle off, master off, reconnect) corrects the bus's
    /// retained truth, not just the reconnect loop. Requires the kernel to
    /// outlive this drop; the app orders its `HostState` fields so the OBS
    /// connection drops before the kernel.
    host: HostHandle,
}

/// Cloneable command sender for the OBS connection.
#[derive(Clone)]
pub struct ObsControl {
    tx: Sender<ObsCmd>,
}

impl ObsControl {
    /// Queue a command. Never blocks; a dead connection just drops it.
    pub fn send(&self, cmd: ObsCmd) {
        let _ = self.tx.send(cmd);
    }
}

impl ObsConnection {
    /// Start connecting to OBS at `addr` (usually [`OBS_ADDR`]) with the given
    /// obs-websocket password (empty = no auth). Returns immediately; the
    /// connection establishes in the background and re-establishes if OBS
    /// restarts. Publishes `obs.connected` (bool) plus per-event signals.
    pub fn start(addr: &str, password: &str, host: HostHandle) -> std::io::Result<ObsConnection> {
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let connected = Arc::new(AtomicBool::new(false));
        let conn_flag = connected.clone();
        let addr = addr.to_string();
        let password = password.to_string();
        let mut thread_host = host.clone();
        let thread = crate::worker::spawn_named("neuron-obs", move || {
            obs_run(
                &addr,
                &password,
                &rx,
                &mut thread_host,
                &stop_flag,
                &conn_flag,
            );
        })?;
        Ok(ObsConnection {
            stop,
            thread: Some(thread),
            control: ObsControl { tx },
            connected,
            host,
        })
    }

    #[must_use]
    pub fn control(&self) -> ObsControl {
        self.control.clone()
    }

    /// Has the websocket authenticated with OBS? (For the GUI's connected-state
    /// readout; a running-but-not-yet-connected connection returns false.)
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

impl Drop for ObsConnection {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            crate::worker::join_bounded(t, OBS_CONNECTION_DROP_DEADLINE, "neuron-obs");
        }
        self.connected.store(false, Ordering::Relaxed);
        // Correct the retained truth: whatever we last said, we're down now.
        // Idempotent with the reconnect loop's own publish; the point is that a
        // teardown ALWAYS lands it, even from a never-connected backoff.
        self.host.publish("obs.connected", Value::Bool(false));
    }
}

#[derive(Debug, Clone, Copy)]
struct ReconnectBackoff {
    current: Duration,
    initial: Duration,
    max: Duration,
    healthy_dwell: Duration,
}

impl ReconnectBackoff {
    const fn new(initial: Duration, max: Duration, healthy_dwell: Duration) -> Self {
        Self { current: initial, initial, max, healthy_dwell }
    }

    fn on_connect_failure(&mut self) -> Duration {
        let wait = self.current;
        self.current = self.current.saturating_mul(2).min(self.max);
        wait
    }

    /// Record how long a connected session lasted. Only resets backoff if the session stayed up
    /// for at least `healthy_dwell`, preventing tight reconnect storms on immediate auth/protocol
    /// rejection. Returns `Some(wait)` when a short-lived drop should pause before reconnecting.
    fn on_session_end(&mut self, session_len: Duration) -> Option<Duration> {
        if session_len >= self.healthy_dwell {
            self.current = self.initial;
            None
        } else {
            Some(self.on_connect_failure())
        }
    }
}

fn obs_run(
    addr: &str,
    password: &str,
    rx: &Receiver<ObsCmd>,
    host: &mut HostHandle,
    stop: &AtomicBool,
    connected: &AtomicBool,
) {
    let mut backoff = ReconnectBackoff::new(
        Duration::from_millis(500),
        Duration::from_secs(10),
        Duration::from_secs(5),
    );
    while !stop.load(Ordering::Acquire) {
        // "127.0.0.1:4455" -> host header "127.0.0.1".
        let host_hdr = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
        if let Ok(ws) = WsStream::connect_interruptible(addr, host_hdr, "/", stop) {
            let started = Instant::now();
            obs_session(ws, password, rx, host, stop, connected);
            connected.store(false, Ordering::Relaxed);
            host.publish("obs.connected", Value::Bool(false));
            if let Some(wait) = backoff.on_session_end(started.elapsed()) {
                sleep_interruptible(wait, stop);
            }
        } else {
            // OBS not running / obs-websocket off: wait and retry, capped.
            // Drain any stale queued commands so they don't pile up.
            while rx.try_recv().is_ok() {}
            let wait = backoff.on_connect_failure();
            sleep_interruptible(wait, stop);
        }
    }
}

fn obs_session(
    mut ws: WsStream,
    password: &str,
    rx: &Receiver<ObsCmd>,
    host: &mut HostHandle,
    stop: &AtomicBool,
    connected: &AtomicBool,
) {
    let mut client = ObsClient::new(password);
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        // Drain outbound commands (only once identified — before that OBS
        // rejects requests; queued commands wait for the next Idle after
        // Identify).
        if client.identified {
            while let Ok(cmd) = rx.try_recv() {
                let frames = match cmd {
                    ObsCmd::SetScene(s) => vec![client.set_scene(&s)],
                    ObsCmd::StartStream => vec![client.request("StartStream", "")],
                    ObsCmd::StopStream => vec![client.request("StopStream", "")],
                    ObsCmd::ToggleStream => vec![client.request("ToggleStream", "")],
                    ObsCmd::StartRecord => vec![client.request("StartRecord", "")],
                    ObsCmd::StopRecord => vec![client.request("StopRecord", "")],
                    ObsCmd::ToggleRecord => vec![client.request("ToggleRecord", "")],
                    ObsCmd::ToggleMute(name) => vec![client.request(
                        "ToggleInputMute",
                        &format!(r#"{{"inputName":{}}}"#, json_str_lit(&name)),
                    )],
                    ObsCmd::Raw { request_type, data } => {
                        vec![client.request(&request_type, &data)]
                    }
                    ObsCmd::Resync => {
                        // The consumer's bus was reborn: restore the retained
                        // connected-truth ourselves (we ARE identified in this
                        // branch), then re-issue the identify-time trio — the
                        // responses flow through `on_response` → the bus, the
                        // same path a live change takes.
                        host.publish("obs.connected", Value::Bool(true));
                        client.resync_requests()
                    }
                };
                for frame in &frames {
                    if ws.send_text(frame).is_err() {
                        return; // socket died — reconnect
                    }
                }
            }
        }
        match ws.poll(Duration::from_millis(100)) {
            Ok(WsIn::Idle) => {}
            Ok(WsIn::Closed) | Err(_) => return,
            Ok(WsIn::Text(t)) => {
                let step = client.on_message(&t);
                for frame in &step.send {
                    if ws.send_text(frame).is_err() {
                        return;
                    }
                }
                if step.identified {
                    connected.store(true, Ordering::Relaxed);
                    host.publish("obs.connected", Value::Bool(true));
                }
                for ev in step.events {
                    publish_obs_event(host, ev);
                }
            }
        }
    }
}

fn publish_obs_event(host: &mut HostHandle, ev: ObsEvent) {
    match ev {
        ObsEvent::Streaming(on) => host.publish("obs.streaming", Value::Bool(on)),
        ObsEvent::Recording(on) => host.publish("obs.recording", Value::Bool(on)),
        ObsEvent::Scene(name) => host.publish("obs.scene", Value::Text(name)),
        ObsEvent::InputMute { name, muted } => {
            host.publish(&format!("obs.mute.{name}"), Value::Bool(muted));
        }
    }
}

/// A JSON string literal for a command argument — full escaping, not just the two ASCII
/// specials. An OBS input/scene name is user-authored text that reaches us verbatim (from the
/// bus, from a macro argument); anything with a raw control character (a stray newline pasted
/// into a scene name, for instance) would otherwise emit invalid JSON and corrupt the frame for
/// every request after it on the same connection.
fn json_str_lit(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

// ── OpenRGB Client Connection ───────────────────────────────────────────────

const ORGB_CLIENT_DROP_DEADLINE: Duration = Duration::from_millis(1500);
const ORGB_CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const ORGB_DNS_TIMEOUT: Duration = Duration::from_secs(2);
const ORGB_MAX_DNS_CANDIDATES: usize = 8;
const ORGB_VER_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const ORGB_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(900);
const ORGB_ENUM_DEADLINE: Duration = Duration::from_secs(5);
const ORGB_MAX_PACKET_LEN: usize = 1 << 20;
const ORGB_RX_BUF_CAP: usize = ORGB_MAX_PACKET_LEN + 64;
const ORGB_MAX_SKIPPED_PACKETS: usize = 256;
const ORGB_MAX_PACKETS_PER_TICK: usize = 64;
const ORGB_MAX_REMOTE_SURFACES: usize = 32;
const ORGB_MAX_REMOTE_LEDS: usize = 16_384;
const ORGB_FRAME_QUEUE_CAP: usize = 64;

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// Loop Avoidance Layer 1: returns `true` when dialing `target` would loop back into
/// Neuron's own listening OpenRGB server.
#[must_use]
pub fn is_blocked_self_target(target: SocketAddr, self_addr: SocketAddr) -> bool {
    if target.port() != self_addr.port() {
        return false;
    }
    let t = normalize_ip(target.ip());
    let s = normalize_ip(self_addr.ip());
    t == s
        || (s.is_unspecified() && t.is_loopback())
        || (t.is_unspecified() && s.is_loopback())
        || (s.is_unspecified() && t.is_unspecified())
}

struct OrgbFrame {
    gen: u64,
    dev_idx: u32,
    colors: Vec<Rgb>,
}

struct OrgbSink {
    gen: u64,
    dev_idx: u32,
    tx: SyncSender<OrgbFrame>,
    last: Option<Vec<Rgb>>,
    owed: bool,
    writes_paused: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl OrgbSink {
    fn new(
        gen: u64,
        dev_idx: u32,
        tx: SyncSender<OrgbFrame>,
        writes_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        OrgbSink { gen, dev_idx, tx, last: None, owed: false, writes_paused }
    }
}

impl FrameSink for OrgbSink {
    fn owes_frame(&self) -> bool {
        self.owed
    }

    fn quiet_sweep_ticks(&self) -> u64 {
        0
    }

    fn write(&mut self, frame: &[Option<Rgb>]) {
        self.owed = true;
        if (self.writes_paused)() {
            // Clear `last` while paused so resuming re-offers the active frame.
            self.last = None;
            return;
        }
        if frame.iter().all(Option::is_none) {
            self.owed = false;
            return;
        }
        if self.last.as_deref().is_some_and(|last| {
            last.len() == frame.len()
                && last
                    .iter()
                    .zip(frame.iter())
                    .all(|(a, b)| *a == b.unwrap_or(Rgb(0, 0, 0)))
        }) {
            self.owed = false;
            return;
        }
        let colors: Vec<Rgb> = frame.iter().map(|c| c.unwrap_or(Rgb(0, 0, 0))).collect();
        match self.tx.try_send(OrgbFrame {
            gen: self.gen,
            dev_idx: self.dev_idx,
            colors: colors.clone(),
        }) {
            Ok(()) => {
                self.last = Some(colors);
                self.owed = false;
            }
            Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Disconnected(_)) => {
                self.owed = false;
            }
        }
    }
}

struct ActiveRemote {
    gen: u64,
    dev_idx: u32,
    name: String,
    leds: usize,
    kind: crate::api::SurfaceKind,
    grid: Option<crate::api::Grid>,
    matrix_map: Option<Vec<Option<usize>>>,
    direct_mode: Option<(i32, Option<RemoteMode>)>,
    prior_mode: Option<(i32, RemoteMode)>,
    prior_colors: Vec<Rgb>,
    mode_switched: bool,
    // Field order guarantees the writer stops BEFORE the surface is undeclared.
    _writer: Writer,
}

/// Persistent OpenRGB SDK client: connects to a remote OpenRGB server, lazily switches its
/// devices to Direct/Custom mode on first paint, declares them as `openrgb-remote:*` surfaces,
/// and streams arbiter frames out via [`UPDATELEDS`](orgb_ids::UPDATELEDS).
pub struct OrgbClientConn {
    addr: String,
    stop: Arc<AtomicBool>,
    session_owner: crate::arbiter::SourceId,
    host: HostHandle,
    active_stream: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<thread::JoinHandle<()>>,
    connected: Arc<AtomicBool>,
    device_count: Arc<AtomicUsize>,
    last_error: Arc<Mutex<String>>,
}

impl OrgbClientConn {
    /// Start connecting to an OpenRGB SDK server at `addr` (e.g. `"127.0.0.1:6742"`).
    /// When `blocked_self_addr` matches a resolved target socket, dialing is refused.
    pub fn start(
        addr: &str,
        blocked_self_addr: Option<SocketAddr>,
        host: HostHandle,
    ) -> std::io::Result<OrgbClientConn> {
        let slot = SelfAddrSlot::new();
        if let Some(a) = blocked_self_addr {
            slot.set(a);
        }
        Self::start_with_options(addr, slot, host, Arc::new(|| false))
    }

    /// Start connecting with a live self-address guard and process-wide write-pause predicate.
    pub fn start_with_options(
        addr: &str,
        self_addr: SelfAddrSlot,
        mut host: HostHandle,
        writes_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> std::io::Result<OrgbClientConn> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let session_owner = host.next_source();
        let host_thread = host.clone();
        let active_stream: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
        let stream_slot = Arc::clone(&active_stream);
        let connected = Arc::new(AtomicBool::new(false));
        let conn_flag = Arc::clone(&connected);
        let device_count = Arc::new(AtomicUsize::new(0));
        let count_flag = Arc::clone(&device_count);
        let last_error = Arc::new(Mutex::new(String::new()));
        let err_flag = Arc::clone(&last_error);
        let addr_owned = addr.to_string();
        let addr_thread = addr_owned.clone();
        let thread = crate::worker::spawn_named("neuron-orgb-client", move || {
            orgb_client_run(
                &addr_thread,
                self_addr,
                host_thread,
                session_owner,
                &stop_flag,
                &stream_slot,
                &conn_flag,
                &count_flag,
                &err_flag,
                &writes_paused,
            );
        })?;
        Ok(OrgbClientConn {
            addr: addr_owned,
            stop,
            session_owner,
            host,
            active_stream,
            thread: Some(thread),
            connected,
            device_count,
            last_error,
        })
    }

    /// Begin non-blocking teardown: signal stop, wake any blocked socket reader, and revoke
    /// this client's surface ownership immediately so removed surfaces disappear right away.
    /// Keeps the write half open until the worker finishes `teardown_active`.
    pub fn begin_stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(stream) = self
            .active_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = stream.shutdown(Shutdown::Read);
        }
        let mut h = self.host.clone();
        h.revoke_surface_owner(self.session_owner);
    }

    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn device_count(&self) -> usize {
        self.device_count.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn last_error(&self) -> String {
        self.last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for OrgbClientConn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(stream) = self
            .active_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            let _ = stream.shutdown(Shutdown::Read);
        }
        if let Some(t) = self.thread.take() {
            crate::worker::join_bounded(t, ORGB_CLIENT_DROP_DEADLINE, "neuron-orgb-client");
        }
        if let Some(stream) = self
            .active_stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.host.revoke_surface_owner(self.session_owner);
        self.connected.store(false, Ordering::Relaxed);
        self.device_count.store(0, Ordering::Relaxed);
    }
}

const IDLE_RX_BUF_CAP: usize = 16 * 1024;

fn shrink_idle_buf(buf: &mut Vec<u8>) {
    if buf.is_empty() && buf.capacity() > IDLE_RX_BUF_CAP {
        buf.shrink_to(IDLE_RX_BUF_CAP);
    }
}

fn set_err(slot: &Arc<Mutex<String>>, msg: &str) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = msg.to_string();
}

const ORGB_MAX_IN_FLIGHT_DNS: usize = 4;
const ORGB_DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const ORGB_DNS_CACHE_CAP: usize = 16;

type DnsResult = std::result::Result<Vec<SocketAddr>, String>;
type DnsWaiter = Arc<(Mutex<Option<DnsResult>>, std::sync::Condvar)>;

struct DnsCacheState {
    entries: HashMap<String, (Instant, Vec<SocketAddr>)>,
    in_flight: HashMap<String, DnsWaiter>,
}

static ORGB_DNS_STATE: std::sync::LazyLock<Mutex<DnsCacheState>> =
    std::sync::LazyLock::new(|| {
        Mutex::new(DnsCacheState {
            entries: HashMap::new(),
            in_flight: HashMap::new(),
        })
    });

struct DnsInFlightGuard {
    key: String,
    waiter: DnsWaiter,
    completed: bool,
}

impl Drop for DnsInFlightGuard {
    fn drop(&mut self) {
        let mut st = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        st.in_flight.remove(&self.key);
        drop(st);
        if !self.completed {
            let (lock, cv) = &*self.waiter;
            let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.is_none() {
                *slot = Some(Err("DNS resolution aborted".to_string()));
                cv.notify_all();
            }
        }
    }
}

/// Pure-std interruptible resolver with positive 30s TTL caching and per-`addr` in-flight
/// coalescing so reconnect loops against one slow hostname cannot exhaust all 4 DNS slots.
pub(crate) fn resolve_addrs_interruptible(
    addr: &str,
    stop: &AtomicBool,
) -> std::result::Result<Vec<SocketAddr>, String> {
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Ok(vec![sa]);
    }
    let waiter = {
        let mut st = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some((expires, addrs)) = st.entries.get(addr) {
            if now < *expires {
                return Ok(addrs.clone());
            }
            st.entries.remove(addr);
        }
        if let Some(existing) = st.in_flight.get(addr) {
            Arc::clone(existing)
        } else {
            if st.in_flight.len() >= ORGB_MAX_IN_FLIGHT_DNS {
                return Err("DNS resolver concurrency limit reached".to_string());
            }
            let w: DnsWaiter = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
            let key = addr.to_string();
            let key_worker = key.clone();
            let waiter_worker = Arc::clone(&w);
            st.in_flight.insert(key.clone(), Arc::clone(&w));
            if crate::worker::spawn_named("neuron-orgb-dns", move || {
                let mut guard = DnsInFlightGuard {
                    key: key_worker.clone(),
                    waiter: Arc::clone(&waiter_worker),
                    completed: false,
                };
                let res = key_worker
                    .to_socket_addrs()
                    .map(|iter| iter.take(ORGB_MAX_DNS_CANDIDATES).collect::<Vec<_>>())
                    .map_err(|e| format!("invalid address: {e}"));
                if let Ok(ref addrs) = res {
                    if !addrs.is_empty() {
                        let mut cache = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
                        let now = Instant::now();
                        cache.entries.retain(|_, (exp, _)| now < *exp);
                        if cache.entries.len() >= ORGB_DNS_CACHE_CAP {
                            if let Some(oldest) = cache
                                .entries
                                .iter()
                                .min_by_key(|(_, (exp, _))| *exp)
                                .map(|(k, _)| k.clone())
                            {
                                cache.entries.remove(&oldest);
                            }
                        }
                        cache.entries.insert(key_worker, (now + ORGB_DNS_CACHE_TTL, addrs.clone()));
                    }
                }
                let (lock, cv) = &*waiter_worker;
                *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                guard.completed = true;
                cv.notify_all();
            })
            .is_err()
            {
                st.in_flight.remove(&key);
                return Err("DNS worker spawn failed".to_string());
            }
            w
        }
    };
    let deadline = Instant::now() + ORGB_DNS_TIMEOUT;
    let (lock, cv) = &*waiter;
    let mut slot = lock.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if let Some(ref res) = *slot {
            return res.clone();
        }
        if stop.load(Ordering::Acquire) {
            return Err("stopped".to_string());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("DNS resolution timed out".to_string());
        }
        let step = deadline.saturating_duration_since(now).min(Duration::from_millis(25));
        let (next, _) = cv.wait_timeout(slot, step).unwrap_or_else(PoisonError::into_inner);
        slot = next;
    }
}

fn connect_nonblocking_self_guarded(
    addr: &str,
    self_slot: &SelfAddrSlot,
    stop: &AtomicBool,
) -> std::result::Result<TcpStream, String> {
    let addrs = resolve_addrs_interruptible(addr, stop)?;
    if addrs.is_empty() {
        return Err("address resolved to no targets".to_string());
    }
    let mut saw_blocked = false;
    let mut last_err = String::from("connection failed");
    for sa in addrs.into_iter().take(ORGB_MAX_DNS_CANDIDATES) {
        if stop.load(Ordering::Acquire) {
            return Err("stopped".to_string());
        }
        if self_slot
            .get()
            .is_some_and(|self_addr| is_blocked_self_target(sa, self_addr))
        {
            saw_blocked = true;
            continue;
        }
        match TcpStream::connect_timeout(&sa, ORGB_CONNECT_TIMEOUT) {
            Ok(s) => {
                if let Some(self_addr) = self_slot.get() {
                    let peer_blocked = s
                        .peer_addr()
                        .is_ok_and(|p| is_blocked_self_target(p, self_addr));
                    let self_loop = s
                        .local_addr()
                        .ok()
                        .zip(s.peer_addr().ok())
                        .is_some_and(|(l, p)| {
                            p.port() == self_addr.port() && l == p
                        });
                    if peer_blocked || self_loop {
                        let _ = s.shutdown(Shutdown::Both);
                        saw_blocked = true;
                        continue;
                    }
                }
                return Ok(s);
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    if saw_blocked {
        Err("blocked: target is Neuron's own OpenRGB server".to_string())
    } else {
        Err(last_err)
    }
}

fn read_packet_step(
    stream: &mut TcpStream,
    rx_buf: &mut Vec<u8>,
    stop: &AtomicBool,
    deadline: Option<Instant>,
) -> std::io::Result<Option<(u32, u32, Vec<u8>)>> {
    let mut tmp = [0u8; 4096];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                return Ok(None);
            }
        }
        if rx_buf.len() >= 16 {
            let hdr: [u8; 16] = rx_buf[..16].try_into().unwrap_or([0; 16]);
            let Some((dev_idx, pkt_id, data_len)) = decode_header(&hdr) else {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid OpenRGB packet magic",
                ));
            };
            let data_len_usize = data_len as usize;
            if data_len_usize > ORGB_MAX_PACKET_LEN {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "OpenRGB packet exceeds size cap",
                ));
            }
            if rx_buf.len() >= 16 + data_len_usize {
                let payload = rx_buf[16..16 + data_len_usize].to_vec();
                rx_buf.drain(..16 + data_len_usize);
                shrink_idle_buf(rx_buf);
                return Ok(Some((dev_idx, pkt_id, payload)));
            }
        }
        match stream.read(&mut tmp) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "peer closed connection",
                ));
            }
            Ok(n) => {
                if rx_buf.len().saturating_add(n) > ORGB_RX_BUF_CAP {
                    rx_buf.clear();
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidData,
                        "OpenRGB receive buffer exceeded cap",
                    ));
                }
                rx_buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if deadline.is_none() || stop.load(Ordering::Acquire) {
                    return Ok(None);
                }
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        return Ok(None);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {},
            Err(e) => return Err(e),
        }
    }
}

fn wait_for_packet(
    stream: &mut TcpStream,
    rx_buf: &mut Vec<u8>,
    expected_dev: u32,
    expected_pkt: u32,
    stop: &AtomicBool,
    timeout: Duration,
    hotplug_pending: &mut bool,
) -> std::io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut skipped = 0usize;
    loop {
        match read_packet_step(stream, rx_buf, stop, Some(deadline))? {
            Some((dev, pkt, payload)) if dev == expected_dev && pkt == expected_pkt => {
                return Ok(payload);
            }
            Some((_dev, pkt, _payload)) => {
                if pkt == orgb_ids::DEVICE_LIST_UPDATED {
                    *hotplug_pending = true;
                }
                skipped += 1;
                if skipped >= ORGB_MAX_SKIPPED_PACKETS {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidData,
                        "too many unexpected OpenRGB packets before reply",
                    ));
                }
            }
            None => {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "OpenRGB reply timed out",
                ));
            }
        }
    }
}

fn teardown_active(
    active: &mut HashMap<String, ActiveRemote>,
    owner: crate::arbiter::SourceId,
    host: &mut HostHandle,
    stream: Option<&mut TcpStream>,
    ver: u32,
    writes_paused: &Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let paused = (writes_paused)();
    let mut to_restore: Vec<(u32, Option<(i32, RemoteMode)>, Vec<Rgb>, usize)> = Vec::new();
    let mut keys: Vec<String> = Vec::with_capacity(active.len());
    for (k, ar) in active.drain() {
        keys.push(k);
        if ar.mode_switched && !paused {
            to_restore.push((ar.dev_idx, ar.prior_mode, ar.prior_colors, ar.leds));
        }
        // `ar` drops here, stopping its Writer BEFORE undeclaring.
    }
    if let Some(s) = stream {
        let _ = s.set_write_timeout(Some(Duration::from_millis(150)));
        for (dev_idx, prior_mode, prior_colors, leds) in to_restore {
            let can_restore_colors = prior_colors.len() == leds
                && !prior_colors.is_empty()
                && prior_mode
                    .as_ref()
                    .is_none_or(|(_, m)| (m.flags & MODE_FLAG_HAS_PER_LED_COLOR) != 0);
            if let Some((prior_idx, prior_mode)) = prior_mode {
                if s.write_all(&encode_update_mode(dev_idx, prior_idx, &prior_mode, ver))
                    .is_err()
                {
                    break;
                }
            }
            if can_restore_colors
                && s.write_all(&encode_update_leds(dev_idx, &prior_colors))
                    .is_err()
            {
                break;
            }
        }
        let _ = s.flush();
    }
    for key in keys {
        host.undeclare_owned(owner, &key);
    }
}

fn enumerate_and_reconcile(
    stream: &mut TcpStream,
    rx_buf: &mut Vec<u8>,
    ver: u32,
    active: &mut HashMap<String, ActiveRemote>,
    host: &mut HostHandle,
    owner: crate::arbiter::SourceId,
    next_gen: &mut u64,
    frame_tx: &SyncSender<OrgbFrame>,
    stop: &AtomicBool,
    writes_paused: &Arc<dyn Fn() -> bool + Send + Sync>,
    hotplug_pending: &mut bool,
) -> std::io::Result<usize> {
    let deadline = Instant::now() + ORGB_ENUM_DEADLINE;
    let remaining = |dl: Instant| -> std::io::Result<Duration> {
        let r = dl.saturating_duration_since(Instant::now());
        if r.is_zero() {
            Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "OpenRGB enumeration timed out",
            ))
        } else {
            Ok(r.min(ORGB_HANDSHAKE_TIMEOUT))
        }
    };

    let mut desired: HashMap<String, RemoteController> = HashMap::new();
    for attempt in 0..4 {
        *hotplug_pending = false;
        desired.clear();
        let mut total_leds: usize = 0;
        stream.write_all(&encode_controller_count())?;
        stream.flush()?;
        let count_payload = wait_for_packet(
            stream,
            rx_buf,
            0,
            orgb_ids::REQUEST_CONTROLLER_COUNT,
            stop,
            remaining(deadline)?,
            hotplug_pending,
        )?;
        if count_payload.len() < 4 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "short controller count",
            ));
        }
        let count = u32::from_le_bytes([
            count_payload[0],
            count_payload[1],
            count_payload[2],
            count_payload[3],
        ]);
        if count > 128 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "OpenRGB controller count exceeds session cap",
            ));
        }

        let mut restart = *hotplug_pending;
        for idx in 0..count {
            if restart {
                break;
            }
            if stop.load(Ordering::Acquire) {
                return Err(std::io::Error::new(ErrorKind::Interrupted, "stopped"));
            }
            stream.write_all(&encode_controller_data(idx, ver))?;
            stream.flush()?;
            let data = wait_for_packet(
                stream,
                rx_buf,
                idx,
                orgb_ids::REQUEST_CONTROLLER_DATA,
                stop,
                remaining(deadline)?,
                hotplug_pending,
            )?;
            if *hotplug_pending {
                restart = true;
                break;
            }
            let Some(ctrl) = parse_controller(&data, ver).map(|c| c.with_index(idx)) else {
                continue;
            };
            if ctrl.is_neuron_echo() || ctrl.leds == 0 {
                continue;
            }
            if desired.len() >= ORGB_MAX_REMOTE_SURFACES
                || total_leds.saturating_add(ctrl.leds) > ORGB_MAX_REMOTE_LEDS
            {
                continue;
            }
            let key = ctrl.surface_key();
            if desired.contains_key(&key) {
                continue;
            }
            total_leds += ctrl.leds;
            desired.insert(key, ctrl);
        }
        if !restart {
            break;
        }
        if attempt == 3 {
            *hotplug_pending = false;
        }
    }

    // Remove surfaces that vanished or changed geometry/device index/modes/name.
    // Drop Writer before undeclare.
    let stale: Vec<String> = active
        .iter()
        .filter_map(|(k, cur)| {
            let keep = desired.get(k).is_some_and(|c| {
                let d_idx = c.direct_mode_index().map(|i| i as i32);
                let cur_d_idx = cur.direct_mode.as_ref().map(|(i, _)| *i);
                c.index == cur.dev_idx
                    && c.leds == cur.leds
                    && c.kind == cur.kind
                    && c.grid == cur.grid
                    && c.matrix_map == cur.matrix_map
                    && c.name == cur.name
                    && d_idx == cur_d_idx
            });
            if keep { None } else { Some(k.clone()) }
        })
        .collect();
    for k in stale {
        let removed = active.remove(&k);
        drop(removed);
        host.undeclare_owned(owner, &k);
    }

    // Spawn Writers BEFORE declare_owned so claims have an immediate consumer; switch to Direct/Custom
    // lazily on the first authorized UPDATELEDS when writes are not paused.
    for (key, ctrl) in &desired {
        if active.contains_key(key) {
            continue;
        }
        let gen = *next_gen;
        *next_gen += 1;
        let idx = ctrl.index;
        let d_idx_opt = ctrl.direct_mode_index();
        let direct_mode = d_idx_opt.and_then(|d_idx| {
            ctrl.modes
                .get(d_idx)
                .map(|m| (d_idx as i32, Some(m.clone())))
        });
        let prior_mode = if let Ok(p) = usize::try_from(ctrl.active_mode) {
            if Some(p) == d_idx_opt {
                None
            } else {
                ctrl.modes.get(p).cloned().map(|m| (ctrl.active_mode, m))
            }
        } else {
            None
        };
        let info = ctrl.to_surface_info();
        let tx_clone = frame_tx.clone();
        let paused_cb = Arc::clone(writes_paused);
        let writer = Writer::spawn(host.clone(), key, 30, move || {
            OrgbSink::new(gen, idx, tx_clone, paused_cb)
        })
        .map_err(|e| std::io::Error::other(format!("spawn writer: {e}")))?;

        if !host.declare_owned(owner, info) {
            drop(writer);
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "OpenRGB client owner was revoked",
            ));
        }

        active.insert(
            key.clone(),
            ActiveRemote {
                gen,
                dev_idx: ctrl.index,
                name: ctrl.name.clone(),
                leds: ctrl.leds,
                kind: ctrl.kind,
                grid: ctrl.grid,
                matrix_map: ctrl.matrix_map.clone(),
                direct_mode,
                prior_mode,
                prior_colors: ctrl.colors.clone(),
                mode_switched: false,
                _writer: writer,
            },
        );
    }

    Ok(active.len())
}

fn orgb_client_run(
    addr: &str,
    self_addr: SelfAddrSlot,
    mut host: HostHandle,
    session_owner: crate::arbiter::SourceId,
    stop: &AtomicBool,
    stream_slot: &Arc<Mutex<Option<TcpStream>>>,
    connected: &Arc<AtomicBool>,
    device_count: &Arc<AtomicUsize>,
    last_error: &Arc<Mutex<String>>,
    writes_paused: &Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let mut backoff = Duration::from_millis(500);
    let mut skip_ver_probe_once = false;
    let mut next_gen: u64 = 1;

    while !stop.load(Ordering::Acquire) {
        let mut stream = match connect_nonblocking_self_guarded(addr, &self_addr, stop) {
            Ok(s) => s,
            Err(reason) => {
                set_err(last_error, &reason);
                connected.store(false, Ordering::Relaxed);
                device_count.store(0, Ordering::Relaxed);
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let wait = if reason.starts_with("blocked:") {
                    Duration::from_secs(2)
                } else {
                    backoff
                };
                sleep_interruptible(wait, stop);
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };

        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        if let Ok(cloned) = stream.try_clone() {
            *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(cloned);
        }
        let mut rx_buf: Vec<u8> = Vec::with_capacity(4096);
        let mut hotplug_pending = false;

        let eff_ver = if skip_ver_probe_once {
            skip_ver_probe_once = false;
            0
        } else {
            if let Err(e) = stream.write_all(&encode_protocol_version(5)) {
                *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                set_err(last_error, &e.to_string());
                sleep_interruptible(backoff, stop);
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
            let _ = stream.flush();
            match wait_for_packet(
                &mut stream,
                &mut rx_buf,
                0,
                orgb_ids::REQUEST_PROTOCOL_VERSION,
                stop,
                ORGB_VER_PROBE_TIMEOUT,
                &mut hotplug_pending,
            ) {
                Ok(payload) if payload.len() >= 4 => {
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]).min(5)
                }
                Ok(_) => {
                    *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    set_err(last_error, "short OpenRGB protocol version reply");
                    sleep_interruptible(backoff, stop);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::TimedOut => 0,
                Err(e) => {
                    skip_ver_probe_once = true;
                    *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    set_err(last_error, &e.to_string());
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    sleep_interruptible(Duration::from_millis(25), stop);
                    continue;
                }
            }
        };

        let mut client_name_sent = false;
        if !(writes_paused)() {
            if let Err(e) = stream.write_all(&encode_client_name("Neuron")) {
                *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                set_err(last_error, &e.to_string());
                sleep_interruptible(backoff, stop);
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
            let _ = stream.flush();
            client_name_sent = true;
        }

        let (frame_tx, frame_rx) = sync_channel::<OrgbFrame>(ORGB_FRAME_QUEUE_CAP);
        let mut active: HashMap<String, ActiveRemote> = HashMap::new();

        match enumerate_and_reconcile(
            &mut stream,
            &mut rx_buf,
            eff_ver,
            &mut active,
            &mut host,
            session_owner,
            &mut next_gen,
            &frame_tx,
            stop,
            writes_paused,
            &mut hotplug_pending,
        ) {
            Ok(n) => {
                connected.store(true, Ordering::Relaxed);
                device_count.store(n, Ordering::Relaxed);
                set_err(last_error, "");
                backoff = Duration::from_millis(500);
            }
            Err(e) => {
                teardown_active(
                    &mut active,
                    session_owner,
                    &mut host,
                    None,
                    eff_ver,
                    writes_paused,
                );
                *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
                connected.store(false, Ordering::Relaxed);
                device_count.store(0, Ordering::Relaxed);
                set_err(last_error, &e.to_string());
                if !stop.load(Ordering::Acquire) {
                    sleep_interruptible(backoff, stop);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
                continue;
            }
        }

        let _ = stream.set_read_timeout(Some(Duration::from_millis(12)));
        let mut resync_needed = false;
        let mut stream_failed = false;
        let mut batch: BTreeMap<u32, (u64, Vec<Rgb>)> = BTreeMap::new();
        while !stop.load(Ordering::Acquire) {
            let mut failed = false;
            for _ in 0..ORGB_MAX_PACKETS_PER_TICK {
                match read_packet_step(&mut stream, &mut rx_buf, stop, None) {
                    Ok(Some((_dev, pkt, _payload))) => {
                        if pkt == orgb_ids::DEVICE_LIST_UPDATED {
                            hotplug_pending = true;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        set_err(last_error, &e.to_string());
                        failed = true;
                        if !stop.load(Ordering::Acquire) {
                            stream_failed = true;
                        }
                        break;
                    }
                }
            }
            if failed || stop.load(Ordering::Acquire) {
                break;
            }

            if hotplug_pending {
                hotplug_pending = false;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
                match enumerate_and_reconcile(
                    &mut stream,
                    &mut rx_buf,
                    eff_ver,
                    &mut active,
                    &mut host,
                    session_owner,
                    &mut next_gen,
                    &frame_tx,
                    stop,
                    writes_paused,
                    &mut hotplug_pending,
                ) {
                    Ok(n) => {
                        device_count.store(n, Ordering::Relaxed);
                        set_err(last_error, "");
                    }
                    Err(e) => {
                        set_err(last_error, &e.to_string());
                        stream_failed = true;
                        break;
                    }
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(12)));
            }

            if (writes_paused)() {
                while frame_rx.try_recv().is_ok() {}
                resync_needed = true;
                sleep_interruptible(Duration::from_millis(12), stop);
                continue;
            }

            if !client_name_sent {
                if let Err(e) = stream.write_all(&encode_client_name("Neuron")) {
                    set_err(last_error, &e.to_string());
                    stream_failed = true;
                    break;
                }
                client_name_sent = true;
            }
            if resync_needed {
                resync_needed = false;
                let now = Instant::now();
                for (key, ar) in &active {
                    if let Some(frame) = host.resolve(key, now) {
                        if !frame.iter().all(Option::is_none) {
                            let cols: Vec<Rgb> = frame
                                .into_iter()
                                .map(|c| c.unwrap_or(Rgb(0, 0, 0)))
                                .collect();
                            let _ = frame_tx.try_send(OrgbFrame {
                                gen: ar.gen,
                                dev_idx: ar.dev_idx,
                                colors: cols,
                            });
                        }
                    }
                }
            }

            batch.clear();
            match frame_rx.recv_timeout(Duration::from_millis(12)) {
                Ok(f) => {
                    if active.values().any(|ar| ar.dev_idx == f.dev_idx && ar.gen == f.gen) {
                        batch.insert(f.dev_idx, (f.gen, f.colors));
                    }
                    while let Ok(f2) = frame_rx.try_recv() {
                        if active.values().any(|ar| ar.dev_idx == f2.dev_idx && ar.gen == f2.gen) {
                            batch.insert(f2.dev_idx, (f2.gen, f2.colors));
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }

            if (writes_paused)() {
                resync_needed = true;
                continue;
            }

            for (&dev_idx, (gen, cols)) in &batch {
                let gen = *gen;
                if let Some(ar) = active
                    .values_mut()
                    .find(|ar| ar.dev_idx == dev_idx && ar.gen == gen)
                {
                    if !ar.mode_switched {
                        let mode_pkt = match &ar.direct_mode {
                            Some((d_idx, Some(m))) => {
                                encode_direct_mode_update(dev_idx, *d_idx, m, eff_ver)
                            }
                            _ => encode_set_custom_mode(dev_idx),
                        };
                        if let Err(e) = stream.write_all(&mode_pkt) {
                            set_err(last_error, &e.to_string());
                            failed = true;
                            stream_failed = true;
                            break;
                        }
                        ar.mode_switched = true;
                    }
                } else {
                    continue;
                }
                if let Err(e) = stream.write_all(&encode_update_leds(dev_idx, cols)) {
                    set_err(last_error, &e.to_string());
                    failed = true;
                    stream_failed = true;
                    break;
                }
            }
            if failed {
                break;
            }
        }

        teardown_active(
            &mut active,
            session_owner,
            &mut host,
            (!stream_failed).then_some(&mut stream),
            eff_ver,
            writes_paused,
        );
        *stream_slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
        connected.store(false, Ordering::Relaxed);
        device_count.store(0, Ordering::Relaxed);
        if stop.load(Ordering::Acquire) {
            break;
        }
        sleep_interruptible(backoff, stop);
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(100);
    let mut left = total;
    while left > Duration::ZERO && !stop.load(Ordering::Acquire) {
        let nap = step.min(left);
        thread::sleep(nap);
        left = left.saturating_sub(nap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chroma_gives_each_partial_request_a_fixed_budget() {
        let idle = Instant::now();
        let started = idle + Duration::from_secs(1);
        let deadline = started + CHROMA_PARTIAL_IDLE;
        let before_deadline = started + CHROMA_PARTIAL_IDLE.saturating_sub(Duration::from_millis(1));
        assert!(!chroma_request_expired(idle, Some(started), before_deadline));
        assert!(chroma_request_expired(idle, Some(started), deadline));
        assert!(!chroma_request_expired(deadline, None, deadline));
        assert!(chroma_request_expired(deadline, None, deadline + CHROMA_KEEPALIVE_IDLE));
    }

    #[test]
    fn a_request_head_that_can_never_complete_is_refused() {
        let ok = b"PUT /chromasdk HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
        let (req, used) = parse_http_request(ok).unwrap().unwrap();
        assert_eq!((req.method.as_str(), req.body.as_slice(), used), ("PUT", &b"{}"[..], ok.len()));
        assert!(parse_http_request(&ok[..ok.len() - 1]).unwrap().is_none(), "body still arriving");
        assert!(parse_http_request(b"GET / HTTP/1.1\r\nHost: x").unwrap().is_none(), "head still arriving");
        for bad in [
            &b"PUT / HTTP/1.1\r\nContent-Length: abc\r\n\r\n"[..],
            b"PUT / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
            b"PUT / HTTP/1.1\r\nX: \xff\r\n\r\n",
            b"PUT / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
            b"\r\n\r\n",
        ] {
            assert!(parse_http_request(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn adapter_client_slots_are_bounded_and_released() {
        let slots = ClientSlots::new();
        let mut held: Vec<_> = (0..MAX_ADAPTER_CLIENTS)
            .map(|_| slots.reserve().expect("slot within limit"))
            .collect();
        assert!(slots.reserve().is_none(), "excess client must be rejected");
        drop(held.pop());
        assert!(slots.reserve().is_some(), "a disconnected client frees a slot");
    }
    use crate::adapters::openrgb::{ids, packet, PROTOCOL_VERSION};
    use crate::api::{HostApi, LeaseSpec, SurfaceInfo, SurfaceKind};
    use crate::arbiter::{band, Content, Rgb};
    use crate::shell::Host;

    fn read_packet(s: &mut TcpStream) -> (u32, u32, Vec<u8>) {
        let mut hdr = [0u8; 16];
        s.read_exact(&mut hdr).expect("packet header");
        assert_eq!(&hdr[..4], b"ORGB");
        let dev = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let id = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let size = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; size];
        s.read_exact(&mut payload).expect("packet payload");
        (dev, id, payload)
    }

    fn eventually(mut probe: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if probe() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_real_tcp_client_negotiates_paints_and_releases_on_disconnect() {
        let host = Host::spawn().expect("spawn host");
        let mut h = host.handle();
        h.declare(SurfaceInfo::grid(
            "kbd",
            "Board",
            SurfaceKind::Keyboard,
            1,
            4,
        ));
        let base = h.next_source();
        h.claim(
            "kbd",
            base,
            band::BASE,
            LeaseSpec::Pinned,
            Content::Fill(Rgb(0, 255, 0)),
            Instant::now(),
        )
        .unwrap();

        let server = OrgbServer::bind("127.0.0.1:0", host.handle()).expect("bind ephemeral");
        let mut s = TcpStream::connect(server.addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        // Version negotiation over the real socket.
        s.write_all(&packet(
            0,
            ids::REQUEST_PROTOCOL_VERSION,
            &5u32.to_le_bytes(),
        ))
        .unwrap();
        let (_, id, payload) = read_packet(&mut s);
        assert_eq!(id, ids::REQUEST_PROTOCOL_VERSION);
        assert_eq!(
            u32::from_le_bytes(payload[..4].try_into().unwrap()),
            PROTOCOL_VERSION
        );

        // Controller count.
        s.write_all(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]))
            .unwrap();
        let (_, _, payload) = read_packet(&mut s);
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 1);

        // The client is on the roster from the first byte (unnamed), and its
        // SET_CLIENT_NAME lands there for the status card.
        assert!(
            eventually(|| !server.clients().is_empty(), Duration::from_secs(2)),
            "a connected client must appear on the roster"
        );
        s.write_all(&packet(0, ids::SET_CLIENT_NAME, b"hass\0")).unwrap();
        assert!(
            eventually(
                || server.clients().iter().any(|(_, n)| n == "hass"),
                Duration::from_secs(2)
            ),
            "the announced client name must reach the roster"
        );

        // Paint red over the wire.
        let mut up = Vec::new();
        up.extend_from_slice(&0u32.to_le_bytes());
        up.extend_from_slice(&4u16.to_le_bytes());
        for _ in 0..4 {
            up.extend_from_slice(&[255, 0, 0, 0]);
        }
        s.write_all(&packet(0, ids::UPDATELEDS, &up)).unwrap();

        let mut probe = host.handle();
        assert!(
            eventually(
                || probe.resolve("kbd", Instant::now()).unwrap()[0] == Some(Rgb(255, 0, 0)),
                Duration::from_secs(2)
            ),
            "socket paint must reach the arbiter"
        );

        // Hard disconnect (no goodbye): the pump must release the footprint
        // and base lighting must return.
        drop(s);
        assert!(
            eventually(
                || probe.resolve("kbd", Instant::now()).unwrap()[0] == Some(Rgb(0, 255, 0)),
                Duration::from_secs(2)
            ),
            "base must return after the socket drops"
        );
        // …and the roster empties on the same teardown path as the claims.
        assert!(
            eventually(|| server.clients().is_empty(), Duration::from_secs(2)),
            "a dropped client must leave the roster"
        );
    }

    fn read_http(s: &mut TcpStream) -> (u16, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = s.read(&mut chunk).expect("http read");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(he) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..he]).to_string();
                let status: u16 = head
                    .split_whitespace()
                    .nth(1)
                    .and_then(|c| c.parse().ok())
                    .expect("status");
                let cl: usize = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
                    })
                    .expect("content-length");
                while buf.len() < he + 4 + cl {
                    let n = s.read(&mut chunk).expect("http body read");
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8_lossy(&buf[he + 4..he + 4 + cl]).to_string();
                return (status, body);
            }
        }
    }

    #[test]
    fn chroma_accepts_only_loopback_host_names() {
        for ok in [None, Some("localhost"), Some("LOCALHOST:54235"), Some("127.0.0.1:54235"),
                   Some("127.0.0.1"), Some("[::1]:54235"), Some("[::1]"), Some("localhost.:54235"),
                   Some("chromasdk.io:54235")] {
            assert!(host_is_loopback(ok), "{ok:?}");
        }
        for bad in [Some("evil.example"), Some("evil.example:54235"), Some("localhost.evil.example"),
                    Some("127.0.0.1.nip.io"), Some(""), Some("[::2]:54235")] {
            assert!(!host_is_loopback(bad), "{bad:?}");
        }
    }

    #[test]
    fn chroma_refuses_a_rebound_host_over_a_real_socket() {
        let host = Host::spawn().expect("spawn host");
        let server = ChromaHttpServer::bind("127.0.0.1:0", host.handle()).expect("bind");
        let mut s = TcpStream::connect(server.addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let body = r#"{"title":"Rebound page"}"#;
        let req = format!(
            "POST /razer/chromasdk HTTP/1.1\r\nHost: evil.example:54235\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        s.write_all(req.as_bytes()).unwrap();
        let (status, _) = read_http(&mut s);
        assert_eq!(status, 403);
        assert!(server.sessions().is_empty(), "a foreign Host opened a session");
    }

    #[test]
    fn chroma_checks_browser_provenance_and_media_type_before_reading_a_body() {
        for (header, status) in [
            ("Origin: null", 403),
            ("Sec-Fetch-Site: cross-site", 403),
            ("Content-Type: text/plain", 415),
            ("Content-Type: multipart/form-data; boundary=test", 415),
        ] {
            let head = format!("POST /razer/chromasdk HTTP/1.1\r\nHost: localhost\r\n{header}\r\nContent-Length: 2\r\n\r\n");
            assert_eq!(parse_http_request(head.as_bytes()).err(), Some(status));
        }
        for header in ["", "Content-Type: application/json; charset=utf-8\r\n"] {
            let request = format!("POST /razer/chromasdk HTTP/1.1\r\nHost: localhost\r\n{header}Content-Length: 2\r\n\r\n{{}}");
            assert!(parse_http_request(request.as_bytes()).unwrap().is_some());
        }
        let empty_hb = b"PUT /razer/chromasdk/sess/1/heartbeat HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_http_request(empty_hb).unwrap().is_some());
        let bad_put = b"PUT /razer/chromasdk/sess/1/keyboard HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_http_request(bad_put).err(), Some(415));
    }

    #[test]
    fn chroma_http_round_trip_over_a_real_socket() {
        let host = Host::spawn().expect("spawn host");
        let mut h = host.handle();
        h.declare(SurfaceInfo::grid(
            "kbd",
            "Board",
            SurfaceKind::Keyboard,
            1,
            4,
        ));
        let server = ChromaHttpServer::bind("127.0.0.1:0", host.handle()).expect("bind");
        let mut s = TcpStream::connect(server.addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        // Init over real HTTP.
        let body = r#"{"title":"Socket Game"}"#;
        let req = format!(
            "POST /razer/chromasdk HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        s.write_all(req.as_bytes()).unwrap();
        let (status, resp) = read_http(&mut s);
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let sid = v["sessionid"].as_u64().expect("sessionid");

        // The live-session roster carries the game's title for the status card.
        assert_eq!(
            server.sessions().iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
            vec!["Socket Game"]
        );

        // Static red (BGR 0x0000FF) on the same keep-alive connection.
        let body = r#"{"effect":"CHROMA_STATIC","param":{"color":255}}"#;
        let req = format!(
            "PUT /razer/chromasdk/sess/{}/keyboard HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
            sid,
            body.len(),
            body
        );
        s.write_all(req.as_bytes()).unwrap();
        let (status, resp) = read_http(&mut s);
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["result"].as_i64(), Some(0));

        let mut probe = host.handle();
        assert!(
            eventually(
                || probe.resolve("kbd", Instant::now()).unwrap()[0] == Some(Rgb(255, 0, 0)),
                Duration::from_secs(2)
            ),
            "HTTP-driven paint must reach the arbiter"
        );
    }

    /// Drop `value` on a background thread and wait for THAT thread with our own bounded poll —
    /// so a regression in `join_bounded` (removed, or given an unbounded deadline) fails this
    /// test cleanly instead of hanging the whole test binary.
    fn assert_drop_bounded<T: Send + 'static>(value: T, bound: Duration, label: &str) {
        let start = Instant::now();
        let dropper =
            crate::worker::spawn_named("t-drop-bound", move || drop(value)).expect("spawn dropper");
        let deadline = Instant::now() + bound;
        let mut finished = false;
        while Instant::now() < deadline {
            if dropper.is_finished() {
                finished = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(finished, "{label}: drop must return within {bound:?}");
        assert!(
            start.elapsed() < bound,
            "{label}: drop took {:?}, expected under {bound:?}",
            start.elapsed()
        );
    }

    #[test]
    fn orgb_server_drop_is_bounded_with_a_silent_client() {
        // A client that connects and never reads or writes — the pump's connection thread sits
        // in its read loop. Whether or not this particular scenario ever triggers the write-side
        // timeout, Drop must be bounded regardless.
        let host = Host::spawn().expect("spawn host");
        let server = OrgbServer::bind("127.0.0.1:0", host.handle()).expect("bind ephemeral");
        let client = TcpStream::connect(server.addr()).expect("connect");
        thread::sleep(Duration::from_millis(50)); // let the conn thread actually start

        assert_drop_bounded(server, ORGB_SERVER_DROP_DEADLINE * 3, "OrgbServer");
        drop(client);
    }

    #[test]
    fn chroma_server_drop_is_bounded_with_a_silent_client() {
        let host = Host::spawn().expect("spawn host");
        let server = ChromaHttpServer::bind("127.0.0.1:0", host.handle()).expect("bind ephemeral");
        let client = TcpStream::connect(server.addr()).expect("connect");
        thread::sleep(Duration::from_millis(50));

        assert_drop_bounded(server, CHROMA_SERVER_DROP_DEADLINE * 3, "ChromaHttpServer");
        drop(client);
    }

    #[test]
    fn obs_connection_drop_is_bounded_when_the_peer_never_speaks() {
        // A raw loopback listener that accepts the connection and then holds it open in total
        // silence — never sends the HTTP upgrade response `WsStream::connect` waits for. This is
        // exactly the handshake-stall scenario the read/write timeouts in `ws.rs` were added for.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().unwrap().to_string();
        let holder = crate::worker::spawn_named("t-obs-silent-peer", move || {
            if let Ok((stream, _)) = listener.accept() {
                // Hold the accepted socket open (and thus the listener's peer) for longer than
                // any bound under test, without ever reading or writing it.
                thread::sleep(Duration::from_secs(5));
                drop(stream);
            }
        })
        .expect("spawn silent peer");

        let host = Host::spawn().expect("spawn host");
        let conn = ObsConnection::start(&addr, "", host.handle()).expect("spawn OBS listener");
        // Give it time to dial in and start (and, pre-fix, wedge inside) the handshake read.
        thread::sleep(Duration::from_millis(200));

        assert_drop_bounded(conn, OBS_CONNECTION_DROP_DEADLINE * 3, "ObsConnection");
        drop(holder); // the silent-peer thread's own sleep ends on its own; not joined here
    }

    #[test]
    fn well_known_port_double_bind_fails_the_second_host() {
        let host = Host::spawn().expect("spawn host");
        let first = OrgbServer::bind("127.0.0.1:0", host.handle()).expect("first bind");
        let addr = first.addr().to_string();
        // Same port again: refused — the single-instance signal.
        assert!(OrgbServer::bind(&addr, host.handle()).is_err());
    }

    #[test]
    fn host_is_loopback_rejects_trailing_garbage_after_ipv6_bracket() {
        assert!(host_is_loopback(Some("[::1]")));
        assert!(host_is_loopback(Some("[::1]:54235")));
        assert!(!host_is_loopback(Some("[::1]evil.com:80")));
        assert!(!host_is_loopback(Some("[::1]:abc")));
        assert!(!host_is_loopback(Some("[::1")));
        assert!(!host_is_loopback(Some("[::1.]")));
        assert!(!host_is_loopback(Some("127.0.0.1.")));
        assert!(host_is_loopback(Some("localhost.")));
    }

    #[test]
    fn shrink_idle_buf_reclaims_oversized_empty_capacity() {
        let mut buf = Vec::with_capacity(256 * 1024);
        buf.extend_from_slice(&[1u8; 64]);
        shrink_idle_buf(&mut buf);
        assert!(buf.capacity() >= 256 * 1024, "non-empty buffer must keep capacity");
        buf.clear();
        shrink_idle_buf(&mut buf);
        assert!(buf.capacity() <= IDLE_RX_BUF_CAP, "empty buffer should shrink to idle cap");
    }

    #[test]
    fn host_lock_is_exclusive() {
        // `acquire_at("127.0.0.1:0")` can't test exclusivity — the OS hands out a fresh
        // ephemeral port every time. Instead, bind an ephemeral listener OURSELVES to get a
        // real, deterministically-taken addr, then contend on its exact address.
        let taken = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = taken.local_addr().unwrap().to_string();

        assert!(
            HostLock::acquire_at(&addr).is_none(),
            "an addr already bound by someone else must fail the election"
        );

        drop(taken); // release the port
        let lock = HostLock::acquire_at(&addr).expect("a free addr must succeed");
        drop(lock); // and releasing OUR lock frees it again
        assert!(
            HostLock::acquire_at(&addr).is_some(),
            "dropping the lock must release the addr"
        );
    }

    #[test]
    fn json_str_lit_escapes_every_control_character() {
        // A newline, a tab, and a raw 0x01 byte — the kind of thing a pasted scene name or a
        // macro argument can carry. The only real test is that a JSON parser accepts it AND
        // recovers the original string.
        let raw = "line one\nline\ttwo\u{1}end";
        let literal = json_str_lit(raw);
        let wrapped = format!("{{\"s\": {literal}}}");
        let v: serde_json::Value = serde_json::from_str(&wrapped).expect("must be valid JSON");
        assert_eq!(v["s"].as_str(), Some(raw));
    }

    #[test]
    fn chroma_http_closes_socket_after_handler_400_response() {
        let host = Host::spawn().expect("spawn host");
        let srv = ChromaHttpServer::bind("127.0.0.1:0", host.handle()).expect("bind chroma");
        let mut client = TcpStream::connect(srv.addr()).expect("connect");
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = "POST /razer/chromasdk HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 1\r\n\r\n{";
        client.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).expect("server must close after Connection: close");
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 400 Bad Request\r\n"), "got: {text}");
        assert!(text.contains("Connection: close\r\n"), "got: {text}");
    }

    #[test]
    fn dns_cache_serves_fresh_positive_entries_and_coalesces_waiters() {
        let stop = AtomicBool::new(false);
        let lit = resolve_addrs_interruptible("127.0.0.1:6742", &stop).expect("literal addr");
        assert_eq!(lit, vec!["127.0.0.1:6742".parse().unwrap()]);

        let cached_sa: SocketAddr = "127.0.0.1:6743".parse().unwrap();
        {
            let mut st = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
            st.entries.insert(
                "cached-unit-test.invalid:6743".to_string(),
                (Instant::now() + Duration::from_secs(10), vec![cached_sa]),
            );
        }
        let hit = resolve_addrs_interruptible("cached-unit-test.invalid:6743", &stop)
            .expect("must hit positive cache");
        assert_eq!(hit, vec![cached_sa]);

        let waiter: DnsWaiter = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
        let key = "coalesced-unit-test.invalid:6744".to_string();
        {
            let mut st = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
            st.in_flight.insert(key.clone(), Arc::clone(&waiter));
        }
        let w_bg = Arc::clone(&waiter);
        let key_bg = key.clone();
        let bg = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let mut st = ORGB_DNS_STATE.lock().unwrap_or_else(PoisonError::into_inner);
            st.in_flight.remove(&key_bg);
            drop(st);
            let (lock, cv) = &*w_bg;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = Some(Ok(vec![cached_sa]));
            cv.notify_all();
        });
        let got = resolve_addrs_interruptible(&key, &stop).expect("must coalesce onto in-flight waiter");
        assert_eq!(got, vec![cached_sa]);
        bg.join().unwrap();
    }

    #[test]
    fn reconnect_backoff_only_resets_after_healthy_dwell() {
        let mut b = ReconnectBackoff::new(
            Duration::from_millis(500),
            Duration::from_secs(10),
            Duration::from_secs(5),
        );
        // Immediate disconnect after connect must still back off exponentially.
        assert_eq!(b.on_session_end(Duration::from_millis(20)), Some(Duration::from_millis(500)));
        assert_eq!(b.on_session_end(Duration::from_millis(50)), Some(Duration::from_secs(1)));
        assert_eq!(b.on_connect_failure(), Duration::from_secs(2));
        assert_eq!(b.on_connect_failure(), Duration::from_secs(4));
        assert_eq!(b.on_connect_failure(), Duration::from_secs(8));
        assert_eq!(b.on_connect_failure(), Duration::from_secs(10)); // capped
        // A healthy session resets cleanly back to initial.
        assert_eq!(b.on_session_end(Duration::from_secs(5)), None);
        assert_eq!(b.on_connect_failure(), Duration::from_millis(500));
    }
}
