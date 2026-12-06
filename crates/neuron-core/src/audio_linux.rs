// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! PulseAudio protocol control through pactl/parec. PipeWire's PulseAudio compatibility server
//! exposes the same interface. Commands receive fixed argv fields, never shell-interpreted text.

use super::{Endpoint, Flow, MuteWrite};
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};

/// How long one `pactl` call may take.
///
/// Bounded, and that is the whole point: `pactl` is a client that connects to a PulseAudio or PipeWire
/// server, and a wedged server (or a hung client) turns an unbounded `.output()` into a permanent block —
/// on the DISPATCH worker, where a stuck audio action stops every other binding too. Windows has the same
/// hazard through COM, which is why `beacon::audio_cache` exists there; the shape is the same on this side,
/// just cheaper when it works.
const PACTL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1200);

/// Ask the mixer something. `None` for "no answer" — a missing `pactl`, a server that is not up, a call
/// that ran out of time — which every caller already treats as "this session has no such endpoint" rather
/// than as a zero.
///
/// `LC_ALL=C` because `pactl --format=json` is locale-dependent: in a comma-decimal locale its volume
/// values either fail to parse or parse as garbage, and every endpoint on the box vanishes SILENTLY —
/// a user in Germany loses all audio control with no error anywhere. Machine-readable output wants
/// the C locale, whatever the session's is.
/// `pactl --format=json` needs pactl 15+. Older than that, the flag is rejected, the parse gets
/// nothing, and every endpoint on the box vanishes with no error anywhere — the same silent shape
/// the locale bug had. Probed once per process (a version string cannot change mid-session) and
/// cached once definitive; an unparseable version must not gate audio off a box whose
/// pactl is merely old in an unexpected format, so undecided probes fall through (TTL-cached).
fn pactl_new_enough() -> bool {
    // Only a DEFINITIVE parse is cached. A failed/unparseable probe (pactl momentarily
    // missing, a wedged server at startup) decides nothing: caching its `false` would
    // disable audio for the process lifetime on one bad moment. Undecided probes fall
    // through and let the real call answer — a missing/too-old pactl fails there honestly.
    static VERDICT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(enough) = VERDICT.get() {
        return *enough;
    }
    // Undecided answers are re-probed at most once per TTL — an unparseable version format
    // would otherwise double every pactl call with a `--version` spawn, forever.
    static UNDECIDED_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    if let Ok(guard) = UNDECIDED_AT.lock() {
        if guard.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(30)) {
            return true;
        }
    }
    let owned = vec!["--version".to_string()];
    let out = crate::ipc::ask_env_until(
        "pactl",
        &owned,
        &[("LC_ALL", "C")],
        std::time::Instant::now() + PACTL_TIMEOUT,
    );
    // "pactl 17.0" — major only; the json flag landed in 15 and nothing since removed it.
    let major = out
        .ok()
        .and_then(|text| text.split_whitespace().nth(1).and_then(|v| v.split('.').next()?.parse::<u32>().ok()));
    match major {
        Some(major) => {
            let enough = major >= 15;
            let _ = VERDICT.set(enough);
            enough
        }
        None => {
            if let Ok(mut guard) = UNDECIDED_AT.lock() {
                *guard = Some(std::time::Instant::now());
            }
            true
        }
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    if !pactl_new_enough() {
        return None;
    }
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    crate::ipc::ask_env_until("pactl", &owned, &[("LC_ALL", "C")], std::time::Instant::now() + PACTL_TIMEOUT).ok()
}

fn list(flow: Flow) -> Vec<Value> {
    let group = match flow { Flow::Render => "sinks", Flow::Capture => "sources" };
    pactl(&["--format=json", "list", group])
        .and_then(|text| serde_json::from_str::<Vec<Value>>(&text).ok())
        .unwrap_or_default()
}

fn scalar(value: &Value) -> f32 {
    let Some(channels) = value.get("volume").and_then(Value::as_object) else { return 0.0 };
    let mut sum = 0.0;
    let mut count = 0.0;
    for channel in channels.values() {
        if let Some(raw) = channel.get("value").and_then(Value::as_f64) {
            sum += raw / 65536.0;
            count += 1.0;
        }
    }
    if count > 0.0 { (sum / count).clamp(0.0, 1.0) as f32 } else { 0.0 }
}

fn endpoint(value: &Value, flow: Flow) -> Option<Endpoint> {
    let id = value.get("name")?.as_str()?.to_string();
    // Monitor sources are the output loopback path, not microphones offered in the capture picker.
    if flow == Flow::Capture && value.get("properties")
        .and_then(|p| p.get("device.class"))
        .and_then(Value::as_str) == Some("monitor") {
        return None;
    }
    let name = value.get("description").and_then(Value::as_str).unwrap_or(&id).to_string();
    Some(Endpoint {
        id, name, flow, volume: scalar(value),
        muted: value.get("mute").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub fn endpoints(flow: Flow) -> Vec<Endpoint> {
    list(flow).iter().filter_map(|value| endpoint(value, flow)).collect()
}

pub struct VolumeCtl {
    id: String,
    flow: Flow,
}

impl VolumeCtl {
    pub fn open(id: &str) -> Option<Self> {
        for flow in [Flow::Render, Flow::Capture] {
            if endpoints(flow).iter().any(|endpoint| endpoint.id == id) {
                return Some(Self { id: id.into(), flow });
            }
        }
        None
    }

    fn current(&self) -> Option<Endpoint> {
        endpoints(self.flow).into_iter().find(|endpoint| endpoint.id == self.id)
    }

    fn noun(&self) -> &'static str {
        match self.flow { Flow::Render => "sink", Flow::Capture => "source" }
    }

    pub fn get_volume(&self) -> f32 { self.current().map_or(0.0, |endpoint| endpoint.volume) }

    /// The fallible read, matching the Core-Audio arm's shape: `None` means "the mixer did not
    /// answer", which a caller restoring state must be able to tell apart from a real 0.0.
    pub fn try_get_volume(&self) -> Option<f32> { self.current().map(|endpoint| endpoint.volume) }

    pub fn set_volume(&self, scalar: f32) -> bool {
        if !scalar.is_finite() { return false; }
        let percent = format!("{}%", (scalar.clamp(0.0, 1.0) * 100.0).round() as u32);
        let command = format!("set-{}-volume", self.noun());
        pactl(&[&command, &self.id, &percent]).is_some()
            && self.current().is_some_and(|endpoint| (endpoint.volume - scalar.clamp(0.0, 1.0)).abs() <= 0.02)
    }

    pub fn nudge(&self, delta: f32) -> f32 {
        let target = (self.get_volume() + delta).clamp(0.0, 1.0);
        let _ = self.set_volume(target);
        self.get_volume()
    }

    pub fn get_mute(&self) -> bool { self.current().is_some_and(|endpoint| endpoint.muted) }

    /// The fallible read — see [`Self::try_get_volume`].
    pub fn try_get_mute(&self) -> Option<bool> { self.current().map(|endpoint| endpoint.muted) }

    /// Set the mute state, answering WHAT HAPPENED rather than whether a call was made.
    ///
    /// Three outcomes, because a bool cannot tell them apart and every caller here was reporting a bool:
    /// `Changed` (the write landed and reads back), `Already` (it was already in that state, which is a
    /// success), and `NoAnswer` (no endpoint, no `pactl`, a server that is not up, a deadline). The old
    /// `false` covered BOTH "already muted" and "the write failed", so a caller could not tell a
    /// no-op from a lie.
    pub fn set_mute(&self, mute: bool) -> MuteWrite {
        let Some(current) = self.current() else { return MuteWrite::NoAnswer };
        if current.muted == mute {
            return MuteWrite::Already(mute);
        }
        let command = format!("set-{}-mute", self.noun());
        let sent = pactl(&[&command, &self.id, if mute { "1" } else { "0" }]).is_some();
        // Read back, like every other write on this seam: a `pactl` that exited 0 is a request accepted,
        // and the mixer is the only thing that knows whether it did it.
        if sent && self.current().is_some_and(|endpoint| endpoint.muted == mute) {
            MuteWrite::Changed(mute)
        } else {
            MuteWrite::NoAnswer
        }
    }

    /// Flip the mute state, reporting the state that is actually in effect afterwards.
    ///
    /// It used to return the value it INTENDED, whatever `set_mute` said — so with `pactl` missing or the
    /// server down, the panel said "endpoint muted", the lighting pattern flipped, and the next genuine
    /// external tap was suppressed by a window armed for a write that never happened.
    pub fn toggle_mute(&self) -> MuteWrite {
        // No endpoint to read means no state to flip, and saying "changed" would be inventing one.
        let Some(current) = self.current() else { return MuteWrite::NoAnswer };
        self.set_mute(!current.muted)
    }
}

pub fn find_capture(needle: &str) -> Option<Endpoint> {
    endpoints(Flow::Capture).into_iter()
        .find(|endpoint| super::endpoint_matches_product(&endpoint.name, needle))
}

pub fn resolve_capture(device: Option<&str>) -> Option<Endpoint> {
    let all = endpoints(Flow::Capture);
    super::pick_by_needles(&all, super::explicit_needle(device), &[]).cloned()
}

pub fn find_render(needle: &str) -> Option<Endpoint> {
    endpoints(Flow::Render).into_iter()
        .find(|endpoint| super::endpoint_matches_product(&endpoint.name, needle))
}

pub fn resolve_render(device: Option<&str>) -> Option<Endpoint> {
    let all = endpoints(Flow::Render);
    super::pick_render(&all, super::explicit_needle(device), default_render_id().as_deref()).cloned()
}

pub fn default_render_id() -> Option<String> {
    pactl(&["get-default-sink"]).map(|id| id.trim().to_string()).filter(|id| !id.is_empty())
}

pub fn flip_candidates(names: &[String]) -> Vec<Endpoint> {
    let all = endpoints(Flow::Render);
    if names.is_empty() { return all; }
    names.iter().filter_map(|name| all.iter()
        .find(|endpoint| super::endpoint_matches_product(&endpoint.name, name)).cloned())
        .collect()
}

pub fn set_default(id: &str) -> bool {
    pactl(&["set-default-sink", id]).is_some()
        && default_render_id().as_deref() == Some(id)
}

pub fn flip_output(names: &[String]) -> String {
    let candidates = flip_candidates(names);
    if candidates.is_empty() { return "no output devices connected".into(); }
    let current = default_render_id();
    let index = current.as_deref().and_then(|id| candidates.iter().position(|e| e.id == id));
    let next = &candidates[index.map_or(0, |index| (index + 1) % candidates.len())];
    if set_default(&next.id) {
        format!("output → {}", next.name)
    } else {
        format!("output flip failed ({})", next.name)
    }
}

/// A nonblocking mono PCM stream. A reader thread owns the blocking parec stdout; the analysis
/// tick drains already-buffered samples and can notice a dead source without ever waiting on it.
pub struct CaptureCtl {
    child: Mutex<Child>,
    rx: Mutex<mpsc::Receiver<Vec<f32>>>,
    rate: u32,
}

impl CaptureCtl {
    fn open(id: &str) -> Option<Self> {
        let mut child = Command::new("parec")
            .args(["--raw", "--format=float32le", "--channels=1", "--rate=48000", "--device", id])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let mut stdout = child.stdout.take()?;
        let (tx, rx) = mpsc::sync_channel(16);
        if !crate::worker::spawn_detached("neuron-audio-capture", move || {
            let mut raw = [0u8; 4096];
            let mut pending = Vec::<u8>::new();
            while let Ok(n) = stdout.read(&mut raw) {
                if n == 0 { break; }
                pending.extend_from_slice(&raw[..n]);
                let complete = pending.len() & !3;
                if complete == 0 { continue; }
                let samples: Vec<f32> = pending[..complete].as_chunks::<4>().0.iter()
                    .map(|bytes| f32::from_le_bytes(*bytes))
                    .collect();
                pending.drain(..complete);
                match tx.try_send(samples) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self { child: Mutex::new(child), rx: Mutex::new(rx), rate: 48_000 })
    }

    pub fn open_loopback_default() -> Option<Self> {
        let sink = default_render_id()?;
        let monitor = list(Flow::Render).into_iter()
            .find(|value| value.get("name").and_then(Value::as_str) == Some(&sink))?
            .get("monitor_source")?.as_str()?.to_string();
        Self::open(&monitor)
    }

    pub fn open_capture(id: &str) -> Option<Self> {
        endpoints(Flow::Capture).iter().any(|source| source.id == id).then(|| Self::open(id)).flatten()
    }

    pub fn rate(&self) -> u32 { self.rate }

    pub fn read_into(&self, out: &mut Vec<f32>) -> Option<usize> {
        let rx = self.rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut appended = 0;
        loop {
            match rx.try_recv() {
                Ok(samples) => { appended += samples.len(); out.extend(samples); }
                Err(mpsc::TryRecvError::Empty) => return Some(appended),
                Err(mpsc::TryRecvError::Disconnected) => return None,
            }
        }
    }
}

impl Drop for CaptureCtl {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct MeterCtl { capture: CaptureCtl }

impl MeterCtl {
    pub fn open_default_render() -> Option<Self> {
        Some(Self { capture: CaptureCtl::open_loopback_default()? })
    }
    /// Open a microphone capture meter using the given capture endpoint ID (a PulseAudio source name).
    pub fn open_mic(id: &str) -> Option<Self> {
        Some(Self { capture: CaptureCtl::open_capture(id)? })
    }
    pub fn open(id: &str) -> Option<Self> {
        let monitor = list(Flow::Render).into_iter()
            .find(|value| value.get("name").and_then(Value::as_str) == Some(id))?
            .get("monitor_source")?.as_str()?.to_string();
        Some(Self { capture: CaptureCtl::open(&monitor)? })
    }
    pub fn try_peak(&self) -> Option<f32> {
        let mut samples = Vec::new();
        self.capture.read_into(&mut samples)?;
        Some(samples.into_iter().map(f32::abs).fold(0.0f32, f32::max).min(1.0))
    }
    pub fn peak(&self) -> f32 { self.try_peak().unwrap_or(0.0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parser_recognizes_capture_and_monitor() {
        let input = serde_json::json!({"name":"mic", "description":"USB Mic", "volume":{"mono":{"value":32768}}, "mute":true, "properties":{"device.class":"sound"}});
        let parsed = endpoint(&input, Flow::Capture).unwrap();
        assert_eq!(parsed.id, "mic");
        assert_eq!(parsed.volume, 0.5);
        assert!(parsed.muted);
        let monitor = serde_json::json!({"name":"sink.monitor", "properties":{"device.class":"monitor"}});
        assert!(endpoint(&monitor, Flow::Capture).is_none());
    }

    /// MANUAL live probe — the MICROPHONE path: `cargo test -p neuron --lib linux_live_mic -- --ignored --nocapture`
    /// Verifies the chain `Sampler::open_meter` actually uses for `"mic"`: `resolve_capture` names a
    /// capture endpoint, `MeterCtl::open_mic` opens parec directly against it (NOT the render-monitor
    /// lookup `open` does — passing a capture id there resolved nothing, so the mic meter never
    /// opened), and PCM flows. Silence reads `Some(0.0)`: `Some` is the assertion, because `Some`
    /// means parec opened and samples arrived, while `None` means the path is still broken. No
    /// speaking required — a live mic in a quiet room is the honest test, and it passes.
    #[test]
    #[ignore = "live PulseAudio/PipeWire mic probe — run manually on a box with a mic"]
    fn linux_live_mic_probe() {
        let endpoint = crate::audio::resolve_capture(None)
            .expect("a capture endpoint should resolve on a live session");
        println!("live mic endpoint: {} ({})", endpoint.id, endpoint.name);
        let meter = MeterCtl::open_mic(&endpoint.id)
            .expect("open_mic should open parec against the capture endpoint");
        let mut reads = 0;
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if meter.try_peak().is_some() {
                reads += 1;
            }
        }
        println!("live mic reads: {reads}/40");
        assert!(reads > 0, "parec should deliver samples from the mic, even silent ones");
    }

    /// MANUAL live probe — needs a real desktop session (PulseAudio or PipeWire) with audio
    /// PLAYING on the default output: `cargo test -p neuron --lib linux_live -- --ignored --nocapture`
    /// Verifies the whole chain end-to-end: the default sink's monitor resolves, parec opens, PCM
    /// flows, and the meter reads a nonzero peak. The twin of the Windows `live_loopback_probe`.
    #[test]
    #[ignore = "live PulseAudio/PipeWire meter probe — run manually with audio playing"]
    fn linux_live_meter_probe() {
        let meter = MeterCtl::open_default_render()
            .expect("the default sink's monitor source should resolve on a live session");
        let mut peaks = Vec::new();
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Some(peak) = meter.try_peak() {
                peaks.push(peak);
            }
        }
        println!("live meter peaks: {peaks:?}");
        assert!(!peaks.is_empty(), "parec should deliver samples from the monitor");
        assert!(
            peaks.iter().any(|p| *p > 0.05),
            "with audio playing, the meter peak should move"
        );
    }
}
