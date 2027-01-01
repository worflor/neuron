// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! OBS Studio integration via obs-websocket v5 — the one adapter that
//! connects OUT (neuron is the client) rather than serving.
//!
//! This is the honest replacement for the fake-keystroke hack the research
//! found streamers using: instead of a macro sending a phantom hotkey that
//! OBS's global-hotkey listener might catch (fragile, focus-dependent, steals
//! the key everywhere), neuron opens a real websocket to `localhost:4455`,
//! authenticates once, and issues typed requests — scene switches that work
//! minimized, with no key collisions — AND *listens* for OBS's own events
//! (stream went live, mic muted, scene changed) which land on the signal bus
//! for the compositor and macro engine to react to. Parity + bidirectional
//! truth, the four-question bar.
//!
//! The wire protocol (obs-websocket v5, verified against its protocol.md):
//! - server → `Hello` (op 0): rpcVersion, optional `authentication`{challenge,
//!   salt} present only when the user set a password;
//! - client → `Identify` (op 1): rpcVersion, `authentication` string (see
//!   [`crate::crypto::obs_auth`]) iff Hello carried one, an
//!   `eventSubscriptions` bitmask;
//! - server → `Identified` (op 2): the session is live;
//! - client → `Request` (op 6) {requestType, requestId, requestData};
//!   server → `RequestResponse` (op 7); server → `Event` (op 5).
//!
//! This module is a PURE message state machine: JSON text in
//! ([`ObsClient::on_message`]), JSON text out (to send) + [`ObsEvent`]s (to
//! publish). No socket, no threads, no clock — the pump in `net.rs` owns those
//! and stays dumb, so the handshake and event mapping are unit-tested with
//! plain strings.

use crate::crypto::obs_auth;

/// obs-websocket opcodes.
mod op {
    pub const HELLO: u64 = 0;
    pub const IDENTIFY: u64 = 1;
    pub const IDENTIFIED: u64 = 2;
    pub const EVENT: u64 = 5;
    pub const REQUEST: u64 = 6;
    pub const REQUEST_RESPONSE: u64 = 7;
}

/// `eventSubscriptions` bitmask bits we care about (General | Inputs | Scenes |
/// Outputs = 1|4|8|64). Requesting only what we map keeps OBS from firing a
/// firehose we'd ignore.
const EVENT_SUBS: u64 = 1 | 4 | 8 | 64;

/// A meaningful OBS event, normalized for the signal bus. The pump publishes
/// these as retained signals (`obs.streaming`, `obs.scene`, …) so a macro or
/// lighting layer can react to real broadcast state.
#[derive(Clone, Debug, PartialEq)]
pub enum ObsEvent {
    Streaming(bool),
    Recording(bool),
    Scene(String),
    InputMute { name: String, muted: bool },
}

/// What the pump should do after feeding a message in.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// Frames to send back to OBS, in order (the Identify handshake; the
    /// status-resync requests right after Identified).
    pub send: Vec<String>,
    /// Events to publish on the bus.
    pub events: Vec<ObsEvent>,
    /// The session just became fully identified (ready for requests).
    pub identified: bool,
}

/// The connection state machine. One per OBS websocket connection.
pub struct ObsClient {
    password: String,
    pub identified: bool,
    /// Monotonic request-id source (echoed in `RequestResponse`; we don't yet
    /// correlate responses, but a stable id is protocol-correct).
    next_req: u64,
}

impl ObsClient {
    /// `password` empty = a passwordless OBS (skip the auth string).
    pub fn new(password: impl Into<String>) -> ObsClient {
        ObsClient { password: password.into(), identified: false, next_req: 1 }
    }

    /// Feed one text frame from OBS; get back what to send + events to publish.
    /// Tolerant: anything unparseable or unrecognized yields an empty step
    /// (a future OBS opcode can't wedge us).
    pub fn on_message(&mut self, text: &str) -> Step {
        let Some(v) = parse_json(text) else { return Step::default() };
        match json_u64(&v, "op") {
            Some(op::HELLO) => self.on_hello(&v),
            Some(op::IDENTIFIED) => {
                self.identified = true;
                // RESYNC: events only announce CHANGES, so a (re)connect while a
                // stream is already live would sit on stale defaults until the
                // next transition. Ask for the truth at handshake — the parity
                // question of the four-question bar, answered up front.
                Step {
                    identified: true,
                    send: self.resync_requests(),
                    ..Default::default()
                }
            }
            Some(op::EVENT) => Step {
                events: self.on_event(&v).into_iter().collect(),
                ..Default::default()
            },
            // RequestResponse: control requests are fire-and-forget, but the
            // resync trio issued on Identified answers here — map those into
            // the same normalized events a live change would produce.
            Some(op::REQUEST_RESPONSE) => Step {
                events: self.on_response(&v).into_iter().collect(),
                ..Default::default()
            },
            _ => Step::default(),
        }
    }

    /// The status-resync trio: ask OBS to re-announce the truth its events only
    /// ever deliver as changes. Sent at Identified, and again when the consumer's
    /// world was reborn underneath a still-live connection (the app's bus loses
    /// its retained `obs.*` values on kernel rebirth — see `ObsCmd::Resync`).
    /// One builder so both paths request the exact same truth.
    pub fn resync_requests(&mut self) -> Vec<String> {
        vec![
            self.request("GetStreamStatus", ""),
            self.request("GetRecordStatus", ""),
            self.request("GetCurrentProgramScene", ""),
        ]
    }

    fn on_hello(&mut self, v: &Json) -> Step {
        // `d.authentication` is present only when OBS has a password set.
        let auth_str = json_get(v, "d")
            .and_then(|d| json_get(d, "authentication"))
            .map(|a| {
                let challenge = json_str(a, "challenge").unwrap_or_default();
                let salt = json_str(a, "salt").unwrap_or_default();
                obs_auth(&self.password, &salt, &challenge)
            });
        let identify = build_identify(auth_str.as_deref());
        Step { send: vec![identify], ..Default::default() }
    }

    /// Map a `RequestResponse` (op 7) to an event, for the resync trio. A failed
    /// request carries no `responseData`, so every getter yields None → inert.
    fn on_response(&self, v: &Json) -> Option<ObsEvent> {
        let d = json_get(v, "d")?;
        let kind = json_str(d, "requestType")?;
        let data = json_get(d, "responseData");
        match kind.as_str() {
            "GetStreamStatus" => {
                Some(ObsEvent::Streaming(data.and_then(|x| json_bool(x, "outputActive"))?))
            }
            "GetRecordStatus" => {
                Some(ObsEvent::Recording(data.and_then(|x| json_bool(x, "outputActive"))?))
            }
            "GetCurrentProgramScene" => {
                // 5.0 names it currentProgramSceneName; 5.4+ also sends sceneName.
                let data = data?;
                Some(ObsEvent::Scene(
                    json_str(data, "currentProgramSceneName")
                        .or_else(|| json_str(data, "sceneName"))?,
                ))
            }
            _ => None,
        }
    }

    fn on_event(&self, v: &Json) -> Option<ObsEvent> {
        let d = json_get(v, "d")?;
        let kind = json_str(d, "eventType")?;
        let data = json_get(d, "eventData");
        match kind.as_str() {
            "StreamStateChanged" => {
                Some(ObsEvent::Streaming(data.and_then(|x| json_bool(x, "outputActive"))?))
            }
            "RecordStateChanged" => {
                Some(ObsEvent::Recording(data.and_then(|x| json_bool(x, "outputActive"))?))
            }
            "CurrentProgramSceneChanged" => {
                Some(ObsEvent::Scene(data.and_then(|x| json_str(x, "sceneName"))?))
            }
            "InputMuteStateChanged" => {
                let data = data?;
                Some(ObsEvent::InputMute {
                    name: json_str(data, "inputName")?,
                    muted: json_bool(data, "inputMuted")?,
                })
            }
            _ => None,
        }
    }

    /// Build a `Request` (op 6) frame — a scene switch, stream toggle, etc.
    /// The pump sends the returned string. `data` is a JSON object literal
    /// (or "{}" for none). Only valid once [`identified`](Self::identified).
    pub fn request(&mut self, request_type: &str, data: &str) -> String {
        let id = self.next_req;
        self.next_req += 1;
        format!(
            r#"{{"op":{},"d":{{"requestType":{},"requestId":"neuron-{id}","requestData":{}}}}}"#,
            op::REQUEST,
            json_string(request_type),
            if data.trim().is_empty() { "{}" } else { data },
        )
    }

    /// Convenience: switch the active program scene.
    pub fn set_scene(&mut self, scene: &str) -> String {
        self.request(
            "SetCurrentProgramScene",
            &format!(r#"{{"sceneName":{}}}"#, json_string(scene)),
        )
    }
}

fn build_identify(auth: Option<&str>) -> String {
    match auth {
        Some(a) => format!(
            r#"{{"op":{},"d":{{"rpcVersion":1,"authentication":{},"eventSubscriptions":{}}}}}"#,
            op::IDENTIFY,
            json_string(a),
            EVENT_SUBS
        ),
        None => format!(
            r#"{{"op":{},"d":{{"rpcVersion":1,"eventSubscriptions":{}}}}}"#,
            op::IDENTIFY,
            EVENT_SUBS
        ),
    }
}

// ── A tiny read-only JSON reader ──────────────────────────────────────────
// neuron-host is zero-dep; the app pulls serde_json, but the kernel doesn't,
// and obs frames are small + regular. This reads just what the handshake and
// events need (objects, strings, bools, numbers). It is NOT a general parser —
// it's deliberately minimal, and anything it can't read yields None (which the
// state machine treats as "ignore"), so a malformed or novel frame is inert,
// never a panic.

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

const MAX_JSON_DEPTH: usize = 64;

fn parse_json(s: &str) -> Option<Json> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let v = parse_value(bytes, &mut i, 0)?;
    skip_ws(bytes, &mut i);
    (i == bytes.len()).then_some(v)
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\n' | b'\r') {
        *i += 1;
    }
}

fn parse_value(b: &[u8], i: &mut usize, depth: usize) -> Option<Json> {
    if depth >= MAX_JSON_DEPTH {
        return None;
    }
    skip_ws(b, i);
    match b.get(*i)? {
        b'{' => parse_obj(b, i, depth + 1),
        b'[' => parse_arr(b, i, depth + 1),
        b'"' => parse_str(b, i).map(Json::Str),
        b't' => lit(b, i, "true", Json::Bool(true)),
        b'f' => lit(b, i, "false", Json::Bool(false)),
        b'n' => lit(b, i, "null", Json::Null),
        _ => parse_num(b, i),
    }
}

fn lit(b: &[u8], i: &mut usize, word: &str, val: Json) -> Option<Json> {
    if b[*i..].starts_with(word.as_bytes()) {
        *i += word.len();
        Some(val)
    } else {
        None
    }
}

fn parse_obj(b: &[u8], i: &mut usize, depth: usize) -> Option<Json> {
    *i += 1; // {
    let mut out = Vec::new();
    let mut first = true;
    loop {
        skip_ws(b, i);
        if b.get(*i) == Some(&b'}') {
            *i += 1;
            return Some(Json::Obj(out));
        }
        if !first {
            if b.get(*i) != Some(&b',') { return None; }
            *i += 1;
            skip_ws(b, i);
        }
        if b.get(*i) != Some(&b'"') { return None; }
        let key = parse_str(b, i)?;
        skip_ws(b, i);
        if b.get(*i) != Some(&b':') { return None; }
        *i += 1;
        out.push((key, parse_value(b, i, depth)?));
        first = false;
    }
}

fn parse_arr(b: &[u8], i: &mut usize, depth: usize) -> Option<Json> {
    *i += 1; // [
    let mut out = Vec::new();
    let mut first = true;
    loop {
        skip_ws(b, i);
        if b.get(*i) == Some(&b']') {
            *i += 1;
            return Some(Json::Arr(out));
        }
        if !first {
            if b.get(*i) != Some(&b',') { return None; }
            *i += 1;
        }
        out.push(parse_value(b, i, depth)?);
        first = false;
    }
}

fn parse_str(b: &[u8], i: &mut usize) -> Option<String> {
    *i += 1; // opening quote
    // Accumulate BYTES, decode as UTF-8 once at the closing quote. Pushing raw
    // bytes as `char`s would reinterpret UTF-8 code units as Latin-1 code
    // points and mangle every non-ASCII scene/input name.
    let mut s: Vec<u8> = Vec::new();
    loop {
        let c = *b.get(*i)?;
        *i += 1;
        match c {
            b'"' => return Some(String::from_utf8_lossy(&s).into_owned()),
            0..=0x1f => return None,
            b'\\' => {
                let e = *b.get(*i)?;
                *i += 1;
                match e {
                    b'"' => s.push(b'"'),
                    b'\\' => s.push(b'\\'),
                    b'/' => s.push(b'/'),
                    b'n' => s.push(b'\n'),
                    b't' => s.push(b'\t'),
                    b'r' => s.push(b'\r'),
                    b'b' => s.push(0x08),
                    b'f' => s.push(0x0c),
                    b'u' => {
                        let ch = parse_u_escape(b, i)?;
                        let mut buf = [0u8; 4];
                        s.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => return None,
                }
            }
            // Raw bytes — including multi-byte UTF-8 sequences — pass through untouched.
            _ => s.push(c),
        }
    }
}

/// Decode one `\uXXXX` escape (the leading `\u` already consumed), including
/// JSON's UTF-16 surrogate-pair encoding of astral characters (a high half
/// like `\uD83D` followed by a low half like `\uDE00` decodes to ONE emoji).
/// A lone/malformed surrogate half yields U+FFFD rather than failing the
/// whole frame — matching the tolerant stance of the byte path above.
fn parse_u_escape(b: &[u8], i: &mut usize) -> Option<char> {
    let hi = hex4(b, i)?;
    if (0xD800..=0xDBFF).contains(&hi) {
        // High surrogate: only meaningful paired with a following `\uDC00..DFFF`.
        if b.get(*i) == Some(&b'\\') && b.get(*i + 1) == Some(&b'u') {
            let save = *i;
            *i += 2;
            match hex4(b, i) {
                Some(lo) if (0xDC00..=0xDFFF).contains(&lo) => {
                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    return char::from_u32(cp); // always valid by construction
                }
                // Not a low surrogate — rewind so the next escape parses on its own.
                _ => *i = save,
            }
        }
        return Some('\u{fffd}'); // lone high surrogate
    }
    if (0xDC00..=0xDFFF).contains(&hi) {
        return Some('\u{fffd}'); // lone low surrogate
    }
    char::from_u32(hi) // BMP scalar — always valid outside the surrogate range
}

/// Four hex digits at `*i` → code unit; advances past them on success.
fn hex4(b: &[u8], i: &mut usize) -> Option<u32> {
    let hex = b.get(*i..)?.get(..4)?;
    if !hex.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let cp = u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
    *i += 4;
    Some(cp)
}

fn parse_num(b: &[u8], i: &mut usize) -> Option<Json> {
    let start = *i;
    if b.get(*i) == Some(&b'-') { *i += 1; }
    match b.get(*i)? {
        b'0' => *i += 1,
        b'1'..=b'9' => {
            while matches!(b.get(*i), Some(b'0'..=b'9')) { *i += 1; }
        }
        _ => return None,
    }
    if b.get(*i) == Some(&b'.') {
        *i += 1;
        if !matches!(b.get(*i), Some(b'0'..=b'9')) { return None; }
        while matches!(b.get(*i), Some(b'0'..=b'9')) { *i += 1; }
    }
    if matches!(b.get(*i), Some(b'e' | b'E')) {
        *i += 1;
        if matches!(b.get(*i), Some(b'+' | b'-')) { *i += 1; }
        if !matches!(b.get(*i), Some(b'0'..=b'9')) { return None; }
        while matches!(b.get(*i), Some(b'0'..=b'9')) { *i += 1; }
    }
    let n: f64 = std::str::from_utf8(&b[start..*i]).ok()?.parse().ok()?;
    n.is_finite().then_some(Json::Num(n))
}

fn json_get<'a>(v: &'a Json, key: &str) -> Option<&'a Json> {
    match v {
        Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, val)| val),
        _ => None,
    }
}

fn json_str(v: &Json, key: &str) -> Option<String> {
    match json_get(v, key)? {
        Json::Str(s) => Some(s.clone()),
        _ => None,
    }
}

fn json_bool(v: &Json, key: &str) -> Option<bool> {
    match json_get(v, key)? {
        Json::Bool(b) => Some(*b),
        _ => None,
    }
}

fn json_u64(v: &Json, key: &str) -> Option<u64> {
    match json_get(v, key)? {
        Json::Num(n)
            if n.is_finite()
                && *n >= 0.0
                && n.fract() == 0.0
                && *n < 18_446_744_073_709_551_616.0 =>
        {
            Some(*n as u64)
        }
        _ => None,
    }
}

/// Minimal JSON string-escaping for values we emit (scene/input names).
fn json_string(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deeply_nested_json_returns_inert_step_without_stack_overflow() {
        let nested = format!("{}{}", "[".repeat(20_000), "]".repeat(20_000));
        let mut client = ObsClient::new("");
        assert_eq!(client.on_message(&nested), Step::default());
        let nested_obj = format!("{}0{}", "{\"a\":".repeat(20_000), "}".repeat(20_000));
        assert_eq!(client.on_message(&nested_obj), Step::default());
    }

    #[test]
    fn outbound_strings_escape_every_json_control_character() {
        let text: String = (0u8..=0x1f).map(char::from).chain(['"', '\\', 'é']).collect();
        assert_eq!(serde_json::from_str::<String>(&json_string(&text)).unwrap(), text);
    }

    #[test]
    fn json_frames_require_complete_syntax() {
        for frame in [
            r#"{"op":0} garbage"#,
            r#"{"op":0}{"op":2}"#,
            r#"{"op":0,}"#,
            r#"{"op":0 "d":{}}"#,
            r"[1,]",
            r"[1 2]",
            r#"{"op":01}"#,
            r#"{"op":+1}"#,
            r#"{"op":1.}"#,
            "{\"op\":0,\"name\":\"raw\nnewline\"}",
        ] {
            assert!(parse_json(frame).is_none(), "accepted malformed JSON: {frame}");
            assert_eq!(ObsClient::new("").on_message(frame), Step::default());
        }
        assert!(parse_json(" \t{\"op\":0}\r\n").is_some());
    }

    #[test]
    fn passwordless_hello_identifies_without_auth() {
        let mut c = ObsClient::new("");
        let step = c.on_message(r#"{"op":0,"d":{"rpcVersion":1}}"#);
        let sent = step.send.first().expect("must reply with Identify");
        assert!(sent.contains(r#""op":1"#));
        assert!(!sent.contains("authentication"), "no password ⇒ no auth string");
        assert!(sent.contains("eventSubscriptions"));
    }

    #[test]
    fn password_hello_includes_the_auth_string() {
        let mut c = ObsClient::new("supersecretpassword");
        let hello = r#"{"op":0,"d":{"rpcVersion":1,"authentication":{"challenge":"TO+ZS6d1UZKS8xhXV9YCS1MyJb3XkS+FzY8ceKcTFwc=","salt":"lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI="}}}"#;
        let step = c.on_message(hello);
        let sent = step.send.first().expect("Identify");
        // Pin independent OBS WebSocket v5 vector so a broken obs_auth cannot pass tautologically.
        const EXPECT: &str = "EFwRYUwprp0UpkggnQnakGsFYz6VjCG+jxu0CNqtgDg=";
        assert!(sent.contains(EXPECT), "the OBS v5 auth string must be in Identify");
    }

    #[test]
    fn identified_flips_ready_and_requests_a_status_resync() {
        let mut c = ObsClient::new("");
        assert!(!c.identified);
        let step = c.on_message(r#"{"op":2,"d":{"negotiatedRpcVersion":1}}"#);
        assert!(step.identified);
        assert!(c.identified);
        // The resync trio: without it, connecting mid-stream believes
        // streaming=false until the next transition (a tally that lies).
        let all = step.send.join("\n");
        for want in ["GetStreamStatus", "GetRecordStatus", "GetCurrentProgramScene"] {
            assert!(all.contains(want), "resync must request {want}");
        }
    }

    #[test]
    fn resync_responses_map_to_the_same_events_as_live_changes() {
        let mut c = ObsClient::new("");
        let stream = r#"{"op":7,"d":{"requestType":"GetStreamStatus","requestId":"neuron-1","requestStatus":{"result":true,"code":100},"responseData":{"outputActive":true,"outputDuration":120000}}}"#;
        assert_eq!(c.on_message(stream).events, vec![ObsEvent::Streaming(true)]);
        let rec = r#"{"op":7,"d":{"requestType":"GetRecordStatus","requestId":"neuron-2","requestStatus":{"result":true,"code":100},"responseData":{"outputActive":false}}}"#;
        assert_eq!(c.on_message(rec).events, vec![ObsEvent::Recording(false)]);
        let scene = r#"{"op":7,"d":{"requestType":"GetCurrentProgramScene","requestId":"neuron-3","requestStatus":{"result":true,"code":100},"responseData":{"currentProgramSceneName":"Gameplay"}}}"#;
        assert_eq!(c.on_message(scene).events, vec![ObsEvent::Scene("Gameplay".into())]);
        // A FAILED request has no responseData — must stay inert, never a panic.
        let failed = r#"{"op":7,"d":{"requestType":"GetStreamStatus","requestId":"neuron-4","requestStatus":{"result":false,"code":604}}}"#;
        assert_eq!(c.on_message(failed), Step::default());
        // A control-request ack (SetCurrentProgramScene etc.) is not an event.
        let ack = r#"{"op":7,"d":{"requestType":"SetCurrentProgramScene","requestId":"neuron-5","requestStatus":{"result":true,"code":100}}}"#;
        assert_eq!(c.on_message(ack), Step::default());
    }

    #[test]
    fn stream_and_record_events_map() {
        let mut c = ObsClient::new("");
        let go_live = r#"{"op":5,"d":{"eventType":"StreamStateChanged","eventData":{"outputActive":true,"outputState":"OBS_WEBSOCKET_OUTPUT_STARTED"}}}"#;
        assert_eq!(c.on_message(go_live).events, vec![ObsEvent::Streaming(true)]);
        let rec_off = r#"{"op":5,"d":{"eventType":"RecordStateChanged","eventData":{"outputActive":false}}}"#;
        assert_eq!(c.on_message(rec_off).events, vec![ObsEvent::Recording(false)]);
    }

    #[test]
    fn scene_and_mute_events_map() {
        let mut c = ObsClient::new("");
        let scene = r#"{"op":5,"d":{"eventType":"CurrentProgramSceneChanged","eventData":{"sceneName":"Gameplay"}}}"#;
        assert_eq!(c.on_message(scene).events, vec![ObsEvent::Scene("Gameplay".into())]);
        let mute = r#"{"op":5,"d":{"eventType":"InputMuteStateChanged","eventData":{"inputName":"Mic/Aux","inputMuted":true}}}"#;
        assert_eq!(
            c.on_message(mute).events,
            vec![ObsEvent::InputMute { name: "Mic/Aux".into(), muted: true }]
        );
    }

    #[test]
    fn unknown_events_and_garbage_are_inert() {
        let mut c = ObsClient::new("");
        assert_eq!(c.on_message(r#"{"op":5,"d":{"eventType":"SomeFutureEvent"}}"#), Step::default());
        assert_eq!(c.on_message("not json at all {{{"), Step::default());
        assert_eq!(c.on_message(r#"{"op":999}"#), Step::default());
        assert_eq!(c.on_message(""), Step::default());
    }

    #[test]
    fn set_scene_builds_a_valid_request_frame() {
        let mut c = ObsClient::new("");
        let f = c.set_scene("Just Chatting");
        assert!(f.contains(r#""op":6"#));
        assert!(f.contains(r#""requestType":"SetCurrentProgramScene""#));
        assert!(f.contains(r#""sceneName":"Just Chatting""#));
        // and it must be parseable back (round-trip through our own reader)
        assert!(parse_json(&f).is_some(), "emitted request must be valid JSON");
    }

    #[test]
    fn scene_names_with_quotes_are_escaped() {
        let mut c = ObsClient::new("");
        let f = c.set_scene(r#"He said "hi""#);
        assert!(parse_json(&f).is_some(), "escaping must keep the frame valid JSON");
        // and the escaped payload round-trips back to the original name
        let v = parse_json(&f).unwrap();
        let name = json_get(&v, "d")
            .and_then(|d| json_get(d, "requestData"))
            .and_then(|rd| json_str(rd, "sceneName"));
        assert_eq!(name.as_deref(), Some(r#"He said "hi""#));
    }

    #[test]
    fn resync_requests_asks_for_the_same_truth_as_identify() {
        // The rebirth path (`ObsCmd::Resync`) and the identify path must request the
        // exact same status truth — one builder serves both, and this pins the trio.
        let mut c = ObsClient::new("");
        let all = c.resync_requests().join("\n");
        for want in ["GetStreamStatus", "GetRecordStatus", "GetCurrentProgramScene"] {
            assert!(all.contains(want), "resync must request {want}");
        }
        // and each frame is a well-formed request our own reader accepts.
        for frame in c.resync_requests() {
            assert!(parse_json(&frame).is_some(), "resync frame must be valid JSON");
        }
    }

    #[test]
    fn non_ascii_names_survive_the_reader_intact() {
        // Raw UTF-8 bytes on the wire — the shape OBS actually sends (it does
        // not \u-escape by default). Umlauts, CJK, and an astral emoji all
        // cross the parser unmangled.
        for name in ["Szene Überblick", "配信画面", "Café — späti", "Go Live 🎥🔴"] {
            let frame = format!(
                r#"{{"op":5,"d":{{"eventType":"CurrentProgramSceneChanged","eventData":{{"sceneName":{}}}}}}}"#,
                json_string(name)
            );
            let mut c = ObsClient::new("");
            assert_eq!(
                c.on_message(&frame).events,
                vec![ObsEvent::Scene(name.into())],
                "name {name:?} must round-trip"
            );
        }
    }

    #[test]
    fn unicode_escapes_decode_including_surrogate_pairs() {
        // Escapes are assembled at runtime so this source stays ASCII and the
        // test provably exercises the \u path, not the raw-byte path.
        // BMP escape: u00dc decodes to Ü
        let bmp = concat!(r#"{"n":""#, "\\u00dcberblick", r#""}"#);
        let v = parse_json(bmp).unwrap();
        assert_eq!(json_str(&v, "n").as_deref(), Some("Überblick"));
        // Astral char as a JSON surrogate pair (how escaping encoders emit emoji):
        // 🎥 = U+1F3A5 (movie camera)
        let astral = concat!(r#"{"n":"live "#, "\\ud83c\\udfa5", r#" now"}"#);
        let v = parse_json(astral).unwrap();
        assert_eq!(json_str(&v, "n").as_deref(), Some("live \u{1F3A5} now"));
        // A lone surrogate half is tolerated as U+FFFD, never a corrupt string or a dropped frame.
        let v = parse_json(r#"{"n":"bad \ud83c half"}"#).unwrap();
        assert_eq!(json_str(&v, "n").as_deref(), Some("bad \u{fffd} half"));
    }

    #[test]
    fn non_ascii_names_round_trip_through_emit_and_reparse() {
        // The mute-hook path: an internationalized input name must survive
        // emit (json_string) → wire → reader, or `obs.mute.<name>` bus keys
        // and hook macros would misaddress the input.
        let mut c = ObsClient::new("");
        let f = c.set_scene("配信 — Überblick 🎬");
        let v = parse_json(&f).expect("emitted frame stays valid JSON");
        let name = json_get(&v, "d")
            .and_then(|d| json_get(d, "requestData"))
            .and_then(|rd| json_str(rd, "sceneName"));
        assert_eq!(name.as_deref(), Some("配信 — Überblick 🎬"));
    }

    #[test]
    fn nested_json_reader_handles_the_real_hello_shape() {
        // exercise objects-in-objects, the exact structure on_hello walks
        let v = parse_json(r#"{"op":0,"d":{"obsWebSocketVersion":"5.4.2","rpcVersion":1,"authentication":{"challenge":"abc","salt":"def"}}}"#).unwrap();
        let auth = json_get(&v, "d").and_then(|d| json_get(d, "authentication")).unwrap();
        assert_eq!(json_str(auth, "challenge").as_deref(), Some("abc"));
        assert_eq!(json_str(auth, "salt").as_deref(), Some("def"));
    }

    // ── Property harness: on_message is documented as a PURE message state
    // machine over hand-rolled JSON; fuzz the reader and differential-test its
    // field extraction against serde_json (a trusted reference). ────────────

    use proptest::prelude::*;

    /// Syntactically-nested-but-arbitrary JSON text, up to `depth` levels deep —
    /// exercises parse_obj/parse_arr recursion without caring what the shape
    /// means to on_message (most of it is unrecognized and inert by design).
    fn arb_json_text(depth: u32) -> BoxedStrategy<String> {
        let leaf = prop_oneof![
            Just("null".to_string()),
            Just("true".to_string()),
            Just("false".to_string()),
            any::<i32>().prop_map(|n| n.to_string()),
            "[A-Za-z0-9 ]{0,16}".prop_map(|s| json_string(&s)),
        ];
        leaf.prop_recursive(depth, 64, 6, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..5)
                    .prop_map(|v| format!("[{}]", v.join(","))),
                proptest::collection::vec(
                    ("[a-zA-Z]{1,8}".prop_map(|s| json_string(&s)), inner),
                    0..5
                )
                .prop_map(|pairs| {
                    let body: Vec<String> =
                        pairs.into_iter().map(|(k, v)| format!("{k}:{v}")).collect();
                    format!("{{{}}}", body.join(","))
                }),
            ]
        })
        .boxed()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]

        /// Arbitrary text (including non-ASCII and control characters) fed to
        /// on_message never panics. When the text isn't valid JSON at all (per
        /// our own reader, the same reader on_message uses internally), the
        /// documented contract holds: an empty Step comes back.
        #[test]
        fn on_message_never_panics_on_arbitrary_strings(s in ".{0,500}") {
            let mut c = ObsClient::new("pw");
            let step = c.on_message(&s); // must not panic
            if parse_json(&s).is_none() {
                prop_assert_eq!(step, Step::default(), "unparseable text must yield the empty Step");
            }
        }

        /// Deeply nested (but mostly meaningless) JSON never panics the reader's
        /// recursive descent, however deep or wide it goes.
        #[test]
        fn on_message_never_panics_on_deep_nested_json(text in arb_json_text(8)) {
            let mut c = ObsClient::new("pw");
            let _ = c.on_message(&text);
        }
    }

    /// One decoded scene-name character, produced either as raw ASCII, a
    /// `\uXXXX` BMP escape, a valid astral surrogate pair, or a lone surrogate
    /// half — the case our parser deliberately degrades (U+FFFD) instead of
    /// failing the whole frame.
    #[derive(Clone, Debug)]
    enum NamePiece {
        Ascii(String),
        BmpEscape(u32),
        SurrogatePair(u32, u32),
        LoneHigh(u32),
        LoneLow(u32),
    }

    fn arb_name_piece() -> impl Strategy<Value = NamePiece> {
        prop_oneof![
            "[A-Za-z0-9 ]{0,10}".prop_map(NamePiece::Ascii),
            (0x0020u32..=0xD7FFu32).prop_map(NamePiece::BmpEscape),
            (0xE000u32..=0xFFFDu32).prop_map(NamePiece::BmpEscape),
            (0xD800u32..=0xDBFFu32, 0xDC00u32..=0xDFFFu32)
                .prop_map(|(hi, lo)| NamePiece::SurrogatePair(hi, lo)),
            (0xD800u32..=0xDBFFu32).prop_map(NamePiece::LoneHigh),
            (0xDC00u32..=0xDFFFu32).prop_map(NamePiece::LoneLow),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(200))]

        /// DIFFERENTIAL: a CurrentProgramSceneChanged event's sceneName, run
        /// through on_message, must match what serde_json (trusted reference)
        /// extracts from the very same text — except for the lone-surrogate
        /// case, where serde_json rejects the frame outright but our parser is
        /// documented to tolerate it via U+FFFD. That gap is the expected
        /// divergence, not a bug.
        #[test]
        fn scene_name_extraction_matches_serde_or_is_the_documented_divergence(piece in arb_name_piece()) {
            let (literal, expected, is_lone_surrogate) = match &piece {
                NamePiece::Ascii(s) => (s.clone(), s.clone(), false),
                NamePiece::BmpEscape(cp) => {
                    let ch = char::from_u32(*cp).expect("BMP range excludes surrogates");
                    (format!("\\u{cp:04x}"), ch.to_string(), false)
                }
                NamePiece::SurrogatePair(hi, lo) => {
                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                    let ch = char::from_u32(cp).expect("valid surrogate pair decodes");
                    (format!("\\u{hi:04x}\\u{lo:04x}"), ch.to_string(), false)
                }
                NamePiece::LoneHigh(hi) => (format!("\\u{hi:04x}"), '\u{fffd}'.to_string(), true),
                NamePiece::LoneLow(lo) => (format!("\\u{lo:04x}"), '\u{fffd}'.to_string(), true),
            };
            let text = format!(
                r#"{{"op":5,"d":{{"eventType":"CurrentProgramSceneChanged","eventData":{{"sceneName":"{literal}"}}}}}}"#
            );

            let mut c = ObsClient::new("");
            let step = c.on_message(&text); // must not panic
            prop_assert_eq!(step.events, vec![ObsEvent::Scene(expected.clone())]);

            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(v) => {
                    let serde_name = v.get("d")
                        .and_then(|d| d.get("eventData"))
                        .and_then(|e| e.get("sceneName"))
                        .and_then(|n| n.as_str());
                    if !is_lone_surrogate {
                        prop_assert_eq!(serde_name, Some(expected.as_str()));
                    }
                    // else: serde_json happened to accept it too (impl-defined for
                    // lone surrogates) — no requirement to agree with our tolerant
                    // U+FFFD substitution in that case.
                }
                Err(_) => {
                    prop_assert!(is_lone_surrogate, "serde_json should only reject the lone-surrogate case here");
                }
            }
        }

        /// DIFFERENTIAL: op-code dispatch and event/requestType → ObsEvent
        /// mapping, cross-checked field-by-field against serde_json reading the
        /// SAME well-formed JSON text (built by serde_json::json!, not our own
        /// writer, so this doesn't just check the parser against itself).
        #[test]
        fn on_message_dispatch_matches_serde_extracted_fields(
            op in prop_oneof![Just(0u64), Just(2u64), Just(5u64), Just(7u64), 8u64..20u64],
            kind in prop_oneof![
                Just("StreamStateChanged".to_string()),
                Just("RecordStateChanged".to_string()),
                Just("CurrentProgramSceneChanged".to_string()),
                Just("InputMuteStateChanged".to_string()),
                Just("GetStreamStatus".to_string()),
                Just("GetRecordStatus".to_string()),
                Just("GetCurrentProgramScene".to_string()),
                "[A-Za-z]{1,12}",
            ],
            active in any::<bool>(),
            name in "[A-Za-z0-9 _-]{0,16}",
        ) {
            let inner = match kind.as_str() {
                "StreamStateChanged" | "GetStreamStatus" | "RecordStateChanged" | "GetRecordStatus" =>
                    serde_json::json!({ "outputActive": active }),
                "CurrentProgramSceneChanged" | "GetCurrentProgramScene" =>
                    serde_json::json!({ "sceneName": name, "currentProgramSceneName": name }),
                "InputMuteStateChanged" =>
                    serde_json::json!({ "inputName": name, "inputMuted": active }),
                _ => serde_json::json!({ "outputActive": active, "sceneName": name }),
            };
            // Both `eventType`/`eventData` (op 5) and `requestType`/`responseData` (op 7)
            // keys are always present — json! keys can't be dynamic, and the extra pair
            // is simply ignored by whichever branch on_message doesn't take, so one
            // shape covers every op value under test.
            let text = serde_json::json!({
                "op": op,
                "d": {
                    "rpcVersion": 1,
                    "requestId": "x",
                    "eventType": kind,
                    "eventData": inner,
                    "requestType": kind,
                    "responseData": inner,
                }
            }).to_string();

            let mut c = ObsClient::new("");
            let step = c.on_message(&text); // must not panic on any op/kind combo

            // Independent oracle: what the mapping SHOULD produce, read from the
            // same well-formed text through serde_json instead of our own reader.
            let v: serde_json::Value = serde_json::from_str(&text).expect("json! output is always valid JSON");
            let d = &v["d"];
            let expected: Vec<ObsEvent> = if op == 5 {
                match kind.as_str() {
                    "StreamStateChanged" => vec![ObsEvent::Streaming(d["eventData"]["outputActive"].as_bool().unwrap())],
                    "RecordStateChanged" => vec![ObsEvent::Recording(d["eventData"]["outputActive"].as_bool().unwrap())],
                    "CurrentProgramSceneChanged" => vec![ObsEvent::Scene(d["eventData"]["sceneName"].as_str().unwrap().to_string())],
                    "InputMuteStateChanged" => vec![ObsEvent::InputMute {
                        name: d["eventData"]["inputName"].as_str().unwrap().to_string(),
                        muted: d["eventData"]["inputMuted"].as_bool().unwrap(),
                    }],
                    _ => vec![],
                }
            } else if op == 7 {
                match kind.as_str() {
                    "GetStreamStatus" => vec![ObsEvent::Streaming(d["responseData"]["outputActive"].as_bool().unwrap())],
                    "GetRecordStatus" => vec![ObsEvent::Recording(d["responseData"]["outputActive"].as_bool().unwrap())],
                    "GetCurrentProgramScene" => vec![ObsEvent::Scene(d["responseData"]["currentProgramSceneName"].as_str().unwrap().to_string())],
                    _ => vec![],
                }
            } else {
                vec![]
            };

            prop_assert_eq!(step.events, expected);
        }
    }

    #[test]
    fn hex4_rejects_non_hex_signs_whitespace_and_short_inputs() {
        for bad in [
            "+123", "-123", " 123", "123 ", "12 3", "", "1", "12", "123", "123g", "zzzz",
            "0x12", "éé",
        ] {
            let mut i = 0;
            assert_eq!(hex4(bad.as_bytes(), &mut i), None, "accepted {bad:?}");
            assert_eq!(i, 0, "must not advance cursor on failure for {bad:?}");
        }
        let mut overflow = usize::MAX;
        assert_eq!(hex4(b"1234", &mut overflow), None);
    }

    #[test]
    fn hex4_decodes_valid_lower_upper_and_stops_at_four_digits() {
        for (input, expected, consumed) in [
            ("0000", 0x0000, 4),
            ("00dc", 0x00DC, 4),
            ("00DC", 0x00DC, 4),
            ("aBcD", 0xABCD, 4),
            ("ffff", 0xFFFF, 4),
            ("FFFF", 0xFFFF, 4),
            ("12345", 0x1234, 4),
        ] {
            let mut i = 0;
            assert_eq!(hex4(input.as_bytes(), &mut i), Some(expected), "input {input:?}");
            assert_eq!(i, consumed, "cursor after {input:?}");
        }
    }

    #[test]
    fn json_u64_edge_cases() {
        let obj = |n: f64| Json::Obj(vec![("op".into(), Json::Num(n))]);

        assert_eq!(json_u64(&obj(0.0), "op"), Some(0));
        assert_eq!(json_u64(&obj(-0.0), "op"), Some(0));
        assert_eq!(json_u64(&obj(7.0), "op"), Some(7));
        assert_eq!(json_u64(&obj(9_007_199_254_740_992.0), "op"), Some(9_007_199_254_740_992));
        // Largest IEEE-754 f64 strictly less than 2^64 (2^64 - 2048)
        assert_eq!(
            json_u64(&obj(18_446_744_073_709_549_568.0_f64), "op"),
            Some(18_446_744_073_709_549_568)
        );

        assert_eq!(json_u64(&obj(-1.0), "op"), None);
        assert_eq!(json_u64(&obj(1.5), "op"), None);
        assert_eq!(json_u64(&obj(0.0001), "op"), None);
        assert_eq!(json_u64(&obj(f64::NAN), "op"), None);
        assert_eq!(json_u64(&obj(f64::INFINITY), "op"), None);
        assert_eq!(json_u64(&obj(f64::NEG_INFINITY), "op"), None);
        assert_eq!(json_u64(&obj(18_446_744_073_709_551_616.0), "op"), None);
        // u64::MAX as f64 rounds UP to 2^64 in IEEE-754, so it must be rejected
        assert_eq!(json_u64(&obj(u64::MAX as f64), "op"), None);
        assert_eq!(json_u64(&obj(1e20), "op"), None);

        assert_eq!(
            json_u64(&Json::Obj(vec![("op".into(), Json::Str("1".into()))]), "op"),
            None
        );
        assert_eq!(json_u64(&Json::Obj(vec![]), "op"), None);
    }
}
