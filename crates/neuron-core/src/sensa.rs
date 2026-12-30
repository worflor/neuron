// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Razer Sensa HD Haptics HID protocol codecs (pure packet builders/parsers + write gate).
//!
//! Currently implements the **Razer Kraken V4 Pro** (`1532:0568` OLED hub on USB interface 4,
//! `1532:0567` direct USB cable on USB interface 5, firmware `1.6.3.0`) verified against
//! `RGBLizard/razer-kraken-v4-pro-linux` and OpenRazer issue `#2965`.
//!
//! All write commands are graded `single` in `protocol/ledger.toml` and stay gated behind
//! `NEURON_SENSA_WRITE=1` until live-verified on physical hardware.

#![forbid(unsafe_code)]

/// Razer USB Vendor ID.
pub const RAZER_VID: u16 = 0x1532;

/// Kraken V4 Pro OLED hub + wireless headset (`interface 4`, target byte `0x80` for headset).
pub const KRAKEN_V4_PRO_HUB_PID: u16 = 0x0568;

/// Kraken V4 Pro wired USB headset (`interface 5`, target byte `0x00`).
pub const KRAKEN_V4_PRO_WIRED_PID: u16 = 0x0567;

/// Fixed HID report length (bytes) for Kraken V4 Pro Report ID `0x02`.
pub const KRAKEN_REPORT_LEN: usize = 64;

/// Environment variable gating unproven Sensa HID writes (see `protocol/ledger.toml`).
pub const SENSA_WRITE_GATE_ENV: &str = "NEURON_SENSA_WRITE";

/// True when `NEURON_SENSA_WRITE` is explicitly enabled (`"1"` or `"true"`).
#[must_use]
pub fn sensa_writes_enabled() -> bool {
    std::env::var(SENSA_WRITE_GATE_ENV).is_ok_and(|v| {
        let v = v.trim();
        v == "1" || v.eq_ignore_ascii_case("true")
    })
}

/// True when `device` identifies a Sensa headset path whose HID writes stay gated behind
/// [`SENSA_WRITE_GATE_ENV`] (`1532:0568` hub or `1532:0567` wired Kraken V4 Pro).
#[must_use]
pub fn requires_sensa_gate(device: &str) -> bool {
    let vid = u16::from_str_radix(&crate::controls::vid_from_path(device), 16).ok();
    let pid = u16::from_str_radix(&crate::controls::pid_from_path(device), 16).ok();
    matches!(
        (vid, pid),
        (Some(RAZER_VID), Some(KRAKEN_V4_PRO_HUB_PID | KRAKEN_V4_PRO_WIRED_PID))
    )
}

/// Transport routing for Kraken V4 Pro packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KrakenLink {
    /// Wireless via OLED hub (`1532:0568`, interface 4, byte `[9] = 0x80`).
    WirelessHub,
    /// Direct USB cable (`1532:0567`, interface 5, byte `[9] = 0x00`).
    WiredUsb,
}

impl KrakenLink {
    /// Byte `[9]` routing target.
    pub fn target_byte(self) -> u8 {
        match self {
            Self::WirelessHub => 0x80,
            Self::WiredUsb => 0x00,
        }
    }
}

/// Kraken V4 Pro Sensa haptics profile presets (`8C 24 <n>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KrakenHapticsProfile {
    Controlled = 1,
    Balanced = 2,
    Dynamic = 3,
    Custom = 4,
}

impl KrakenHapticsProfile {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Controlled),
            2 => Some(Self::Balanced),
            3 => Some(Self::Dynamic),
            4 => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Two's-complement negative sum checksum at byte `[62]` used by Kraken V4 Pro haptics packets
/// (`0x8C` / `0x8A` / `0x8B`): `(-sum(report[10..62])) & 0xFF`.
#[must_use]
pub fn haptics_checksum(report: &[u8; KRAKEN_REPORT_LEN]) -> u8 {
    let sum = report[10..62]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// XOR checksum at byte `[62]` over `report[0..62]` used by general & RGB frame packets.
#[must_use]
pub fn xor_checksum(report: &[u8; KRAKEN_REPORT_LEN]) -> u8 {
    report[0..62].iter().fold(0u8, |acc, &b| acc ^ b)
}

fn build_haptics_packet(link: KrakenLink, payload: &[u8]) -> [u8; KRAKEN_REPORT_LEN] {
    let mut pkt = [0u8; KRAKEN_REPORT_LEN];
    pkt[0] = 0x02; // Report ID 2
    pkt[1] = 0x00;
    pkt[2] = 0x60;
    pkt[6] = 0x25;
    pkt[7] = 0x16;
    pkt[8] = 0x5F;
    pkt[9] = link.target_byte();
    let copy_len = payload.len().min(52);
    pkt[10..10 + copy_len].copy_from_slice(&payload[..copy_len]);
    pkt[62] = haptics_checksum(&pkt);
    pkt
}

/// Build `Get` haptics profile packet (`8C A4`).
pub fn build_get_profile(link: KrakenLink) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8C, 0xA4])
}

/// Build `Set` haptics profile packet (`8C 24 <1..4>`).
pub fn build_set_profile(link: KrakenLink, profile: KrakenHapticsProfile) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8C, 0x24, profile as u8])
}

/// Build `Get` custom frequency packet (`8C A3`).
pub fn build_get_custom_frequency(link: KrakenLink) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8C, 0xA3])
}

/// Build `Set` custom frequency packet (`8C 23 01 <hi> <lo>`, clamped to `40..=250` Hz).
pub fn build_set_custom_frequency(link: KrakenLink, hz: u16) -> [u8; KRAKEN_REPORT_LEN] {
    let clamped = hz.clamp(40, 250);
    let [hi, lo] = clamped.to_be_bytes();
    build_haptics_packet(link, &[0x8C, 0x23, 0x01, hi, lo])
}

/// Build `Get` custom bass volume packet (`8C 8C 01`).
pub fn build_get_custom_volume(link: KrakenLink) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8C, 0x8C, 0x01])
}

/// Build `Set` custom bass volume packet (`8C 0C 01 01 <hi> <lo>`, clamped to `0..=100`).
pub fn build_set_custom_volume(link: KrakenLink, volume: u16) -> [u8; KRAKEN_REPORT_LEN] {
    let clamped = volume.min(100);
    let [hi, lo] = clamped.to_be_bytes();
    build_haptics_packet(link, &[0x8C, 0x0C, 0x01, 0x01, hi, lo])
}

/// Build perception-volume "apply" packet (`8C 09 01 00 D8 00 43`).
/// Must be sent after haptics parameter changes so sliders take effect.
pub fn build_apply_haptics(link: KrakenLink) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8C, 0x09, 0x01, 0x00, 0xD8, 0x00, 0x43])
}

/// Build `Get` haptics intensity & enable state packet (`8B`).
pub fn build_get_intensity(link: KrakenLink) -> [u8; KRAKEN_REPORT_LEN] {
    build_haptics_packet(link, &[0x8B])
}

/// Build `Set` haptics enable & intensity packet (`8A 01 <on> <level>`).
/// `level == 0` disables haptics (`8A 01 00 00`); `1..=6` enables at that intensity.
pub fn build_set_intensity(link: KrakenLink, enabled: bool, level: u8) -> [u8; KRAKEN_REPORT_LEN] {
    if !enabled || level == 0 {
        build_haptics_packet(link, &[0x8A, 0x01, 0x00, 0x00])
    } else {
        build_haptics_packet(link, &[0x8A, 0x01, 0x01, level.clamp(1, 6)])
    }
}

/// Build Kraken V4 Pro 8-LED custom RGB frame (`class 0x0F, id 0x03`, XOR checksum).
pub fn build_rgb_frame(link: KrakenLink, leds: &[[u8; 3]; 8]) -> [u8; KRAKEN_REPORT_LEN] {
    let mut pkt = [0u8; KRAKEN_REPORT_LEN];
    pkt[0] = 0x02;
    pkt[2] = 0x60;
    pkt[6] = 0x21;
    pkt[7] = 0x0F;
    pkt[8] = 0x03;
    pkt[9] = link.target_byte();
    pkt[14] = 0x08;
    for (i, rgb) in leds.iter().enumerate() {
        let base = 15 + i * 3;
        pkt[base] = rgb[0];
        pkt[base + 1] = rgb[1];
        pkt[base + 2] = rgb[2];
    }
    pkt[62] = xor_checksum(&pkt);
    pkt
}

/// Parse a `0x8C` reply for `Get` profile (`8C A4`), verifying header class/id and checksum.
#[must_use]
pub fn parse_profile_reply(reply: &[u8; KRAKEN_REPORT_LEN]) -> Option<KrakenHapticsProfile> {
    if reply[0] != 0x02
        || reply[7] != 0x16
        || reply[8] != 0x5F
        || reply[10] != 0x8C
        || reply[11] != 0x01
        || reply[12] != 0xA4
    {
        return None;
    }
    if reply[62] != haptics_checksum(reply) {
        return None;
    }
    KrakenHapticsProfile::from_byte(reply[13])
}

/// Parse a `0x8B` reply for `Get` intensity & enable state, returning `(enabled, level)`.
#[must_use]
pub fn parse_intensity_reply(reply: &[u8; KRAKEN_REPORT_LEN]) -> Option<(bool, u8)> {
    if reply[0] != 0x02
        || reply[7] != 0x16
        || reply[8] != 0x5F
        || reply[10] != 0x8B
        || reply[11] != 0x01
        || reply[14] > 6
    {
        return None;
    }
    if reply[62] != haptics_checksum(reply) {
        return None;
    }
    Some((reply[13] != 0, reply[14]))
}

/// Gated wrapper for [`build_rgb_frame`]; returns `None` unless `NEURON_SENSA_WRITE` is set.
pub fn build_gated_rgb_frame(
    link: KrakenLink,
    leds: &[[u8; 3]; 8],
) -> Option<[u8; KRAKEN_REPORT_LEN]> {
    if !sensa_writes_enabled() {
        return None;
    }
    Some(build_rgb_frame(link, leds))
}

/// Stateful packet deduplicator for Kraken V4 Pro wideband haptics.
///
/// Tracks the last-sent quantized `(profile, hz, vol, level, active)` state so steady-state ticks
/// emit 0 HID packets (down from 5/tick), `SetProfile(Custom)` is sent only once, and transient
/// impulses are folded into effective amplitude.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KrakenWidebandState {
    pub active: bool,
    pub profile_is_custom: bool,
    pub hz: u16,
    pub vol: u16,
    pub level: u8,
    needs_disable: bool,
}

impl KrakenWidebandState {
    /// Reset cached hardware state (e.g., after USB replug, sleep/wake, or HID write error) so
    /// the next active update re-sends `SetProfile(Custom)` and full parameters, and a subsequent
    /// `OFF` still emits an explicit disable packet if haptics were active when the reset occurred.
    pub fn reset(&mut self) {
        let was_active = self.active || self.needs_disable;
        *self = Self {
            needs_disable: was_active,
            ..Self::default()
        };
    }

    /// Compute only the packets that changed since the previous call.
    #[must_use]
    pub fn diff_packets(
        &mut self,
        link: KrakenLink,
        amplitude: f32,
        frequency_hz: f32,
        transient: f32,
    ) -> Vec<[u8; KRAKEN_REPORT_LEN]> {
        let a = if amplitude.is_finite() { amplitude.clamp(0.0, 1.0) } else { 0.0 };
        let tr = if transient.is_finite() { transient.clamp(0.0, 1.0) } else { 0.0 };
        let eff_amp = if tr > 0.0 {
            crate::haptics::soft_clip(a + tr * 0.85, 0.72)
        } else {
            a
        };

        if eff_amp <= 0.01 {
            if !self.active && !self.needs_disable {
                return Vec::new();
            }
            self.active = false;
            self.needs_disable = false;
            self.vol = 0;
            self.level = 0;
            return vec![
                build_set_intensity(link, false, 0),
                build_apply_haptics(link),
            ];
        }

        let target_hz = if frequency_hz.is_finite() && frequency_hz > 0.0 {
            frequency_hz.round().clamp(40.0, 250.0) as u16
        } else if tr > 0.1 {
            160
        } else {
            100
        };
        let target_vol = (eff_amp * 100.0).round().clamp(0.0, 100.0) as u16;
        let target_level = ((eff_amp * 6.0).ceil().clamp(1.0, 6.0)) as u8;

        let mut pkts = Vec::new();
        if !self.profile_is_custom {
            pkts.push(build_set_profile(link, KrakenHapticsProfile::Custom));
            self.profile_is_custom = true;
        }
        if !self.active || self.hz != target_hz {
            pkts.push(build_set_custom_frequency(link, target_hz));
            self.hz = target_hz;
        }
        if !self.active || self.vol != target_vol {
            pkts.push(build_set_custom_volume(link, target_vol));
            self.vol = target_vol;
        }
        if !self.active || self.level != target_level {
            pkts.push(build_set_intensity(link, true, target_level));
            self.level = target_level;
        }
        self.active = true;
        self.needs_disable = false;
        if !pkts.is_empty() {
            pkts.push(build_apply_haptics(link));
        }
        pkts
    }

    /// Gated variant returning `None` when `NEURON_SENSA_WRITE` is disabled.
    #[must_use]
    pub fn diff_gated_packets(
        &mut self,
        link: KrakenLink,
        amplitude: f32,
        frequency_hz: f32,
        transient: f32,
    ) -> Option<Vec<[u8; KRAKEN_REPORT_LEN]>> {
        if !sensa_writes_enabled() {
            return None;
        }
        Some(self.diff_packets(link, amplitude, frequency_hz, transient))
    }
}

/// Convert a normalized WYVRN wideband haptic sample `(amplitude 0..1, frequency_hz)` into a
/// gated sequence of Kraken V4 Pro HID packets (custom profile + frequency + volume + intensity +
/// apply). Returns `None` if `NEURON_SENSA_WRITE` is not enabled.
#[must_use]
pub fn build_gated_wideband_update(
    link: KrakenLink,
    amplitude: f32,
    frequency_hz: f32,
) -> Option<Vec<[u8; KRAKEN_REPORT_LEN]>> {
    if !sensa_writes_enabled() {
        return None;
    }
    Some(build_wideband_update_unchecked(link, amplitude, frequency_hz))
}

/// Pure packet sequence builder for a wideband haptic sample (testable without env vars).
#[must_use]
pub fn build_wideband_update_unchecked(
    link: KrakenLink,
    amplitude: f32,
    frequency_hz: f32,
) -> Vec<[u8; KRAKEN_REPORT_LEN]> {
    let amp = if amplitude.is_finite() { amplitude.clamp(0.0, 1.0) } else { 0.0 };
    if amp <= 0.01 {
        return vec![
            build_set_intensity(link, false, 0),
            build_apply_haptics(link),
        ];
    }
    let hz = if frequency_hz.is_finite() && frequency_hz > 0.0 {
        frequency_hz.round().clamp(40.0, 250.0) as u16
    } else {
        100
    };
    let vol = (amp * 100.0).round().clamp(0.0, 100.0) as u16;
    let level = ((amp * 6.0).ceil() as u8).clamp(1, 6);
    vec![
        build_set_profile(link, KrakenHapticsProfile::Custom),
        build_set_custom_frequency(link, hz),
        build_set_custom_volume(link, vol),
        build_set_intensity(link, true, level),
        build_apply_haptics(link),
    ]
}


/// `WidebandSink` implementation for a Razer Kraken V4 Pro (`1532:0568` hub / `1532:0567` wired).
///
/// Wraps any 64-byte HID report writer closure `W` (real `hidapi`/`hidraw` transport or mock
/// recorder in tests), applies [`KrakenWidebandState`] steady-state packet deduplication, and
/// enforces the `NEURON_SENSA_WRITE` gate on every write.
pub struct KrakenV4ProSink<W>
where
    W: Fn(&[u8; KRAKEN_REPORT_LEN]) -> bool + Send + Sync,
{
    device_key: String,
    link: KrakenLink,
    /// Per-sink lock serializing state diffing and HID packet writes so a concurrent
    /// `set_wideband(active)` and `stop_all()` can never reorder packets on the wire.
    state: std::sync::Mutex<KrakenWidebandState>,
    write_report: W,
    /// Test-only bypass for verifying packet emission without mutating process env vars.
    allow_unchecked_for_test: bool,
}

impl<W> KrakenV4ProSink<W>
where
    W: Fn(&[u8; KRAKEN_REPORT_LEN]) -> bool + Send + Sync,
{
    /// Create a gated Kraken V4 Pro wideband haptics sink.
    pub fn new(device_key: impl Into<String>, link: KrakenLink, write_report: W) -> Self {
        Self {
            device_key: device_key.into(),
            link,
            state: std::sync::Mutex::new(KrakenWidebandState::default()),
            write_report,
            allow_unchecked_for_test: false,
        }
    }

    #[cfg(test)]
    fn new_for_test(device_key: impl Into<String>, link: KrakenLink, write_report: W) -> Self {
        Self {
            device_key: device_key.into(),
            link,
            state: std::sync::Mutex::new(KrakenWidebandState::default()),
            write_report,
            allow_unchecked_for_test: true,
        }
    }

    /// Emit `OFF` only if this sink previously drove the actuator or owes a disable.
    fn disable_if_active(&self) {
        let needs_off = {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.active || guard.needs_disable
        };
        if needs_off {
            let _ = crate::haptics::WidebandSink::set_wideband(
                self,
                &self.device_key,
                crate::haptics::WidebandHaptic::OFF,
            );
        }
    }
}

/// Match an enumerated HID collection for the Kraken V4 Pro wideband haptics pipe.
#[must_use]
pub fn match_kraken_link(info: &crate::transport::HidDeviceInfo) -> Option<KrakenLink> {
    if info.vid != RAZER_VID || !info.supports_output_report(0x02, KRAKEN_REPORT_LEN as u16) {
        return None;
    }
    let iface = info.interface();
    match info.pid {
        KRAKEN_V4_PRO_HUB_PID
            if iface == Some(4) || (iface.is_none() && info.usage_page >= 0xFF00) =>
        {
            Some(KrakenLink::WirelessHub)
        }
        KRAKEN_V4_PRO_WIRED_PID
            if iface == Some(5) || (iface.is_none() && info.usage_page >= 0xFF00) =>
        {
            Some(KrakenLink::WiredUsb)
        }
        _ => None,
    }
}

type KrakenTargetEntry = (crate::transport::DevicePath, String, KrakenLink);
type KrakenTargetCache = (Vec<KrakenTargetEntry>, std::time::Instant, u64);
type KrakenWriterFn = Box<dyn Fn(&[u8; KRAKEN_REPORT_LEN]) -> bool + Send + Sync>;

struct KrakenLiveHandle {
    sink: KrakenV4ProSink<KrakenWriterFn>,
}

impl Drop for KrakenLiveHandle {
    fn drop(&mut self) {
        self.sink.disable_if_active();
    }
}

type KrakenOpenMap =
    std::collections::HashMap<String, (u64, std::sync::Arc<KrakenLiveHandle>)>;
type KrakenThreadTxMap =
    std::collections::HashMap<String, (u64, Box<dyn crate::transport::Transport>)>;

static KRAKEN_DEVICE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static KRAKEN_TARGETS: std::sync::Mutex<Option<KrakenTargetCache>> = std::sync::Mutex::new(None);
static KRAKEN_OPEN: std::sync::Mutex<Option<KrakenOpenMap>> = std::sync::Mutex::new(None);
const KRAKEN_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

thread_local! {
    /// Per-thread open `Transport` handles (`dyn Transport` is `!Send`), keyed by lowercased path.
    static KRAKEN_TX: std::cell::RefCell<KrakenThreadTxMap> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn write_kraken_report(
    norm: &str,
    epoch: u64,
    path: &crate::transport::DevicePath,
    pkt: &[u8; KRAKEN_REPORT_LEN],
) -> bool {
    KRAKEN_TX.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.get(norm).is_some_and(|(opened_epoch, _)| *opened_epoch != epoch) {
            map.remove(norm);
        }
        if KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire) != epoch {
            return false;
        }
        if !map.contains_key(norm) {
            let Ok(tx) = crate::transport::open_path(path) else {
                return false;
            };
            map.insert(norm.to_string(), (epoch, tx));
        }
        let ok = map
            .get(norm)
            .is_some_and(|(_, tx)| tx.write_output(pkt).is_ok());
        if !ok {
            map.remove(norm);
        }
        ok
    })
}

fn invalidate_handles(disable_active: bool) {
    *KRAKEN_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let drained: Vec<_> = KRAKEN_OPEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .map(|m| m.drain().map(|(_, (_, h))| h).collect())
        .unwrap_or_default();
    if disable_active {
        // On sleep/resume the headset may still be attached and active; silence it before bumping
        // the epoch so stale handles are then invalidated cleanly.
        drop(drained);
        KRAKEN_DEVICE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    } else {
        KRAKEN_DEVICE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        drop(drained);
    }
    KRAKEN_TX.with(|cell| cell.borrow_mut().clear());
}

/// Invalidate cached Kraken V4 Pro targets and drop open handles after a HID topology change.
pub fn hid_topology_changed() {
    invalidate_handles(false);
}

/// Silence any active Kraken V4 Pro handle before resetting cached handles on suspend/resume.
pub fn suspend_resume_reset() {
    invalidate_handles(true);
}

fn kraken_targets() -> Vec<KrakenTargetEntry> {
    let epoch = KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    if let Some((entries, at, cached_epoch)) = KRAKEN_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        if *cached_epoch == epoch && (!entries.is_empty() || at.elapsed() < KRAKEN_CACHE_TTL) {
            return entries.clone();
        }
    }
    let found = crate::transport::enumerate()
        .map(|infos| {
            infos
                .into_iter()
                .filter_map(|info| {
                    let link = match_kraken_link(&info)?;
                    let key = info.path.as_os_str().to_string_lossy().into_owned();
                    Some((info.path, key, link))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire) == epoch {
        *KRAKEN_TARGETS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((found.clone(), std::time::Instant::now(), epoch));
    }
    found
}

fn kraken_handle_for(device: &str) -> Option<std::sync::Arc<KrakenLiveHandle>> {
    let norm = device.to_ascii_lowercase();
    let epoch = KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    let mut stale = None;
    {
        let mut open = KRAKEN_OPEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let map = open.get_or_insert_with(std::collections::HashMap::new);
        if let Some((opened_epoch, handle)) = map.get(&norm) {
            if *opened_epoch == epoch {
                return Some(std::sync::Arc::clone(handle));
            }
            stale = map.remove(&norm).map(|(_, h)| h);
        }
    }
    drop(stale);

    let (path, key, link) = kraken_targets()
        .into_iter()
        .find(|(_, k, _)| k.eq_ignore_ascii_case(device))?;
    if KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire) != epoch {
        return None;
    }
    let norm_for_writer = norm.clone();
    let writer: KrakenWriterFn =
        Box::new(move |pkt| write_kraken_report(&norm_for_writer, epoch, &path, pkt));
    let handle = std::sync::Arc::new(KrakenLiveHandle {
        sink: KrakenV4ProSink::new(key, link, writer),
    });
    if KRAKEN_DEVICE_EPOCH.load(std::sync::atomic::Ordering::Acquire) != epoch {
        return None;
    }
    let mut open = KRAKEN_OPEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = open.get_or_insert_with(std::collections::HashMap::new);
    Some(
        map.entry(norm)
            .or_insert_with(|| (epoch, handle))
            .1
            .clone(),
    )
}

struct KrakenV4ProWideband;

impl crate::haptics::WidebandSink for KrakenV4ProWideband {
    fn owns_wideband(&self, device: &str) -> bool {
        kraken_targets()
            .iter()
            .any(|(_, k, _)| k.eq_ignore_ascii_case(device))
    }

    fn set_wideband(&self, device: &str, sample: crate::haptics::WidebandHaptic) -> bool {
        if !sensa_writes_enabled() {
            // Only consult an already-open handle so a mid-session gate flip can still emit OFF,
            // without opening the headset HID pipe while the gate is closed.
            let norm = device.to_ascii_lowercase();
            let existing = KRAKEN_OPEN
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|m| m.get(&norm))
                .map(|(_, h)| std::sync::Arc::clone(h));
            return existing.is_some_and(|h| h.sink.set_wideband(device, sample));
        }
        let Some(handle) = kraken_handle_for(device) else {
            return false;
        };
        handle.sink.set_wideband(device, sample)
    }

    fn wideband_devices(&self) -> Vec<String> {
        kraken_targets().into_iter().map(|(_, k, _)| k).collect()
    }
}

/// Register the live Kraken V4 Pro wideband Sensa backend with [`crate::haptics`] (idempotent).
///
/// Writes remain gated by `NEURON_SENSA_WRITE=1` and `safety::gate_write` inside
/// [`KrakenV4ProSink::set_wideband`] until verified on physical hardware.
pub fn register_wideband() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        crate::haptics::register_wideband(Box::new(KrakenV4ProWideband));
    });
}

impl<W> crate::haptics::WidebandSink for KrakenV4ProSink<W>
where
    W: Fn(&[u8; KRAKEN_REPORT_LEN]) -> bool + Send + Sync,
{
    fn owns_wideband(&self, device: &str) -> bool {
        device.eq_ignore_ascii_case(&self.device_key)
    }

    fn set_wideband(&self, device: &str, sample: crate::haptics::WidebandHaptic) -> bool {
        if !device.eq_ignore_ascii_case(&self.device_key) {
            return false;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = *guard;
        let pkts = next.diff_packets(
            self.link,
            sample.amplitude,
            sample.frequency_hz,
            sample.transient,
        );
        let is_disable = !next.active;
        if !self.allow_unchecked_for_test {
            let class = if is_disable {
                crate::safety::WriteClass::BlackoutOrRelease
            } else {
                crate::safety::WriteClass::HardwareConfig
            };
            if crate::safety::gate_write(class, Some(crate::dialect::RAZER_VID)).is_err() {
                return false;
            }
        }
        // Always permit disabling an already-active/dirty actuator even if NEURON_SENSA_WRITE
        // was cleared mid-session, so stop_all() and teardown can never leave hardware buzzing.
        if !self.allow_unchecked_for_test
            && !sensa_writes_enabled()
            && !(is_disable && (guard.active || guard.needs_disable))
        {
            return false;
        }
        for (i, pkt) in pkts.iter().enumerate() {
            if !(self.write_report)(pkt) {
                let must_disable = guard.active || guard.needs_disable || is_disable || i > 0;
                guard.reset();
                if must_disable {
                    guard.needs_disable = true;
                }
                return false;
            }
        }
        *guard = next;
        true
    }

    fn wideband_devices(&self) -> Vec<String> {
        vec![self.device_key.clone()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haptics_checksum_is_negative_sum_over_bytes_10_to_61() {
        let pkt = build_apply_haptics(KrakenLink::WirelessHub);
        assert_eq!(pkt[0], 0x02);
        assert_eq!(pkt[6], 0x25);
        assert_eq!(pkt[7], 0x16);
        assert_eq!(pkt[8], 0x5F);
        assert_eq!(pkt[9], 0x80);
        assert_eq!(&pkt[10..17], &[0x8C, 0x09, 0x01, 0x00, 0xD8, 0x00, 0x43]);
        // Sum of [0x8C, 0x09, 0x01, 0x00, 0xD8, 0x00, 0x43] = 0x1B1 -> low byte 0xB1 -> -0xB1 = 0x4F.
        assert_eq!(pkt[62], 0x4F);
    }

    #[test]
    fn wired_vs_hub_routing_and_clamping() {
        let p_freq = build_set_custom_frequency(KrakenLink::WiredUsb, 500);
        assert_eq!(p_freq[9], 0x00);
        assert_eq!(&p_freq[10..15], &[0x8C, 0x23, 0x01, 0x00, 0xFA]); // 250 Hz clamped
        assert_eq!(p_freq[62], haptics_checksum(&p_freq));

        let p_vol = build_set_custom_volume(KrakenLink::WirelessHub, 150);
        assert_eq!(&p_vol[10..16], &[0x8C, 0x0C, 0x01, 0x01, 0x00, 0x64]); // 100 clamped

        let p_off = build_set_intensity(KrakenLink::WirelessHub, false, 4);
        assert_eq!(&p_off[10..14], &[0x8A, 0x01, 0x00, 0x00]);
    }

    #[test]
    fn rgb_frame_uses_xor_checksum_and_link_target() {
        let leds = [[255, 0, 128]; 8];
        let hub = build_rgb_frame(KrakenLink::WirelessHub, &leds);
        assert_eq!(hub[7], 0x0F);
        assert_eq!(hub[8], 0x03);
        assert_eq!(hub[9], 0x80);
        assert_eq!(hub[14], 0x08);
        assert_eq!(&hub[15..18], &[255, 0, 128]);
        assert_eq!(hub[62], xor_checksum(&hub));

        let wired = build_rgb_frame(KrakenLink::WiredUsb, &leds);
        assert_eq!(wired[9], 0x00);
        assert_eq!(wired[62], xor_checksum(&wired));
    }

    #[test]
    fn parses_profile_and_intensity_replies_and_rejects_bad_headers() {
        let mut rep = [0u8; KRAKEN_REPORT_LEN];
        rep[0] = 0x02;
        rep[7] = 0x16;
        rep[8] = 0x5F;
        rep[10] = 0x8C;
        rep[11] = 0x01;
        rep[12] = 0xA4;
        rep[13] = 4;
        rep[62] = haptics_checksum(&rep);
        assert_eq!(parse_profile_reply(&rep), Some(KrakenHapticsProfile::Custom));

        let mut bad_class = rep;
        bad_class[7] = 0x0F;
        assert_eq!(parse_profile_reply(&bad_class), None);

        let mut rep2 = [0u8; KRAKEN_REPORT_LEN];
        rep2[0] = 0x02;
        rep2[7] = 0x16;
        rep2[8] = 0x5F;
        rep2[10] = 0x8B;
        rep2[11] = 0x01;
        rep2[13] = 1;
        rep2[14] = 5;
        rep2[62] = haptics_checksum(&rep2);
        assert_eq!(parse_intensity_reply(&rep2), Some((true, 5)));

        let mut bad_level = rep2;
        bad_level[14] = 9;
        bad_level[62] = haptics_checksum(&bad_level);
        assert_eq!(parse_intensity_reply(&bad_level), None);
    }

    #[test]
    fn wideband_state_deduplicates_steady_state_and_folds_transients() {
        let mut st = KrakenWidebandState::default();
        let p1 = st.diff_packets(KrakenLink::WirelessHub, 0.5, 120.0, 0.0);
        assert_eq!(p1.len(), 5, "initial play sends profile+freq+vol+intensity+apply");

        let p2 = st.diff_packets(KrakenLink::WirelessHub, 0.5, 120.0, 0.0);
        assert!(p2.is_empty(), "steady-state tick must emit 0 packets");

        let p3 = st.diff_packets(KrakenLink::WirelessHub, 0.5, 180.0, 0.0);
        assert_eq!(p3.len(), 2, "frequency-only change emits freq+apply");

        let p4 = st.diff_packets(KrakenLink::WirelessHub, 0.0, 0.0, 0.8);
        assert!(!p4.is_empty(), "transient-only shock keeps actuator active");

        let p5 = st.diff_packets(KrakenLink::WirelessHub, 0.0, 0.0, 0.0);
        assert_eq!(p5.len(), 2, "silence emits off+apply once");

        let p6 = st.diff_packets(KrakenLink::WirelessHub, 0.0, 0.0, 0.0);
        assert!(p6.is_empty(), "repeated silence emits 0 packets");
    }

    #[test]
    fn kraken_sink_deduplicates_writes_and_respects_write_gate() {
        use crate::haptics::{WidebandHaptic, WidebandSink};
        use std::sync::{Arc, Mutex};

        let log: Arc<Mutex<Vec<[u8; KRAKEN_REPORT_LEN]>>> = Arc::new(Mutex::new(Vec::new()));
        let log_c = Arc::clone(&log);
        let sink = KrakenV4ProSink::new_for_test(
            "kraken-v4-pro-0568",
            KrakenLink::WirelessHub,
            move |pkt| {
                log_c.lock().unwrap().push(*pkt);
                true
            },
        );
        assert!(sink.owns_wideband("kraken-v4-pro-0568"));
        assert!(!sink.owns_wideband("other"));

        let s1 = WidebandHaptic { amplitude: 0.6, frequency_hz: 110.0, transient: 0.0 };
        assert!(sink.set_wideband("kraken-v4-pro-0568", s1));
        assert_eq!(log.lock().unwrap().len(), 5);

        // Identical sample -> 0 additional HID writes.
        assert!(sink.set_wideband("kraken-v4-pro-0568", s1));
        assert_eq!(log.lock().unwrap().len(), 5);

        // Silence -> 2 writes (intensity off + apply), then 0 on repeated silence.
        assert!(sink.set_wideband("kraken-v4-pro-0568", WidebandHaptic::OFF));
        assert_eq!(log.lock().unwrap().len(), 7);
        assert!(sink.set_wideband("kraken-v4-pro-0568", WidebandHaptic::OFF));
        assert_eq!(log.lock().unwrap().len(), 7);
    }

    #[test]
    fn nan_amplitude_never_emits_active_buzz_and_reset_resends_profile() {
        let pkts = build_wideband_update_unchecked(KrakenLink::WirelessHub, f32::NAN, 120.0);
        assert_eq!(pkts.len(), 2, "NaN amplitude must emit silence (intensity off + apply)");
        assert_eq!(pkts[0][10], 0x8A);
        assert_eq!(pkts[0][14], 0x00, "NaN must disable haptics, not set level 1");

        let mut st = KrakenWidebandState::default();
        let p1 = st.diff_packets(KrakenLink::WirelessHub, 0.6, 120.0, 0.0);
        assert!(p1.iter().any(|p| p[10] == 0x8C));
        st.reset();
        let p2 = st.diff_packets(KrakenLink::WirelessHub, 0.6, 120.0, 0.0);
        assert!(p2.iter().any(|p| p[10] == 0x8C), "reset() must re-send SetProfile(Custom)");
    }

    #[test]
    fn kraken_sink_resets_state_on_write_failure_and_recovers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use crate::haptics::{WidebandHaptic, WidebandSink};

        let should_succeed = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicUsize::new(0));
        let ok_flag = Arc::clone(&should_succeed);
        let cnt = Arc::clone(&writes);
        let sink = KrakenV4ProSink::new_for_test(
            "kraken-test",
            KrakenLink::WirelessHub,
            move |_pkt| {
                cnt.fetch_add(1, Ordering::Relaxed);
                ok_flag.load(Ordering::Relaxed)
            },
        );
        let sample = WidebandHaptic { amplitude: 0.7, frequency_hz: 120.0, transient: 0.2 };
        assert!(!sink.set_wideband("kraken-test", sample));
        let after_fail = writes.load(Ordering::Relaxed);
        assert_eq!(after_fail, 1, "first packet fails and aborts");

        should_succeed.store(true, Ordering::Relaxed);
        assert!(sink.set_wideband("kraken-test", sample));
        assert!(
            writes.load(Ordering::Relaxed) > after_fail + 1,
            "state reset on failure must re-send SetProfile + parameters on recovery"
        );

        // Case-insensitive Windows HID path matching + explicit OFF after a mid-stream reset.
        assert!(sink.owns_wideband("KRAKEN-TEST"));
        should_succeed.store(false, Ordering::Relaxed);
        assert!(!sink.set_wideband("KRAKEN-TEST", WidebandHaptic { amplitude: 0.9, frequency_hz: 150.0, transient: 0.0 }));
        should_succeed.store(true, Ordering::Relaxed);
        let before_off = writes.load(Ordering::Relaxed);
        assert!(sink.set_wideband("KRAKEN-TEST", WidebandHaptic::OFF));
        assert_eq!(
            writes.load(Ordering::Relaxed) - before_off,
            2,
            "OFF after failed active write must still emit intensity=0 + apply"
        );
    }

    #[test]
    fn kraken_sink_serializes_concurrent_active_and_off_writes() {
        use crate::haptics::{WidebandHaptic, WidebandSink};
        use std::sync::{Arc, Mutex};

        let wire: Arc<Mutex<Vec<(u8, u8, u8)>>> = Arc::new(Mutex::new(Vec::new()));
        let wire_c = Arc::clone(&wire);
        let sink = Arc::new(KrakenV4ProSink::new_for_test(
            "kraken-serial",
            KrakenLink::WirelessHub,
            move |pkt| {
                // Simulate a slow HID write on active packets so an unserialized OFF would race ahead.
                if pkt[10] == 0x8C {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                wire_c.lock().unwrap().push((pkt[10], pkt[12], pkt[13]));
                true
            },
        ));

        let s_active = Arc::clone(&sink);
        let t1 = std::thread::spawn(move || {
            s_active.set_wideband(
                "kraken-serial",
                WidebandHaptic { amplitude: 0.8, frequency_hz: 120.0, transient: 0.0 },
            );
        });
        std::thread::sleep(std::time::Duration::from_millis(1));
        sink.set_wideband("kraken-serial", WidebandHaptic::OFF);
        t1.join().unwrap();

        // Regardless of which thread acquired the lock first, if active ran first, OFF must be
        // strictly after active's apply; no interleaved partial sequence may occur.
        let log = wire.lock().unwrap();
        // Every active sequence ends with apply (0x8C, 0x01, 0x00) and OFF is (0x8A, 0x00, 0x00) + apply.
        let last_intensity = log.iter().rev().find(|&&(cmd, _, _)| cmd == 0x8A).copied();
        if log.len() > 5 {
            assert_eq!(last_intensity, Some((0x8A, 0x00, 0x00)), "final intensity must be OFF: {log:?}");
        }
    }

    #[test]
    fn failed_off_write_retries_disable_on_next_off_and_full_amp_reaches_100() {
        use crate::haptics::{WidebandHaptic, WidebandSink};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        // Full amplitude with zero transient must reach vol=100 (no double soft-clip).
        let mut st = KrakenWidebandState::default();
        let pkts = st.diff_packets(KrakenLink::WirelessHub, 1.0, 120.0, 0.0);
        assert_eq!(st.vol, 100);
        assert_eq!(st.level, 6);
        assert!(!pkts.is_empty());

        let allow = Arc::new(AtomicBool::new(true));
        let writes = Arc::new(AtomicUsize::new(0));
        let allow_c = Arc::clone(&allow);
        let writes_c = Arc::clone(&writes);
        let sink = KrakenV4ProSink::new_for_test(
            "kraken-off-retry",
            KrakenLink::WirelessHub,
            move |_pkt| {
                writes_c.fetch_add(1, Ordering::Relaxed);
                allow_c.load(Ordering::Relaxed)
            },
        );

        // Turn motor ON cleanly.
        assert!(sink.set_wideband(
            "kraken-off-retry",
            WidebandHaptic { amplitude: 0.8, frequency_hz: 120.0, transient: 0.0 },
        ));
        // Simulate transient wireless drop during OFF.
        allow.store(false, Ordering::Relaxed);
        assert!(!sink.set_wideband("kraken-off-retry", WidebandHaptic::OFF));

        // Link recovers: the next OFF MUST emit [intensity=0, apply], not 0 packets!
        allow.store(true, Ordering::Relaxed);
        let before = writes.load(Ordering::Relaxed);
        assert!(sink.set_wideband("kraken-off-retry", WidebandHaptic::OFF));
        assert_eq!(
            writes.load(Ordering::Relaxed) - before,
            2,
            "OFF after a failed OFF must still emit [intensity=0, apply]"
        );
    }

    #[test]
    fn partial_on_write_failure_marks_needs_disable_for_next_off() {
        use crate::haptics::{WidebandHaptic, WidebandSink};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let fail_on_apply = Arc::new(AtomicBool::new(true));
        let calls_c = Arc::clone(&calls);
        let fail_c = Arc::clone(&fail_on_apply);
        let sink = KrakenV4ProSink::new_for_test(
            "kraken-partial-on",
            KrakenLink::WirelessHub,
            move |_pkt| {
                let idx = calls_c.fetch_add(1, Ordering::Relaxed);
                // Let packets 0..3 hit the wire, fail on packet 4 (Apply).
                !(fail_c.load(Ordering::Relaxed) && idx == 4)
            },
        );
        let on = WidebandHaptic { amplitude: 0.7, frequency_hz: 120.0, transient: 0.0 };
        assert!(!sink.set_wideband("kraken-partial-on", on));
        assert_eq!(calls.load(Ordering::Relaxed), 5);

        // Now link recovers and stop_all() sends OFF -> MUST emit [intensity=0, apply]!
        fail_on_apply.store(false, Ordering::Relaxed);
        let before = calls.load(Ordering::Relaxed);
        assert!(sink.set_wideband("kraken-partial-on", WidebandHaptic::OFF));
        assert_eq!(
            calls.load(Ordering::Relaxed) - before,
            2,
            "partial ON write failure must schedule disable retry on next OFF"
        );
    }

    #[test]
    fn match_kraken_link_filters_pid_interface_and_report_len() {
        let mk = |vid, pid, usage_page, output_len, path: &str| crate::transport::HidDeviceInfo {
            vid,
            pid,
            usage_page,
            usage: 0x01,
            feature_len: 0,
            input_len: 0,
            output_len,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: std::collections::BTreeMap::new(),
            feature_reports: std::collections::BTreeMap::new(),
            path: crate::transport::DevicePath::from_str_for_tests(path),
            product: String::new(),
        };
        assert_eq!(
            match_kraken_link(&mk(0x1532, 0x0568, 0xFF00, 64, r"\\?\hid#vid_1532&pid_0568&mi_04#a#{g}")),
            Some(KrakenLink::WirelessHub)
        );
        assert_eq!(
            match_kraken_link(&mk(0x1532, 0x0568, 0xFF00, 64, r"\\?\hid#vid_1532&pid_0568&mi_03#a#{g}")),
            None,
            "wrong interface must not match hub haptics"
        );
        assert_eq!(
            match_kraken_link(&mk(0x1532, 0x0567, 0xFF00, 64, "/sys/devices/pci/1-2/1-2:1.5/0003:1532:0567.0001/hidraw/hidraw0")),
            Some(KrakenLink::WiredUsb)
        );
        assert_eq!(
            match_kraken_link(&mk(0x1532, 0x0567, 0xFF00, 32, r"\\?\hid#vid_1532&pid_0567&mi_05#a#{g}")),
            None,
            "short output report must not match"
        );
        assert_eq!(
            match_kraken_link(&mk(0x1532, 0x0568, 0x000C, 64, r"\\?\hid#vid_1532&pid_0568#a#{g}")),
            None,
            "consumer page without interface must not match"
        );
        let mut wrong_rid = mk(0x1532, 0x0568, 0xFF00, 64, r"\\?\hid#vid_1532&pid_0568&mi_04#a#{g}");
        wrong_rid.output_reports.insert(0x01, 64);
        assert_eq!(
            match_kraken_link(&wrong_rid),
            None,
            "interface 4 collection declaring only Report ID 0x01 must not match Report ID 0x02"
        );
        wrong_rid.output_reports.insert(0x02, 64);
        assert_eq!(match_kraken_link(&wrong_rid), Some(KrakenLink::WirelessHub));
    }

    #[test]
    fn requires_sensa_gate_scopes_strictly_to_kraken_v4_pro() {
        assert!(requires_sensa_gate(r"\\?\hid#vid_1532&pid_0568&mi_04#a#{g}"));
        assert!(requires_sensa_gate(r"\\?\hid#vid_1532&pid_0567&mi_05#a#{g}"));
        assert!(!requires_sensa_gate(r"\\?\hid#vid_057e&pid_2009#7&1234&0&0000#{g}"));
        assert!(!requires_sensa_gate(r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002057e_pid&0330#8&abc&0&0000#{g}"));
        assert!(!requires_sensa_gate("gameinput#24c6:543a#0011223344556677"));
    }
}
