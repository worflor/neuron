// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Sharing a creation: one saved effect or one spectrum as a self-contained code or file.
//!
//! Four layers, each knowing only its own job (docs/briefs/SHARING.md §20):
//!
//! ```text
//! carrier (paste code / .neuronshare file / legacy effect TOML)
//!     → bounded frame and integrity check → codec → strict JSON
//!     → typed, validated creation → prepare → keep (never overwrites)
//! ```
//!
//! A code is `neuron-share:v1:` plus unpadded base64url of a 64-byte header and a body. The header
//! carries magic, version, representation, codec, both lengths, the decoded body's SHA-256 and a
//! digest over the header and encoded body, so damage is found before anything is inflated. The
//! codec is chosen automatically (plain or deflate, whichever is smaller); nobody picks one.
//!
//! Decoding never touches the run root, a device or the runtime. Nothing received is applied:
//! [`keep`] adds a copy to the saved-effects shelf under a free name, and identical content is
//! recognised and left alone. A field this build doesn't know fails the decode instead of being
//! dropped, so a creation from a newer neuron is refused whole, never half-understood.

use crate::pattern::LayerDef;
use crate::spectrum::Spectrum;
use crate::user_effects::UserEffect;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The envelope schema this build writes and reads.
pub const FORMAT: u32 = 1;
/// The paste-code prefix; the version in it is the framing's, the envelope carries its own.
pub const CODE_PREFIX: &str = "neuron-share:v1:";
/// The extension of a share file.
pub const FILE_EXTENSION: &str = "neuronshare";
/// A code longer than this is offered as a file instead: chat clients and people both cope badly.
pub const CODE_COMFORT_CHARS: usize = 1800;
/// A share link is this plus the code. The page there is `packaging/web/share/index.html`.
pub const LINK_BASE: &str = "https://woflo.dev/neuron/share/#";

const MAGIC: [u8; 4] = *b"NSHR";
const FRAME_VERSION: u8 = 1;
const REPR_JSON: u8 = 1;
const CODEC_PLAIN: u8 = 0;
const CODEC_DEFLATE: u8 = 1;
const HEADER_LEN: usize = 64;

/// Resource ceilings, enforced before allocation and during inflation.
const MAX_DECODED: usize = 1 << 20;
/// Maximum UTF-8 input size across share carriers.
pub const MAX_INPUT_BYTES: usize = 4 * MAX_DECODED;
const MAX_COMPRESSED: usize = 256 << 10;
const MAX_DEPTH: usize = 32;
const MAX_URL_UNESCAPE_PASSES: usize = 4;
const MAX_LAYERS: usize = 128;
const MAX_NAME_CHARS: usize = 128;
const MAX_CREDIT_CHARS: usize = 128;
const MAX_NOTE_CHARS: usize = 512;
const MAX_TAGS: usize = 16;
const MAX_TAG_CHARS: usize = 32;

/// Why a share couldn't be read or kept. Every variant is a complete sentence's worth of cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareError {
    /// Not a share at all, or damaged on the way (truncated, edited, mangled by a chat client).
    Unreadable(String),
    /// Readable, but made by a newer neuron (a format, kind or field this build doesn't know).
    NeedsNewer(String),
    /// Readable, but bigger than a share may be.
    TooLarge(String),
    /// Readable, but what it describes isn't valid here.
    Invalid(String),
    /// Couldn't write the kept copy.
    Store(String),
}

impl std::fmt::Display for ShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShareError::Unreadable(why) => write!(f, "couldn't read this share: {why}"),
            ShareError::NeedsNewer(why) => write!(f, "this share needs a newer neuron: {why}"),
            ShareError::TooLarge(why) => write!(f, "this share is too large: {why}"),
            ShareError::Invalid(why) => write!(f, "this share isn't valid: {why}"),
            ShareError::Store(why) => write!(f, "couldn't keep this share: {why}"),
        }
    }
}

impl std::error::Error for ShareError {}

/// What a share carries.
#[derive(Clone, Debug, PartialEq)]
pub enum Creation {
    /// A saved effect: its name, tags and layer stack.
    Effect(UserEffect),
    /// A whole colour source: stops, interpolation, motion and sequence.
    Spectrum { name: String, spectrum: Spectrum },
}

impl Creation {
    /// `effect` or `spectrum`, as the envelope names it.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Creation::Effect(_) => "effect",
            Creation::Spectrum { .. } => "spectrum",
        }
    }

    /// The creation's display name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Creation::Effect(e) => &e.name,
            Creation::Spectrum { name, .. } => name,
        }
    }
}

/// A decoded share: the creation and the optional words that travel with it. `credit` and `note`
/// are whatever the sender typed; nothing verifies them.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    pub creation: Creation,
    pub credit: Option<String>,
    pub note: Option<String>,
}

/// The wire envelope. `payload` is read into its typed form only once `kind` is known, and checked
/// for fields the typed form would have dropped.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: u32,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    payload: Value,
}

#[derive(Serialize, Deserialize)]
struct SpectrumPayload {
    name: String,
    spectrum: Spectrum,
}

/// The behaviour a share carries, for identity: what it does, never what it's called. Two shares
/// with the same content id paint the same thing.
#[must_use]
pub fn content_id(creation: &Creation) -> String {
    let behaviour = match creation {
        Creation::Effect(e) => serde_json::to_vec(&portable_layers(&e.layers)),
        Creation::Spectrum { spectrum, .. } => serde_json::to_vec(spectrum),
    }
    .unwrap_or_default();
    let digest = Sha256::digest(&behaviour);
    hex(&digest[..12])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A layer as it travels: without its local instance id, which only means something in the stack
/// it came from.
fn portable_layers(layers: &[LayerDef]) -> Vec<LayerDef> {
    layers.iter().map(|l| LayerDef { id: None, ..l.clone() }).collect()
}

/// A character that changes how text around it reads without showing itself: controls, direction
/// overrides and isolates, zero-width joiners and marks. Words that travel in a share can't hold
/// them, so a name or credit always reads as it looks.
#[must_use]
pub fn hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{061c}' | '\u{feff}' | '\u{00ad}')
}

/// Whether `text` holds a [`hidden_char`] (a line break counts only when `lines` is false). A zero-width
/// joiner between two pictographs is allowed: it is how an emoji like 👩‍💻 is built, and it shows.
#[must_use]
pub fn holds_hidden(text: &str, lines: bool) -> bool {
    let pictograph = |c: Option<char>| c.is_some_and(|c| c >= '\u{2190}' && !hidden_char(c));
    let chars: Vec<char> = text.chars().collect();
    chars.iter().enumerate().any(|(i, &c)| match c {
        '\n' if lines => false,
        '\u{200d}' => !(pictograph(i.checked_sub(1).map(|j| chars[j])) && pictograph(chars.get(i + 1).copied())),
        c => hidden_char(c),
    })
}

/// Text a share carries, trimmed and bounded. Only a note may run over more than one line.
fn bounded_text(field: &str, value: Option<&str>, max: usize) -> Result<Option<String>, ShareError> {
    let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else { return Ok(None) };
    if v.chars().count() > max {
        return Err(ShareError::TooLarge(format!("the {field} is over {max} characters")));
    }
    if holds_hidden(v, field == "note") {
        return Err(ShareError::Invalid(format!("the {field} holds hidden or control characters")));
    }
    Ok(Some(v.to_string()))
}

/// Check a creation is one this build can paint, within a share's limits.
fn validate(creation: &Creation) -> Result<(), ShareError> {
    let name = creation.name().trim();
    if name.is_empty() {
        return Err(ShareError::Invalid("it has no name".into()));
    }
    bounded_text("name", Some(name), MAX_NAME_CHARS)?;
    let layers: Vec<LayerDef> = match creation {
        Creation::Effect(e) => {
            if e.tags.len() > MAX_TAGS {
                return Err(ShareError::TooLarge(format!("{} tags (at most {MAX_TAGS})", e.tags.len())));
            }
            for tag in &e.tags {
                bounded_text("tag", Some(tag), MAX_TAG_CHARS)?;
            }
            if e.layers.len() > MAX_LAYERS {
                return Err(ShareError::TooLarge(format!("{} layers (at most {MAX_LAYERS})", e.layers.len())));
            }
            e.layers.clone()
        }
        // A spectrum is judged the way the stack would judge it: on a plain layer.
        Creation::Spectrum { spectrum, .. } => {
            vec![LayerDef { pattern: "uniform".into(), spectrum: spectrum.clone(), ..LayerDef::default() }]
        }
    };
    if layers.is_empty() {
        return Err(ShareError::Invalid("an effect needs at least one layer".into()));
    }
    let issues = crate::layers::check_stack(&layers);
    if crate::authoring::has_errors(&issues) {
        let why = issues.iter().map(|i| i.message.as_str()).collect::<Vec<_>>().join("; ");
        return Err(ShareError::Invalid(why));
    }
    Ok(())
}

// ── strict JSON ────────────────────────────────────────────────────────────────────────────────

/// JSON read with the rules a share needs that serde_json's defaults don't give: a duplicate key is
/// an error (two readers could each keep a different one), and nesting is bounded.
fn strict_json(text: &str) -> Result<Value, serde_json::Error> {
    struct Strict(Value);
    struct Visit(usize);
    impl<'de> serde::de::DeserializeSeed<'de> for Visit {
        type Value = Strict;
        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Strict, D::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> serde::de::Visitor<'de> for Visit {
        type Value = Strict;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Strict, E> { Ok(Strict(Value::Bool(v))) }
        fn visit_i64<E>(self, v: i64) -> Result<Strict, E> { Ok(Strict(Value::from(v))) }
        fn visit_u64<E>(self, v: u64) -> Result<Strict, E> { Ok(Strict(Value::from(v))) }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Strict, E> {
            serde_json::Number::from_f64(v).map(|n| Strict(Value::Number(n))).ok_or_else(|| E::custom("a number that isn't finite"))
        }
        fn visit_str<E>(self, v: &str) -> Result<Strict, E> { Ok(Strict(Value::String(v.to_string()))) }
        fn visit_string<E>(self, v: String) -> Result<Strict, E> { Ok(Strict(Value::String(v))) }
        fn visit_unit<E>(self) -> Result<Strict, E> { Ok(Strict(Value::Null)) }
        fn visit_none<E>(self) -> Result<Strict, E> { Ok(Strict(Value::Null)) }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Strict, A::Error> {
            if self.0 >= MAX_DEPTH {
                return Err(serde::de::Error::custom("nested too deeply"));
            }
            let mut out = Vec::new();
            while let Some(Strict(v)) = seq.next_element_seed(Visit(self.0 + 1))? {
                out.push(v);
            }
            Ok(Strict(Value::Array(out)))
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Strict, A::Error> {
            if self.0 >= MAX_DEPTH {
                return Err(serde::de::Error::custom("nested too deeply"));
            }
            let mut out = serde_json::Map::new();
            while let Some(key) = map.next_key::<String>()? {
                let Strict(v) = map.next_value_seed(Visit(self.0 + 1))?;
                if out.insert(key.clone(), v).is_some() {
                    return Err(serde::de::Error::custom(format!("the key '{key}' appears twice")));
                }
            }
            Ok(Strict(Value::Object(out)))
        }
    }
    let mut de = serde_json::Deserializer::from_str(text);
    let Strict(v) = serde::de::DeserializeSeed::deserialize(Visit(0), &mut de)?;
    de.end()?;
    Ok(v)
}

/// Fields present in `input` that a typed round trip lost: what this build would silently drop.
/// A key whose value is empty (null, "", [], {}) counts as present-and-default, not unknown.
fn lost_fields(input: &Value, back: &Value, path: &str, out: &mut Vec<String>) {
    match (input, back) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in a {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                match b.get(k) {
                    Some(bv) => lost_fields(v, bv, &p, out),
                    None => {
                        let empty = match v {
                            Value::Null => true,
                            Value::String(s) => s.is_empty(),
                            Value::Array(a) => a.is_empty(),
                            Value::Object(o) => o.is_empty(),
                            _ => false,
                        };
                        if !empty {
                            out.push(p);
                        }
                    }
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for (i, (x, y)) in a.iter().zip(b).enumerate() {
                lost_fields(x, y, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

fn typed<T: serde::de::DeserializeOwned + Serialize>(payload: &Value) -> Result<T, ShareError> {
    let parsed: T = serde_json::from_value(payload.clone()).map_err(|e| ShareError::Invalid(e.to_string()))?;
    let back = serde_json::to_value(&parsed).map_err(|e| ShareError::Invalid(e.to_string()))?;
    let mut lost = Vec::new();
    lost_fields(payload, &back, "", &mut lost);
    if !lost.is_empty() {
        return Err(ShareError::NeedsNewer(format!("it uses {}", lost.join(", "))));
    }
    Ok(parsed)
}

fn check_keys(value: &Value, allowed: &[&str], path: &str) -> Result<(), ShareError> {
    if let Some(key) = value.as_object().and_then(|fields| fields.keys().find(|key| !allowed.contains(&key.as_str()))) {
        return Err(ShareError::NeedsNewer(format!("it uses {path}{key}")));
    }
    Ok(())
}

fn check_palette_fields(value: &Value, path: &str, frame: bool) -> Result<(), ShareError> {
    let allowed = if frame {
        &["stops", "motion", "speed", "depth", "chaos", "interp", "hold", "fade", "ease"][..]
    } else {
        &["stops", "motion", "speed", "depth", "chaos", "interp", "play", "seq"][..]
    };
    check_keys(value, allowed, path)?;
    for (key, tags) in [
        ("play", &["once", "loop", "pingpong", "ping-pong"][..]),
        ("motion", &["hold", "drift", "cycle", "breathe", "flow"][..]),
        ("interp", &["rgb", "hsv", "oklab"][..]),
        ("ease", &["linear", "smooth", "snap"][..]),
    ] {
        if let Some(tag) = value.get(key).and_then(Value::as_str) {
            if !tags.iter().any(|known| known.eq_ignore_ascii_case(tag)) {
                return Err(ShareError::NeedsNewer(format!("it uses {path}{key} = {tag:?}")));
            }
        }
    }
    if let Some(stops) = value.get("stops").and_then(Value::as_array) {
        for (index, stop) in stops.iter().enumerate() {
            check_keys(stop, &["col", "at"], &format!("{path}stops[{index}]."))?;
        }
    }
    Ok(())
}

fn check_spectrum_fields(value: &Value, path: &str) -> Result<(), ShareError> {
    check_palette_fields(value, path, false)?;
    if let Some(frames) = value.get("seq").and_then(Value::as_array) {
        for (index, frame) in frames.iter().enumerate() {
            check_palette_fields(frame, &format!("{path}seq[{index}]."), true)?;
        }
    }
    Ok(())
}

fn check_effect_fields(value: &Value) -> Result<(), ShareError> {
    check_keys(value, &["name", "tags", "layers", "origin", "credit"], "")?;
    if let Some(layers) = value.get("layers").and_then(Value::as_array) {
        for (index, layer) in layers.iter().enumerate() {
            let path = format!("layers[{index}].");
            check_keys(layer, &[
                "id", "pattern", "params", "spectrum", "region", "blend", "opacity",
                "enabled", "duck", "frame", "attachment", "boundary",
            ], &path)?;
            if let Some(spectrum) = layer.get("spectrum") {
                check_spectrum_fields(spectrum, &format!("{path}spectrum."))?;
            }
        }
    }
    Ok(())
}

fn from_envelope_json(text: &str) -> Result<Share, ShareError> {
    from_envelope(strict_json(text).map_err(|e| ShareError::Unreadable(e.to_string()))?)
}

fn from_envelope(value: Value) -> Result<Share, ShareError> {
    let env: Envelope = serde_json::from_value(value).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("unknown field") {
            ShareError::NeedsNewer(msg)
        } else {
            ShareError::Unreadable(msg)
        }
    })?;
    if env.format != FORMAT {
        return Err(if env.format > FORMAT {
            ShareError::NeedsNewer(format!("format {}", env.format))
        } else {
            ShareError::Unreadable(format!("format {}", env.format))
        });
    }
    let creation = match env.kind.as_str() {
        "effect" => {
            check_effect_fields(&env.payload)?;
            let mut e: UserEffect = typed(&env.payload)?;
            e.layers = portable_layers(&e.layers);
            // provenance is the receiver's to record, never the sender's to claim
            e.origin = None;
            e.credit = None;
            Creation::Effect(e)
        }
        "spectrum" => {
            check_keys(&env.payload, &["name", "spectrum"], "payload.")?;
            if let Some(spectrum) = env.payload.get("spectrum") {
                check_spectrum_fields(spectrum, "spectrum.")?;
            }
            let s: SpectrumPayload = typed(&env.payload)?;
            Creation::Spectrum { name: s.name, spectrum: s.spectrum }
        }
        other => return Err(ShareError::NeedsNewer(format!("a '{other}' share"))),
    };
    validate(&creation)?;
    Ok(Share {
        creation,
        credit: bounded_text("credit", env.credit.as_deref(), MAX_CREDIT_CHARS)?,
        note: bounded_text("note", env.note.as_deref(), MAX_NOTE_CHARS)?,
    })
}

/// The share as its readable envelope: what a `.neuronshare` file holds.
pub fn to_file_text(share: &Share) -> Result<String, ShareError> {
    validate(&share.creation)?;
    let payload = match &share.creation {
        Creation::Effect(e) => serde_json::to_value(UserEffect {
            layers: portable_layers(&e.layers),
            origin: None,
            credit: None,
            ..e.clone()
        }),
        Creation::Spectrum { name, spectrum } => {
            serde_json::to_value(SpectrumPayload { name: name.clone(), spectrum: spectrum.clone() })
        }
    }
    .map_err(|e| ShareError::Invalid(e.to_string()))?;
    let env = Envelope {
        format: FORMAT,
        kind: share.creation.kind().into(),
        credit: bounded_text("credit", share.credit.as_deref(), MAX_CREDIT_CHARS)?,
        note: bounded_text("note", share.note.as_deref(), MAX_NOTE_CHARS)?,
        payload,
    };
    serde_json::to_string_pretty(&env).map_err(|e| ShareError::Invalid(e.to_string()))
}

// ── framing ────────────────────────────────────────────────────────────────────────────────────

fn frame(body: &[u8], decoded: &[u8], codec: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&[FRAME_VERSION, REPR_JSON, codec, 0]);
    out.extend_from_slice(&(decoded.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&Sha256::digest(decoded));
    let mut h = Sha256::new();
    h.update(&out[..48]);
    h.update(body);
    out.extend_from_slice(&h.finalize()[..16]);
    out.extend_from_slice(body);
    out
}

fn deflate(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = e.write_all(bytes);
    e.finish().unwrap_or_default()
}

/// Inflate at most `expected` bytes, refusing a stream that ends early, runs long or leaves data.
fn inflate(body: &[u8], expected: usize) -> Result<Vec<u8>, ShareError> {
    use std::io::Read;
    let mut d = flate2::read::DeflateDecoder::new(body);
    let mut out = Vec::with_capacity(expected);
    (&mut d)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| ShareError::Unreadable(format!("the compressed body is damaged ({e})")))?;
    if out.len() != expected {
        return Err(ShareError::Unreadable("the body isn't the length its header says".into()));
    }
    if d.total_in() as usize != body.len() {
        return Err(ShareError::Unreadable("bytes after the compressed body".into()));
    }
    Ok(out)
}

fn unframe(bytes: &[u8]) -> Result<Vec<u8>, ShareError> {
    if bytes.len() < HEADER_LEN {
        return Err(ShareError::Unreadable("it's cut short".into()));
    }
    if bytes[..4] != MAGIC {
        return Err(ShareError::Unreadable("it isn't a neuron share".into()));
    }
    let (version, repr, codec, flags) = (bytes[4], bytes[5], bytes[6], bytes[7]);
    if version != FRAME_VERSION || repr != REPR_JSON || flags != 0 || codec > CODEC_DEFLATE {
        return Err(ShareError::NeedsNewer("its framing".into()));
    }
    let decoded_len = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")) as usize;
    let body_len = u32::from_le_bytes(bytes[12..16].try_into().expect("4 bytes")) as usize;
    if decoded_len > MAX_DECODED || (codec == CODEC_DEFLATE && body_len > MAX_COMPRESSED) || body_len > MAX_DECODED {
        return Err(ShareError::TooLarge(format!("{decoded_len} bytes")));
    }
    if bytes.len() != HEADER_LEN + body_len {
        return Err(ShareError::Unreadable(if bytes.len() < HEADER_LEN + body_len {
            "it's cut short".into()
        } else {
            "bytes after its end".into()
        }));
    }
    let body = &bytes[HEADER_LEN..];
    let mut h = Sha256::new();
    h.update(&bytes[..48]);
    h.update(body);
    if h.finalize()[..16] != bytes[48..64] {
        return Err(ShareError::Unreadable("it was changed or damaged on the way".into()));
    }
    let decoded = match codec {
        CODEC_PLAIN if body_len == decoded_len => body.to_vec(),
        CODEC_PLAIN => return Err(ShareError::Unreadable("the body isn't the length its header says".into())),
        _ => inflate(body, decoded_len)?,
    };
    if Sha256::digest(&decoded)[..] != bytes[16..48] {
        return Err(ShareError::Unreadable("its content doesn't match its digest".into()));
    }
    Ok(decoded)
}

/// The share as a paste code. The codec is whichever of plain and deflate is smaller.
pub fn to_code(share: &Share) -> Result<String, ShareError> {
    use base64::Engine;
    let text = to_file_text(share)?;
    let value = strict_json(&text).map_err(|e| ShareError::Invalid(e.to_string()))?;
    let compact = serde_json::to_vec(&value).map_err(|e| ShareError::Invalid(e.to_string()))?;
    if compact.len() > MAX_DECODED {
        return Err(ShareError::TooLarge(format!("{} bytes", compact.len())));
    }
    let squeezed = deflate(&compact);
    let framed = if squeezed.len() < compact.len() && squeezed.len() <= MAX_COMPRESSED {
        frame(&squeezed, &compact, CODEC_DEFLATE)
    } else {
        frame(&compact, &compact, CODEC_PLAIN)
    };
    Ok(format!("{CODE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(framed)))
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Whether `text` carries a share code, as written or escaped by a URL: the cheap test before
/// [`decode`] is worth running on text nobody said was a share (a clipboard, a launch argument).
#[must_use]
pub fn holds_share(text: &str) -> bool {
    text.contains(CODE_PREFIX) || find_ascii_ignore_case(text, "neuron-share%").is_some()
}

/// The share as a link: the static page at [`LINK_BASE`] decodes the code after `#` in the browser,
/// so someone without neuron still sees the look, and the code never reaches a server (a fragment
/// isn't sent with the request). Pasted into neuron, a link reads like its code.
pub fn to_link(share: &Share) -> Result<String, ShareError> {
    Ok(format!("{LINK_BASE}{}", to_code(share)?))
}

/// `%XX` escapes undone once, returning `None` if nothing changed. Anything that isn't a valid
/// escape is kept as written.
fn unescape_url(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut changed = false;
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                changed = true;
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    if !changed {
        return None;
    }
    Some(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Iteratively decode at most [`MAX_URL_UNESCAPE_PASSES`] URL-encoding layers starting at the first
/// `neuron-share%` marker, avoiding quadratic whole-input recursion on crafted `%25...` inputs.
fn unescape_share_code(input: &str) -> Option<String> {
    let start = find_ascii_ignore_case(input, "neuron-share%")?;
    let mut current = std::borrow::Cow::Borrowed(&input[start..]);
    for _ in 0..MAX_URL_UNESCAPE_PASSES {
        let next = unescape_url(&current)?;
        if next.contains(CODE_PREFIX) {
            return Some(next);
        }
        if find_ascii_ignore_case(&next, "neuron-share%").is_none() {
            break;
        }
        current = std::borrow::Cow::Owned(next);
    }
    None
}

// ── the inbox ──────────────────────────────────────────────────────────────────────────────────

/// Where a share opened from outside (a `neuron://` link, a double-clicked file) waits for the
/// running app. Each entry is one file, written whole before it is visible.
fn inbox_dir() -> std::path::PathBuf {
    crate::runroot::run_root().join("inbox")
}

/// How long an entry waits: past this, whoever opened it has moved on, and it is dropped unseen.
const INBOX_FRESH: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_INBOX_FILES: usize = 32;
const MAX_INBOX_BYTES: u64 = 16 * 1024 * 1024;

/// Read a complete text carrier with the same byte limit used by [`decode`].
pub fn read_text(input: impl std::io::Read) -> Result<String, ShareError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    input.take(MAX_INPUT_BYTES as u64 + 1).read_to_end(&mut bytes)
        .map_err(|e| ShareError::Unreadable(e.to_string()))?;
    check_input_size(bytes.len())?;
    String::from_utf8(bytes).map_err(|_| ShareError::Unreadable("its text isn't UTF-8".into()))
}

fn check_input_size(len: usize) -> Result<(), ShareError> {
    if len > MAX_INPUT_BYTES {
        return Err(ShareError::TooLarge(format!("more than {MAX_INPUT_BYTES} bytes of input")));
    }
    Ok(())
}

/// Leave what was opened for the running app to show. Text that reads as a share is accepted, and so
/// is a code that doesn't (damaged on the way), so the app can say why; anything else is refused.
/// The inbox is a doorway, never a store: entries are taken once and go stale in two minutes.
pub fn post_to_inbox(text: &str) -> Result<(), ShareError> {
    check_input_size(text.len())?;
    if !holds_share(text) {
        decode(text)?;
    }
    write_inbox(text)
}

/// Leave a `.neuronshare` file's contents for the running app, whether or not they read: the file
/// was opened as a share, so one that is damaged or from a newer neuron still reaches the app, which
/// says why it can't be shown.
pub fn post_file_to_inbox(text: &str) -> Result<(), ShareError> {
    check_input_size(text.len())?;
    write_inbox(text)
}

fn prune_inbox_for(incoming_bytes: u64) {
    let mut live: Vec<(std::path::PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for path in inbox_entries() {
        let keep = std::fs::metadata(&path).ok().filter(|meta| {
            meta.len() <= MAX_INPUT_BYTES as u64
                && meta.modified().ok().is_some_and(|at| at.elapsed().is_ok_and(|age| age <= INBOX_FRESH))
        });
        match keep {
            Some(meta) => {
                total_bytes = total_bytes.saturating_add(meta.len());
                live.push((path, meta.len()));
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let mut live = live.into_iter();
    let mut count = live.len();
    while count >= MAX_INBOX_FILES || total_bytes.saturating_add(incoming_bytes) > MAX_INBOX_BYTES {
        let Some((oldest, size)) = live.next() else { break };
        let _ = std::fs::remove_file(oldest);
        count -= 1;
        total_bytes = total_bytes.saturating_sub(size);
    }
}

fn write_inbox(text: &str) -> Result<(), ShareError> {
    let dir = inbox_dir();
    std::fs::create_dir_all(&dir).map_err(|e| ShareError::Store(format!("{}: {e}", dir.display())))?;
    prune_inbox_for(text.len() as u64);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let path = dir.join(format!("{stamp:032}-{}.share", std::process::id()));
    crate::salvage::atomic_write(&path, text.as_bytes()).map_err(|e| ShareError::Store(e.to_string()))
}

fn inbox_entries() -> Vec<std::path::PathBuf> {
    let Ok(read) = std::fs::read_dir(inbox_dir()) else { return Vec::new() };
    let mut entries: Vec<std::path::PathBuf> =
        read.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "share")).collect();
    entries.sort_unstable();
    entries
}

fn read_inbox_entry(path: &std::path::Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.len() > MAX_INPUT_BYTES as u64
        || metadata.modified().ok()?.elapsed().is_ok_and(|age| age > INBOX_FRESH)
    {
        return None;
    }
    read_text(std::fs::File::open(path).ok()?).ok()
}

/// Take the newest valid share, or the newest readable entry's error when no share is valid.
#[must_use]
pub fn take_latest_inbox() -> Option<Result<Share, ShareError>> {
    let mut latest = None;
    let mut newest_error = None;
    for path in inbox_entries().into_iter().rev() {
        if latest.is_none() {
            if let Some(text) = read_inbox_entry(&path) {
                match decode(&text) {
                    Ok(share) => latest = Some(Ok(share)),
                    Err(error) if newest_error.is_none() => newest_error = Some(error),
                    Err(_) => {}
                }
            }
        }
        let _ = std::fs::remove_file(path);
    }
    latest.or_else(|| newest_error.map(Err))
}

/// Take everything waiting in the inbox, oldest first. A repeat counts at its latest posting.
#[must_use]
pub fn take_inbox() -> Vec<String> {
    let mut latest = std::collections::HashMap::new();
    for (position, path) in inbox_entries().into_iter().enumerate() {
        if let Some(text) = read_inbox_entry(&path) {
            latest.insert(text, position);
        }
        let _ = std::fs::remove_file(path);
    }
    let mut entries: Vec<_> = latest.into_iter().collect();
    entries.sort_unstable_by_key(|&(_, position)| position);
    entries.into_iter().map(|(text, _)| text).collect()
}

/// Read a share from whatever was pasted or opened: a code (also inside surrounding chat text), a
/// `.neuronshare` file's JSON, or a saved-effect TOML bundle from `light saved export`.
pub fn decode(input: &str) -> Result<Share, ShareError> {
    check_input_size(input.len())?;
    let trimmed = input.trim_start_matches('\u{feff}').trim();
    let json_error = if trimmed.starts_with('{') {
        match strict_json(trimmed) {
            Ok(value) => return from_envelope(value),
            Err(error) if error.is_data() => return Err(ShareError::Unreadable(error.to_string())),
            Err(error) => Some(error),
        }
    } else {
        None
    };
    let unescaped = if input.contains(CODE_PREFIX) {
        None
    } else {
        unescape_share_code(input)
    };
    let code_source = unescaped.as_deref().unwrap_or(input);
    if let Some(at) = code_source.find(CODE_PREFIX) {
        use base64::Engine;
        let rest = &code_source[at + CODE_PREFIX.len()..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap_or(rest.len());
        let token = &rest[..end];
        if token.len() > ((MAX_DECODED + HEADER_LEN) * 4).div_ceil(3) {
            return Err(ShareError::TooLarge("the encoded share exceeds its frame limit".into()));
        }
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| ShareError::Unreadable("the code is incomplete or mistyped".into()))?;
        // one spelling per frame: a code whose spare bits differ is not the code that was sent
        if base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes) != token {
            return Err(ShareError::Unreadable("the code is incomplete or mistyped".into()));
        }
        let json = unframe(&bytes)?;
        let text = std::str::from_utf8(&json).map_err(|_| ShareError::Unreadable("its text isn't UTF-8".into()))?;
        return from_envelope_json(text);
    }
    if let Some(error) = json_error {
        return Err(ShareError::Unreadable(error.to_string()));
    }
    // The older saved-effect bundle: TOML, as `neuron light saved export` writes it.
    match toml::from_str::<toml::Value>(trimmed) {
        Ok(raw) => {
            let value = serde_json::to_value(&raw).map_err(|e| ShareError::Invalid(e.to_string()))?;
            check_effect_fields(&value)?;
            let e: UserEffect = raw.try_into().map_err(|e: toml::de::Error| ShareError::Invalid(e.to_string()))?;
            let creation = Creation::Effect(UserEffect { layers: portable_layers(&e.layers), origin: None, credit: None, ..e });
            validate(&creation)?;
            Ok(Share { creation, credit: None, note: None })
        }
        Err(_) if holds_share(input) => Err(ShareError::Unreadable("the share code is incomplete or over-escaped".into())),
        Err(_) => Err(ShareError::Unreadable("it isn't a neuron share code or file".into())),
    }
}

// ── keeping ────────────────────────────────────────────────────────────────────────────────────

/// What keeping a received share would do, worked out without changing anything. An effect goes
/// to the saved-effects shelf (`slug`), a spectrum to the palette library (`slug` is its name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// The same look is already kept, here.
    AlreadySaved { slug: String },
    /// It would be saved as `name`; `renamed` when that isn't the sender's name (taken).
    Save { name: String, renamed: bool },
}

/// What [`keep`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    AlreadySaved { slug: String },
    Saved { slug: String, name: String },
}

/// The slugs of saved effects that paint exactly what `effect` paints.
fn same_look(effect: &UserEffect) -> Result<Option<String>, ShareError> {
    let want = content_id(&Creation::Effect(effect.clone()));
    let saved = crate::user_effects::list().map_err(ShareError::Store)?;
    Ok(saved.into_iter().map(|(slug, ..)| slug).find(|slug| {
        crate::user_effects::load(slug).is_ok_and(|e| content_id(&Creation::Effect(e)) == want)
    }))
}

/// A free shelf slot for `wanted`: the name and its file's slug, else "name 2", "name 3" and so on.
/// Each numbered name is stored at its own [`slug_for`](crate::user_effects::slug_for), so saving or
/// finding it by name later reaches the same file; a long name is shortened until its slug still
/// carries the number. The flag says the name had to change.
fn free_slot(wanted: &str) -> (String, String, bool) {
    use crate::user_effects::{effect_path, slug_for, slugify};
    let base = wanted.trim();
    let slug = slug_for(base);
    let taken = |s: &str| effect_path(s).exists();
    if !taken(&slug) {
        return (base.to_string(), slug, false);
    }
    for i in 2..10_000 {
        let suffix = format!(" {i}");
        let mut stem = base.to_string();
        let mut name = format!("{stem}{suffix}");
        while slugify(&name).len() > 120 && !stem.is_empty() {
            stem.pop();
            stem.truncate(stem.trim_end().len());
            name = format!("{stem}{suffix}");
        }
        let numbered = slug_for(&name);
        if !taken(&numbered) {
            return (name, numbered, true);
        }
    }
    (base.to_string(), slug, false)
}

/// The name a kept spectrum gets in the palette library: the first line, cut to the library's length.
fn palette_name(wanted: &str) -> String {
    wanted.lines().next().unwrap_or("").trim().chars().take(crate::palettes::MAX_NAME_CHARS).collect::<String>().trim().to_string()
}

/// What keeping this share would do: an effect on the shelf, a spectrum in the palette library.
pub fn plan(share: &Share, name: Option<&str>) -> Result<Plan, ShareError> {
    let effect = match &share.creation {
        Creation::Effect(effect) => effect,
        Creation::Spectrum { name: sent, spectrum } => {
            let asked = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(sent);
            let wanted = &palette_name(asked);
            return match crate::palettes::plan_add(wanted, spectrum).map_err(ShareError::Invalid)? {
                crate::palettes::Added::AlreadyHave { name, .. } => Ok(Plan::AlreadySaved { slug: name }),
                crate::palettes::Added::Saved { name, .. } => {
                    // shortened to fit, or a variant of a taken name: either way, not what was sent
                    let renamed = !name.eq_ignore_ascii_case(asked.trim());
                    Ok(Plan::Save { name, renamed })
                }
            };
        }
    };
    if let Some(slug) = same_look(effect)? {
        return Ok(Plan::AlreadySaved { slug });
    }
    let wanted = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&effect.name);
    let (name, _, renamed) = free_slot(wanted);
    Ok(Plan::Save { name, renamed })
}

/// Keep a received share. An effect becomes a new saved effect, marked imported with the sender's
/// credit; a spectrum becomes an imported palette. Never replaces anything: the same look already
/// kept is left as it is, and a taken name gets the next free variant. An effect's slot is claimed
/// with a hard link, which fails if another writer got there first; the next free name is tried.
pub fn keep(share: &Share, name: Option<&str>) -> Result<Kept, ShareError> {
    validate(&share.creation)?;
    let effect = match &share.creation {
        Creation::Effect(effect) => effect,
        Creation::Spectrum { name: sent, spectrum } => {
            let wanted = &palette_name(name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(sent));
            let added = crate::palettes::add(wanted, spectrum, crate::palettes::Origin::Imported, share.credit.as_deref())
                .map_err(ShareError::Store)?;
            return Ok(match added {
                crate::palettes::Added::AlreadyHave { name, .. } => Kept::AlreadySaved { slug: name },
                crate::palettes::Added::Saved { name, .. } => Kept::Saved { slug: name.clone(), name },
            });
        }
    };
    let dir = crate::user_effects::effects_dir();
    std::fs::create_dir_all(&dir).map_err(|e| ShareError::Store(format!("{}: {e}", dir.display())))?;
    for _ in 0..64 {
        if let Some(slug) = same_look(effect)? {
            return Ok(Kept::AlreadySaved { slug });
        }
        let (saved_name, slug, _) = free_slot(name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&effect.name));
        let path = crate::user_effects::effect_path(&slug);
        let kept = UserEffect {
            name: saved_name.clone(),
            origin: Some(crate::user_effects::Origin::Imported),
            credit: share.credit.clone(),
            ..effect.clone()
        };
        let body = toml::to_string_pretty(&kept)
            .map_err(|e| ShareError::Store(e.to_string()))?;
        let staged = dir.join(format!(".{slug}.{}.share-tmp", std::process::id()));
        crate::salvage::atomic_write(&staged, body.as_bytes()).map_err(|e| ShareError::Store(e.to_string()))?;
        let claimed = std::fs::hard_link(&staged, &path).or_else(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => Err(e),
            // a volume without hard links: an exclusive create still never replaces
            _ => std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut f| std::io::Write::write_all(&mut f, body.as_bytes())),
        });
        let _ = std::fs::remove_file(&staged);
        match claimed {
            Ok(()) => return Ok(Kept::Saved { slug, name: saved_name }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ShareError::Store(format!("{}: {e}", path.display()))),
        }
    }
    Err(ShareError::Store("no free name after 64 tries".into()))
}

/// A one-line description of what a share holds, for a receiving drawer or `share inspect`.
#[must_use]
pub fn summary(share: &Share) -> String {
    match &share.creation {
        Creation::Effect(e) => {
            let patterns: Vec<&str> = e.layers.iter().map(|l| l.pattern.as_str()).collect();
            let n = e.layers.len();
            format!("effect '{}': {n} layer{} ({})", e.name, if n == 1 { "" } else { "s" }, patterns.join(", "))
        }
        Creation::Spectrum { name, spectrum } => {
            format!("spectrum '{name}': {} frame{}", spectrum.seq.len(), if spectrum.seq.len() == 1 { "" } else { "s" })
        }
    }
}

/// Live inputs a received effect reacts to, and placement it was made for: things the receiver
/// should know before trying it. Empty for a self-running, whole-board look.
#[must_use]
pub fn needs(share: &Share) -> Vec<String> {
    let Creation::Effect(e) = &share.creation else { return Vec::new() };
    let mut out = Vec::new();
    for l in &e.layers {
        let need = match crate::pattern::pattern_def(&l.pattern).map(crate::pattern::PatternDef::input_dependencies) {
            Some(crate::pattern::InputDependencies::Keys) => Some("reacts to typing"),
            Some(crate::pattern::InputDependencies::Audio) => Some("reacts to audio"),
            Some(crate::pattern::InputDependencies::Desktop) => Some("reads the screen"),
            Some(crate::pattern::InputDependencies::Shared) => Some("shows live device or app state"),
            _ => None,
        };
        if let Some(n) = need {
            if !out.iter().any(|o: &String| o == n) {
                out.push(n.to_string());
            }
        }
        if !l.region.is_empty() && !out.iter().any(|o| o == "placed on the sender's keys") {
            out.push("placed on the sender's keys".into());
        }
        if !l.frame.is_empty() && !out.iter().any(|o| o == "a hand-painted frame") {
            out.push("a hand-painted frame".into());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effects::Blend;

    fn effect(name: &str, pattern: &str) -> Share {
        Share {
            creation: Creation::Effect(UserEffect {
                origin: None,
                credit: None,
                name: name.into(),
                tags: vec!["dusk".into()],
                layers: vec![LayerDef {
                    pattern: pattern.into(),
                    spectrum: crate::spectrum::rainbow(),
                    blend: Blend::Normal,
                    enabled: true,
                    ..LayerDef::default()
                }],
            }),
            credit: Some("Mira".into()),
            note: Some("warmer at night".into()),
        }
    }

    #[test]
    fn a_code_and_a_file_carry_the_same_creation() {
        let s = effect("Dusk", "axis");
        let code = to_code(&s).unwrap();
        assert!(code.starts_with(CODE_PREFIX));
        assert_eq!(decode(&code).unwrap(), s);
        assert_eq!(decode(&to_file_text(&s).unwrap()).unwrap(), s);
        // pasted into a chat, with words around it
        assert_eq!(decode(&format!("try this one:\n{code}\n:)")).unwrap(), s);
    }

    #[test]
    fn a_spectrum_round_trips_whole() {
        let s = Share {
            creation: Creation::Spectrum { name: "ember".into(), spectrum: crate::spectrum::rainbow() },
            credit: None,
            note: None,
        };
        assert_eq!(decode(&to_code(&s).unwrap()).unwrap(), s);
    }

    #[test]
    fn the_local_layer_id_does_not_travel() {
        let mut s = effect("Dusk", "axis");
        let Creation::Effect(e) = &mut s.creation else { unreachable!() };
        e.layers[0].id = Some(crate::pattern::LayerInstanceId(7));
        let back = decode(&to_code(&s).unwrap()).unwrap();
        let Creation::Effect(e) = back.creation else { unreachable!() };
        assert!(e.layers[0].id.is_none());
    }

    #[test]
    fn every_damaged_code_is_refused_never_misread() {
        let code = to_code(&effect("Dusk", "axis")).unwrap();
        let body = &code[CODE_PREFIX.len()..];
        for cut in [1, 10, body.len() / 2, body.len() - 1] {
            assert!(decode(&format!("{CODE_PREFIX}{}", &body[..cut])).is_err(), "cut at {cut}");
        }
        let mut chars: Vec<char> = body.chars().collect();
        for i in (0..chars.len()).step_by(7) {
            let was = chars[i];
            chars[i] = if was == 'A' { 'B' } else { 'A' };
            let mangled: String = chars.iter().collect();
            assert!(decode(&format!("{CODE_PREFIX}{mangled}")).is_err(), "flip at {i}");
            chars[i] = was;
        }
    }

    #[test]
    fn a_field_from_a_newer_build_is_refused_not_dropped() {
        let text = to_file_text(&effect("Dusk", "axis")).unwrap();
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["payload"]["layers"][0]["shimmer"] = Value::from(0.5);
        assert!(matches!(decode(&v.to_string()), Err(ShareError::NeedsNewer(_))));
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["format"] = Value::from(2);
        assert!(matches!(decode(&v.to_string()), Err(ShareError::NeedsNewer(_))));
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["kind"] = Value::from("profile");
        assert!(matches!(decode(&v.to_string()), Err(ShareError::NeedsNewer(_))));
        let mut v: Value = serde_json::from_str(&text).unwrap();
        v["signature"] = Value::from("x");
        assert!(matches!(decode(&v.to_string()), Err(ShareError::NeedsNewer(_))));
    }

    #[test]
    fn duplicate_keys_and_deep_nesting_are_refused() {
        let dup = r#"{"format":1,"format":1,"kind":"effect","payload":{}}"#;
        assert!(matches!(decode(dup), Err(ShareError::Unreadable(_))));
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(decode(&format!(r#"{{"format":1,"kind":"effect","payload":{deep}}}"#)).is_err());
    }

    #[test]
    fn a_frame_that_claims_more_than_it_may_is_refused_before_inflating() {
        let mut f = frame(&[0u8; 8], &[0u8; 8], CODEC_DEFLATE);
        f[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(unframe(&f), Err(ShareError::TooLarge(_))));
        // a body that inflates past its declared length
        let big = deflate(&vec![b' '; 4096]);
        let f = frame(&big, &[b' '; 16], CODEC_DEFLATE);
        assert!(unframe(&f).is_err());
    }

    #[test]
    fn the_older_saved_effect_bundle_still_reads() {
        let Creation::Effect(e) = effect("Dusk", "axis").creation else { unreachable!() };
        let toml = toml::to_string_pretty(&e).unwrap();
        assert_eq!(decode(&toml).unwrap().creation, Creation::Effect(e));
    }

    #[test]
    fn toml_refuses_unknown_fields_and_play_modes() {
        let Creation::Effect(e) = effect("Dusk", "axis").creation else { unreachable!() };
        let source = toml::to_string_pretty(&e).unwrap();
        assert!(matches!(decode(&format!("future_knob = []\n{source}")), Err(ShareError::NeedsNewer(_))));
        let frame = r##"
name = "sequence"
[[layers]]
pattern = "uniform"
[layers.spectrum]
play = "wibble"
[[layers.spectrum.seq]]
stops = ["#ff0000"]
"##;
        assert!(matches!(decode(frame), Err(ShareError::NeedsNewer(_))));
        assert!(decode(&frame.replace("wibble", "ping-pong")).is_ok());
    }

    #[test]
    fn seeded_share_carrier_mutations_are_total() {
        let share = effect("Dusk", "axis");
        let json = to_file_text(&share).unwrap();
        let code = to_code(&share).unwrap();
        let Creation::Effect(effect) = share.creation else { unreachable!() };
        let toml = toml::to_string_pretty(&effect).unwrap();
        let mut rng = 0x8172_4376_u32;
        for carrier in [json, code, toml] {
            for _ in 0..512 {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let mut bytes = carrier.as_bytes().to_vec();
                let at = rng as usize % bytes.len();
                bytes[at] ^= (rng >> 24) as u8;
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Ok(decoded) = decode(text) {
                        assert!(validate(&decoded.creation).is_ok());
                    }
                }
            }
        }
    }

    #[test]
    fn keeping_never_replaces_and_recognises_the_same_look() {
        let _root = crate::authoring::test_run_root();
        let s = effect("Dusk", "axis");
        let Kept::Saved { slug, .. } = keep(&s, None).unwrap() else { panic!("first keep saves") };
        assert_eq!(slug, "dusk");
        let kept = crate::user_effects::load("dusk").unwrap();
        assert_eq!(kept.origin, Some(crate::user_effects::Origin::Imported));
        assert_eq!(kept.credit.as_deref(), Some("Mira"));
        // passing the kept copy on carries none of the receiver's provenance
        let again = Share { creation: Creation::Effect(kept), credit: None, note: None };
        let Creation::Effect(e) = decode(&to_code(&again).unwrap()).unwrap().creation else { unreachable!() };
        assert_eq!((e.origin, e.credit), (None, None));
        assert_eq!(keep(&s, None).unwrap(), Kept::AlreadySaved { slug: "dusk".into() }, "the same look twice");
        // same name, different look: a free variant, the original untouched
        let other = effect("Dusk", "radial");
        assert_eq!(plan(&other, None).unwrap(), Plan::Save { name: "Dusk 2".into(), renamed: true });
        let Kept::Saved { slug, name } = keep(&other, None).unwrap() else { panic!("saves") };
        assert_eq!((slug.as_str(), name.as_str()), ("dusk-2", "Dusk 2"));
        assert_eq!(crate::user_effects::load("dusk").unwrap().layers[0].pattern, "axis");
        // no stray staging files
        let stray = std::fs::read_dir(crate::user_effects::effects_dir()).unwrap()
            .flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".share-tmp")).count();
        assert_eq!(stray, 0);
    }

    #[test]
    fn a_kept_spectrum_joins_the_palette_library_as_imported() {
        let _root = crate::authoring::test_run_root();
        let s = Share {
            creation: Creation::Spectrum { name: "ember".into(), spectrum: crate::spectrum::rainbow() },
            credit: Some("Jules".into()),
            note: None,
        };
        assert_eq!(plan(&s, None).unwrap(), Plan::Save { name: "ember".into(), renamed: false });
        assert_eq!(keep(&s, None).unwrap(), Kept::Saved { slug: "ember".into(), name: "ember".into() });
        assert_eq!(keep(&s, None).unwrap(), Kept::AlreadySaved { slug: "ember".into() });
        let p = crate::palettes::get("ember").unwrap();
        assert_eq!(p.origin, crate::palettes::Origin::Imported);
        assert_eq!(p.credit.as_deref(), Some("Jules"));
    }

    #[test]
    fn credit_and_note_are_bounded_plain_text() {
        let mut s = effect("Dusk", "axis");
        s.note = Some("x".repeat(MAX_NOTE_CHARS + 1));
        assert!(matches!(to_code(&s), Err(ShareError::TooLarge(_))));
        s.note = Some("bell\u{7}".into());
        assert!(to_code(&s).is_err());
        s.note = Some("two\nlines".into());
        assert!(to_code(&s).is_ok(), "a note may wrap");
        s.note = Some("for you \u{1f469}\u{200d}\u{1f4bb} and \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}".into());
        assert!(to_code(&s).is_ok(), "an emoji built with a joiner is a note's own words");
        for sneaky in ["Mira\u{202e}gnp.exe", "Mi\u{200b}ra", "Mi\u{200d}ra", "\u{200d}\u{1f308}", "line\nbreak"] {
            s.credit = Some(sneaky.into());
            assert!(to_code(&s).is_err(), "{sneaky:?} travels as a credit");
        }
        s.credit = None;
        let Creation::Effect(e) = &mut s.creation else { unreachable!() };
        e.tags = vec!["warm\u{202e}".into()];
        assert!(to_code(&s).is_err(), "a tag travels with hidden characters");
        let Creation::Effect(e) = &mut s.creation else { unreachable!() };
        e.tags = (0..=MAX_TAGS).map(|i| format!("t{i}")).collect();
        assert!(matches!(to_code(&s), Err(ShareError::TooLarge(_))));
    }

    #[test]
    fn every_name_can_be_kept_and_found_again() {
        let _root = crate::authoring::test_run_root();
        for (name, pattern) in [("Ночь", "axis"), ("День", "radial"), ("nul", "axis"), (&*"x".repeat(128), "radial")] {
            let s = effect(name, pattern);
            let Kept::Saved { slug, name: kept } = keep(&s, None).unwrap() else { panic!("{name} keeps") };
            assert_eq!(kept, name, "the name is kept as written");
            assert!(crate::user_effects::list().unwrap().iter().any(|(sl, n, _)| sl == &slug && n == name), "{name} is on the shelf");
            assert_eq!(keep(&s, None).unwrap(), Kept::AlreadySaved { slug: slug.clone() }, "{name} twice is one look");
            // the same name with another look is a numbered copy, stored where its own name finds it
            let other = effect(name, if pattern == "axis" { "radial" } else { "axis" });
            let Kept::Saved { slug: copy, name: copy_name } = keep(&other, None).unwrap() else { panic!("{name} keeps a copy") };
            assert_ne!(copy, slug);
            assert_eq!(crate::user_effects::slug_for(&copy_name), copy, "{copy_name} is found by its name");
            assert!(crate::user_effects::list().unwrap().iter().any(|(sl, ..)| sl == &copy), "{copy_name} is on the shelf");
            crate::user_effects::delete(&copy).unwrap();
            crate::user_effects::delete(&slug).unwrap();
        }
        let long = Share { creation: Creation::Spectrum { name: "y".repeat(128), spectrum: crate::spectrum::rainbow() }, credit: None, note: None };
        assert!(matches!(plan(&long, None), Ok(Plan::Save { renamed: true, .. })), "a long palette name is shortened, and says so");
        assert!(matches!(keep(&long, None), Ok(Kept::Saved { .. })));
    }

    #[test]
    fn content_id_ignores_names_and_words() {
        let a = effect("Dusk", "axis");
        let mut b = effect("Evening", "axis");
        b.credit = None;
        assert_eq!(content_id(&a.creation), content_id(&b.creation));
        assert_ne!(content_id(&a.creation), content_id(&effect("Dusk", "radial").creation));
    }

    #[test]
    fn a_link_reads_like_its_code_however_it_was_carried() {
        let s = effect("Dusk", "axis");
        let link = to_link(&s).unwrap();
        assert!(link.starts_with(LINK_BASE));
        let code = to_code(&s).unwrap();
        for carried in [
            link.clone(),
            format!("look at this {link} :)"),
            format!("neuron://share#{code}"),
            format!("neuron://share#{}", code.replace(':', "%3A")),
            format!("neuron://share#{}", code.replace(':', "%253A")),
        ] {
            assert_eq!(decode(&carried).unwrap(), s, "{carried}");
        }
        assert!(decode("neuron-share%3Av1%3A%zz").is_err(), "a broken escape is still a broken code");
    }

    #[test]
    fn url_unescaping_is_bounded_and_preserves_json_notes() {
        let mut s = effect("Dusk", "axis");
        s.note = Some("check neuron-share%20foo or neuron-share:v1:literal".into());
        let json = to_file_text(&s).unwrap();
        assert_eq!(decode(&json).unwrap(), s, "JSON note containing percent marker must stay literal");

        let code = to_code(&s).unwrap();
        let mut escaped = code.replace(':', "%3A");
        for _ in 1..MAX_URL_UNESCAPE_PASSES {
            escaped = escaped.replace('%', "%25");
        }
        assert_eq!(decode(&format!("neuron://share#{escaped}")).unwrap(), s, "4 passes decode cleanly");

        let over_escaped = escaped.replace('%', "%25");
        assert!(matches!(decode(&over_escaped), Err(ShareError::Unreadable(_))), "5th pass is rejected");

        let nested = "25".repeat(120_000);
        let over_escaped = format!("neuron-share%{nested}3Av1%{nested}3Aabc");
        assert!(matches!(decode(&over_escaped), Err(ShareError::Unreadable(_))));
    }

    #[test]
    fn a_brace_prefixed_chat_message_can_carry_a_share() {
        let share = effect("Dusk", "axis");
        let code = to_code(&share).unwrap();
        assert_eq!(decode(&format!("{{note}} {code}")).unwrap(), share);
        assert_eq!(decode(&format!(r#"{{"room":1}} {code}"#)).unwrap(), share);
        let invalid_envelope = format!(r#"{{"format":999,"note":"{code}"}}"#);
        assert!(decode(&invalid_envelope).is_err(), "a code inside an invalid envelope is data");
    }

    #[test]
    fn reads_complete_carriers_with_a_strict_byte_limit() {
        let input = vec![b' '; MAX_INPUT_BYTES];
        assert_eq!(read_text(input.as_slice()).unwrap().len(), MAX_INPUT_BYTES);
        let oversize = std::io::Read::chain(input.as_slice(), &b"x"[..]);
        assert!(matches!(read_text(oversize), Err(ShareError::TooLarge(_))));
        assert!(matches!(read_text(&[0xFF][..]), Err(ShareError::Unreadable(_))));
    }

    #[test]
    fn the_inbox_hands_over_shares_in_order_and_refuses_anything_else() {
        let _root = crate::authoring::test_run_root();
        let _ = take_inbox();
        let (a, b) = (to_link(&effect("Dusk", "axis")).unwrap(), to_code(&effect("Noon", "radial")).unwrap());
        post_to_inbox(&a).unwrap();
        post_to_inbox(&b).unwrap();
        post_to_inbox(&a).unwrap();
        assert!(post_to_inbox("not a share").is_err());
        assert!(post_to_inbox("{\"format\": 1").is_err(), "a broken file never waits");
        // a damaged code still waits, so the app can say what's wrong with it
        let damaged = format!("{}x", &b[..b.len() - 4]);
        post_to_inbox(&damaged).unwrap();
        assert_eq!(take_inbox(), vec![b, a.clone(), damaged.clone()], "oldest first, a repeat counted at its latest");
        assert!(take_inbox().is_empty(), "taking empties it");
        post_to_inbox(&a).unwrap();
        post_to_inbox(&damaged).unwrap();
        std::fs::write(inbox_dir().join("zzz.share"), [0xFF]).unwrap();
        assert_eq!(take_latest_inbox().unwrap().unwrap(), decode(&a).unwrap());
        assert!(take_inbox().is_empty(), "the newest-only drain also clears older entries");
        post_to_inbox(&damaged).unwrap();
        assert!(matches!(take_latest_inbox(), Some(Err(_))));
    }
}
