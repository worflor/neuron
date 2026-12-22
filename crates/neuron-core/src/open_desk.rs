// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Open Smart-Desk Standards, Circadian Sync & WCAG 2.3.1 Safety Floor.
//!
//! Pure, zero-new-dependency helpers uniting Neuron's local-first lighting & workspace engine:
//! 1. **WCAG 2.3.1 Level A 3 Hz Flash Safety Limiter (`FlashRateLimiter`)**: enforces `<= 3`
//!    flashes per rolling `1000 ms` window across any lighting/beacon sink to prevent
//!    photosensitive hazards.
//! 2. **Cross-Device Circadian Curve (`circadian_kelvin_and_brightness`)**: smooth solar color
//!    temperature (`2700K..=6500K`) + brightness for syncing DDC/CI monitors and desk lamps.
//! 3. **OpenRGB SDK Clean-Room Framing** (`127.0.0.1:6742`, `"ORGB"` 16-byte header, zero GPL dep).
//! 4. **Home Assistant MQTT Discovery** topic/JSON builder (exposes Neuron desk sensors/lights).
//! 5. **Philips Hue CLIP v2** local REST path builder (`/clip/v2/resource/light/<id>`).

// ============================================================================
// 1. WCAG 2.3.1 Level A Photosensitive Flash Rate Limiter (<= 3 Hz)
// ============================================================================

/// Zero-allocation rolling 1-second rate limiter enforcing the WCAG 2.3.1 Level A safety floor
/// of at most **3 luminance flashes in any 1000 ms window**.
#[derive(Debug, Default, Clone)]
pub struct FlashRateLimiter {
    timestamps_ms: [u64; 3],
    head: u8,
    count: u8,
}

impl FlashRateLimiter {
    /// Returns `true` and records `now_ms` if another flash transition is safe; returns `false`
    /// if 3 transitions have already occurred within the trailing `1000 ms` or if `now_ms`
    /// moves backward relative to the last recorded flash.
    pub fn allow_flash(&mut self, now_ms: u64) -> bool {
        if self.count > 0 {
            let newest_idx = if self.count < 3 {
                usize::from(self.count - 1)
            } else {
                (usize::from(self.head) + 2) % 3
            };
            if now_ms < self.timestamps_ms[newest_idx] {
                return false;
            }
        }
        if self.count < 3 {
            self.timestamps_ms[usize::from(self.count)] = now_ms;
            self.count += 1;
            return true;
        }
        let head = usize::from(self.head);
        let oldest = self.timestamps_ms[head];
        if now_ms.saturating_sub(oldest) >= 1000 {
            self.timestamps_ms[head] = now_ms;
            self.head = (self.head + 1) % 3;
            true
        } else {
            false
        }
    }
}

/// Detect whether transitioning between two RGB colors is a high-saturation red flash hazard
/// (WCAG 2.3.1 red-flash guard: saturated red delta exceeding threshold).
#[must_use]
pub fn is_saturated_red_flash(prev: [u8; 3], next: [u8; 3]) -> bool {
    let is_sat_red = |c: [u8; 3]| {
        let r = u16::from(c[0]);
        let g = u16::from(c[1]);
        let b = u16::from(c[2]);
        let sum = r + g + b;
        sum > 0 && r * 10 >= sum * 8 && r >= 128
    };
    (is_sat_red(prev) || is_sat_red(next))
        && prev[0].abs_diff(next[0]) >= 64
}

/// Zero-allocation per-sink lighting accessibility guard enforcing:
/// - `AccessibilityPrefs::max_brightness_pct` luminance ceiling,
/// - WCAG 2.3.1 Level A `<= 3 Hz` flash rate limit ([`FlashRateLimiter`]),
/// - saturated-red flash blocking when `reduced_motion` is enabled,
/// - anchor-based sub-threshold ramping detection so multi-step high-rate ramps cannot bypass the limiter.
#[derive(Debug, Default, Clone)]
pub struct AccessibilityLightingGuard {
    prev_mean: Option<[u8; 3]>,
    prev_even_mean: Option<[u8; 3]>,
    prev_odd_mean: Option<[u8; 3]>,
    anchor_mean: Option<[u8; 3]>,
    anchor_ms: u64,
    limiter: FlashRateLimiter,
}

impl AccessibilityLightingGuard {
    /// Filter a resampled RGB slice in place before wire transmit.
    /// Holds the previous safe color instead of emitting a hazardous flash.
    pub fn filter_frame(
        &mut self,
        pixels: &mut [[u8; 3]],
        prefs: crate::ambient_workplace::AccessibilityPrefs,
        now_ms: u64,
    ) {
        if pixels.is_empty() {
            return;
        }
        let max_pct = prefs.max_brightness_pct.clamp(10, 100);
        // Single fused pass: optional brightness scaling + global mean + even/odd spatial means
        // (catches checkerboard / half-strip strobes whose global mean stays constant).
        let (next, next_even, next_odd) = if pixels.len() == 1 {
            if max_pct < 100 {
                let pct = u16::from(max_pct);
                let px = &mut pixels[0];
                px[0] = ((u16::from(px[0]) * pct + 50) / 100) as u8;
                px[1] = ((u16::from(px[1]) * pct + 50) / 100) as u8;
                px[2] = ((u16::from(px[2]) * pct + 50) / 100) as u8;
            }
            let p = pixels[0];
            (p, p, p)
        } else {
            let (mut er, mut eg, mut eb, mut ec) = (0u64, 0u64, 0u64, 0u64);
            let (mut or, mut og, mut ob, mut oc) = (0u64, 0u64, 0u64, 0u64);
            let pct = u16::from(max_pct);
            for (i, px) in pixels.iter_mut().enumerate() {
                if max_pct < 100 {
                    px[0] = ((u16::from(px[0]) * pct + 50) / 100) as u8;
                    px[1] = ((u16::from(px[1]) * pct + 50) / 100) as u8;
                    px[2] = ((u16::from(px[2]) * pct + 50) / 100) as u8;
                }
                if (i & 1) == 0 {
                    er += u64::from(px[0]);
                    eg += u64::from(px[1]);
                    eb += u64::from(px[2]);
                    ec += 1;
                } else {
                    or += u64::from(px[0]);
                    og += u64::from(px[1]);
                    ob += u64::from(px[2]);
                    oc += 1;
                }
            }
            let total = ec + oc;
            let next = [
                ((er + or) / total) as u8,
                ((eg + og) / total) as u8,
                ((eb + ob) / total) as u8,
            ];
            let avg = |r: u64, g: u64, b: u64, c: u64| match (r.checked_div(c), g.checked_div(c), b.checked_div(c)) {
                (Some(rr), Some(gg), Some(bb)) => [rr as u8, gg as u8, bb as u8],
                _ => next,
            };
            (next, avg(er, eg, eb, ec), avg(or, og, ob, oc))
        };
        if let Some(prev) = self.prev_mean {
            if now_ms >= self.anchor_ms && now_ms - self.anchor_ms >= 1000 {
                self.anchor_mean = Some(prev);
                self.anchor_ms = now_ms;
            }
            let anchor = self.anchor_mean.unwrap_or(prev);
            let delta = |a: [u8; 3], b: [u8; 3]| {
                a[0].abs_diff(b[0])
                    .max(a[1].abs_diff(b[1]))
                    .max(a[2].abs_diff(b[2]))
            };
            let spatial_delta = self
                .prev_even_mean
                .map_or(0, |pe| delta(pe, next_even))
                .max(self.prev_odd_mean.map_or(0, |po| delta(po, next_odd)));
            let lum_delta = delta(prev, next).max(delta(anchor, next)).max(spatial_delta);
            let red_hazard = is_saturated_red_flash(prev, next)
                || is_saturated_red_flash(anchor, next);
            let is_flash = lum_delta >= 32 || red_hazard;
            if is_flash {
                let blocked =
                    (prefs.reduced_motion && red_hazard) || !self.limiter.allow_flash(now_ms);
                if blocked {
                    for px in pixels.iter_mut() {
                        *px = prev;
                    }
                    return;
                }
                self.anchor_mean = Some(next);
                self.anchor_ms = now_ms;
            }
        } else {
            self.anchor_mean = Some(next);
            self.anchor_ms = now_ms;
        }
        self.prev_mean = Some(next);
        self.prev_even_mean = Some(next_even);
        self.prev_odd_mean = Some(next_odd);
    }
}

// ============================================================================
// 2. Cross-Device Circadian Color-Temperature Curve (2700K..=6500K)
// ============================================================================

/// Compute a smooth circadian `(kelvin, brightness_pct)` target from `hour_of_day` (`0.0..24.0`).
/// Peaks at `6500 K / 100%` midday and warms down to `2700 K / 35%` overnight.
/// Non-finite hours fall back safely to midday (`13.0`).
#[must_use]
pub fn circadian_kelvin_and_brightness(hour_of_day: f32) -> (u16, u8) {
    let h = if hour_of_day.is_finite() {
        hour_of_day.rem_euclid(24.0)
    } else {
        13.0
    };
    // Smooth cosine curve peaking at 13:00 (0.0 -> trough at 01:00).
    let phase = ((h - 13.0) / 24.0) * core::f32::consts::TAU;
    let level = ((phase.cos() + 1.0) * 0.5).clamp(0.0, 1.0);
    let kelvin = (2700.0 + level * (6500.0 - 2700.0)).round() as u16;
    let brightness = (35.0 + level * 65.0).round() as u8;
    (kelvin.clamp(2700, 6500), brightness.clamp(35, 100))
}

/// Compute a circadian `(kelvin, brightness_pct)` target respecting user brightness bounds
/// (`min_brightness_pct..=max_brightness_pct`) and guarding against `NaN`/infinite hours.
#[must_use]
pub fn circadian_target_with_prefs(
    hour_of_day: f32,
    max_brightness_pct: u8,
    min_brightness_pct: u8,
) -> (u16, u8) {
    let h = if hour_of_day.is_finite() {
        hour_of_day.rem_euclid(24.0)
    } else {
        13.0
    };
    let (kelvin, raw_b) = circadian_kelvin_and_brightness(h);
    let hi = max_brightness_pct.clamp(10, 100);
    let lo = min_brightness_pct.min(hi);
    (kelvin, raw_b.clamp(lo, hi))
}

// ============================================================================
// 3. OpenRGB SDK Clean-Room Packet Framing (TCP 6742, "ORGB" 16-byte header)
// ============================================================================

pub const OPENRGB_DEFAULT_PORT: u16 = 6742;
pub const OPENRGB_MAGIC: [u8; 4] = *b"ORGB";
pub const OPENRGB_CMD_SET_PROTOCOL_VERSION: u32 = 40;
pub const OPENRGB_CMD_REQUEST_CONTROLLER_COUNT: u32 = 0;

/// Encode one 16-byte OpenRGB SDK header followed by `payload`.
#[must_use]
pub fn encode_openrgb_packet(device_idx: u32, packet_id: u32, payload: &[u8]) -> Vec<u8> {
    let bounded_len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let body = &payload[..bounded_len as usize];
    let mut out = Vec::with_capacity(16 + body.len());
    out.extend_from_slice(&OPENRGB_MAGIC);
    out.extend_from_slice(&device_idx.to_le_bytes());
    out.extend_from_slice(&packet_id.to_le_bytes());
    out.extend_from_slice(&bounded_len.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Encode an OpenRGB protocol-version negotiation packet (`SET_PROTOCOL_VERSION = 40`).
#[must_use]
pub fn encode_openrgb_set_version(version: u32) -> Vec<u8> {
    encode_openrgb_packet(0, OPENRGB_CMD_SET_PROTOCOL_VERSION, &version.to_le_bytes())
}

// ============================================================================
// 4. Home Assistant MQTT Discovery Topic & Payload Builder
// ============================================================================

/// Build a Home Assistant MQTT Discovery config topic (`<prefix>/<component>/<node>/<object>/config`).
#[must_use]
pub fn ha_mqtt_discovery_topic(
    prefix: &str,
    component: &str,
    node_id: &str,
    object_id: &str,
) -> String {
    let clean = |v: &str| -> String {
        v.chars()
            .filter(|c| !matches!(c, '/' | '+' | '#' | '\0'))
            .collect()
    };
    format!(
        "{}/{}/{}/{}/config",
        clean(prefix),
        clean(component),
        clean(node_id),
        clean(object_id)
    )
}

pub(crate) fn escape_json_str(s: &str) -> String {
    use core::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Build a minimal Home Assistant MQTT Discovery JSON payload linking a Neuron entity to one device.
#[must_use]
pub fn ha_mqtt_sensor_config_json(
    node_id: &str,
    object_id: &str,
    name: &str,
    state_topic: &str,
    unit: &str,
) -> String {
    let e_node = escape_json_str(node_id);
    let e_obj = escape_json_str(object_id);
    let e_name = escape_json_str(name);
    let e_topic = escape_json_str(state_topic);
    let e_unit = escape_json_str(unit);
    format!(
        r#"{{"name":"{e_name}","unique_id":"neuron_{e_node}_{e_obj}","state_topic":"{e_topic}","unit_of_measurement":"{e_unit}","availability_topic":"neuron/{e_node}/status","dev":{{"ids":["neuron_{e_node}"],"name":"Neuron Desk","mf":"Woflo Labs"}}}}"#
    )
}

// ============================================================================
// 5. Philips Hue CLIP v2 Local REST Path Helper
// ============================================================================

/// Build a Philips Hue CLIP v2 local resource path (sanitizes `resource_id` to safe chars).
#[must_use]
pub fn hue_clip_v2_light_path(light_id: &str) -> String {
    let safe: String = light_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(64)
        .collect();
    format!("/clip/v2/resource/light/{safe}")
}

// ============================================================================
// 6. Adaptive Wireless Polling-Rate Policy (Desktop <-> Game <-> Low-Battery)
// ============================================================================

/// Standard USB/wireless mouse polling rates in ascending order.
pub const STANDARD_POLLING_RATES_HZ: [u16; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

/// Snap any requested polling rate down to the highest standard rate `<= target` (minimum `125 Hz`).
#[must_use]
pub const fn snap_polling_rate_hz(target_hz: u16) -> u16 {
    let mut best = 125u16;
    let mut i = 0;
    while i < STANDARD_POLLING_RATES_HZ.len() {
        let r = STANDARD_POLLING_RATES_HZ[i];
        if r <= target_hz {
            best = r;
        }
        i += 1;
    }
    best
}

/// Adaptive polling-rate policy that preserves wireless mouse battery on the desktop while
/// stepping up to high-Hz polling in games and falling back automatically on low battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PollingRatePolicy {
    pub desktop_hz: u16,
    pub game_hz: u16,
    pub low_battery_hz: u16,
    /// Battery percentage at or below which `low_battery_hz` applies (when not charging).
    pub low_battery_threshold_pct: u8,
}

impl Default for PollingRatePolicy {
    fn default() -> Self {
        Self {
            desktop_hz: 1000,
            game_hz: 4000,
            low_battery_hz: 500,
            low_battery_threshold_pct: 20,
        }
    }
}

/// Live context fed into [`PollingRatePolicy::resolve_hz`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollingRateContext {
    pub game_active: bool,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    /// Maximum polling rate supported by the attached mouse/dongle (e.g. `1000`, `4000`, `8000`).
    pub max_supported_hz: u16,
}

impl PollingRatePolicy {
    /// Resolve the target polling rate in Hz, clamped to `ctx.max_supported_hz` and snapped to a
    /// standard HID polling rate.
    #[must_use]
    pub const fn resolve_hz(&self, ctx: PollingRateContext) -> u16 {
        let low_bat = if let Some(pct) = ctx.battery_pct {
            !ctx.charging && pct <= self.low_battery_threshold_pct
        } else {
            false
        };
        let desired = if low_bat {
            self.low_battery_hz
        } else if ctx.game_active {
            self.game_hz
        } else {
            self.desktop_hz
        };
        let cap = if ctx.max_supported_hz == 0 {
            1000
        } else {
            ctx.max_supported_hz
        };
        let clamped = if desired < cap { desired } else { cap };
        snap_polling_rate_hz(clamped)
    }
}

/// Stateful adaptive polling-rate controller with:
/// - **Battery hysteresis** (`low_battery_threshold_pct + battery_hysteresis_pct` to exit low-battery mode),
/// - **Focus-loss step-down dwell** (`step_down_dwell_ms` before dropping from game Hz back to desktop Hz),
/// - **Explicit user override** (`manual_override_hz` preserved until cleared),
/// - **Change-only emission** (returns `Some(hz)` only when the target rate actually changes).
#[derive(Debug, Clone)]
pub struct PollingRateController {
    pub policy: PollingRatePolicy,
    /// Additional percentage points above `low_battery_threshold_pct` required to exit low-battery mode.
    pub battery_hysteresis_pct: u8,
    /// Milliseconds a game must remain unfocused before stepping down from `game_hz` to `desktop_hz`.
    pub step_down_dwell_ms: u64,
    /// Explicit user override; when set, takes precedence over context switching until cleared.
    pub manual_override_hz: Option<u16>,
    low_battery_latched: bool,
    pending_step_down_since_ms: Option<u64>,
    last_applied_hz: Option<u16>,
}

impl PollingRateController {
    #[must_use]
    pub fn new(policy: PollingRatePolicy) -> Self {
        Self {
            policy,
            battery_hysteresis_pct: 5,
            step_down_dwell_ms: 2000,
            manual_override_hz: None,
            low_battery_latched: false,
            pending_step_down_since_ms: None,
            last_applied_hz: None,
        }
    }

    #[must_use]
    pub const fn last_applied_hz(&self) -> Option<u16> {
        self.last_applied_hz
    }

    /// Evaluate the current context at monotonic timestamp `now_ms`.
    /// Returns `Some(hz)` **only** when the hardware polling rate should actually be written.
    pub fn evaluate(&mut self, ctx: PollingRateContext, now_ms: u64) -> Option<u16> {
        let cap = if ctx.max_supported_hz == 0 {
            1000
        } else {
            ctx.max_supported_hz
        };

        if let Some(override_hz) = self.manual_override_hz {
            let target = snap_polling_rate_hz(override_hz.min(cap));
            self.pending_step_down_since_ms = None;
            return self.commit_if_changed(target);
        }

        // Battery Schmitt trigger (hysteresis prevents thrashing around threshold).
        if ctx.charging {
            self.low_battery_latched = false;
        } else if let Some(pct) = ctx.battery_pct {
            if pct <= self.policy.low_battery_threshold_pct {
                self.low_battery_latched = true;
            } else {
                let exit = self
                    .policy
                    .low_battery_threshold_pct
                    .saturating_add(self.battery_hysteresis_pct)
                    .min(100);
                if pct >= exit {
                    self.low_battery_latched = false;
                }
            }
        }

        let target = if self.low_battery_latched {
            self.pending_step_down_since_ms = None;
            snap_polling_rate_hz(self.policy.low_battery_hz.min(cap))
        } else if ctx.game_active {
            // Immediate step-up when entering a game.
            self.pending_step_down_since_ms = None;
            snap_polling_rate_hz(self.policy.game_hz.min(cap))
        } else {
            let desk = snap_polling_rate_hz(self.policy.desktop_hz.min(cap));
            let exceeds_cap = self.last_applied_hz.is_some_and(|prev| prev > cap);
            let stepping_down = self.last_applied_hz.is_some_and(|prev| prev > desk);
            if !exceeds_cap && stepping_down && self.step_down_dwell_ms > 0 {
                let since = *self.pending_step_down_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) < self.step_down_dwell_ms {
                    return None;
                }
            }
            self.pending_step_down_since_ms = None;
            desk
        };

        self.commit_if_changed(target)
    }

    fn commit_if_changed(&mut self, target: u16) -> Option<u16> {
        if self.last_applied_hz == Some(target) {
            None
        } else {
            self.last_applied_hz = Some(target);
            Some(target)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wcag_flash_limiter_enforces_3hz_ceiling_and_red_guard() {
        let mut lim = FlashRateLimiter::default();
        assert!(lim.allow_flash(0));
        assert!(lim.allow_flash(200));
        assert!(lim.allow_flash(400));
        // 4th flash inside 1000 ms MUST be blocked
        assert!(!lim.allow_flash(600));
        assert!(!lim.allow_flash(999));
        // After 1000 ms elapses from first flash, allowed again
        assert!(lim.allow_flash(1000));

        assert!(is_saturated_red_flash([0, 0, 0], [255, 0, 0]));
        assert!(!is_saturated_red_flash([20, 20, 20], [180, 180, 180]));
    }

    #[test]
    fn circadian_openrgb_ha_and_hue_helpers() {
        let (k_day, b_day) = circadian_kelvin_and_brightness(13.0);
        let (k_night, b_night) = circadian_kelvin_and_brightness(1.0);
        assert_eq!((k_day, b_day), (6500, 100));
        assert_eq!((k_night, b_night), (2700, 35));

        let pkt = encode_openrgb_set_version(5);
        assert_eq!(&pkt[..4], b"ORGB");
        assert_eq!(pkt.len(), 20);

        let topic = ha_mqtt_discovery_topic("homeassistant", "sensor", "desk1", "co2");
        assert_eq!(topic, "homeassistant/sensor/desk1/co2/config");
        assert_eq!(hue_clip_v2_light_path("abc-123/../x"), "/clip/v2/resource/light/abc-123x");

        let cfg = ha_mqtt_sensor_config_json(
            "desk\"1",
            "co2\\x",
            "Desk \"CO2\"\x07",
            "neuron/desk/co2",
            "ppm",
        );
        let parsed: serde_json::Value = serde_json::from_str(&cfg).expect("valid escaped JSON");
        assert_eq!(parsed["name"].as_str(), Some("Desk \"CO2\"\u{0007}"));
        assert_eq!(parsed["unique_id"].as_str(), Some("neuron_desk\"1_co2\\x"));
    }

    #[test]
    fn adaptive_polling_rate_policy_switches_cleanly() {
        let policy = PollingRatePolicy {
            desktop_hz: 1000,
            game_hz: 8000,
            low_battery_hz: 500,
            low_battery_threshold_pct: 20,
        };
        // Desktop normal
        assert_eq!(
            policy.resolve_hz(PollingRateContext {
                game_active: false,
                battery_pct: Some(85),
                charging: false,
                max_supported_hz: 8000,
            }),
            1000
        );
        // Fullscreen game on 4 kHz cap dongle
        assert_eq!(
            policy.resolve_hz(PollingRateContext {
                game_active: true,
                battery_pct: Some(85),
                charging: false,
                max_supported_hz: 4000,
            }),
            4000
        );
        // Low battery overrides game_active unless charging
        assert_eq!(
            policy.resolve_hz(PollingRateContext {
                game_active: true,
                battery_pct: Some(15),
                charging: false,
                max_supported_hz: 8000,
            }),
            500
        );
        assert_eq!(
            policy.resolve_hz(PollingRateContext {
                game_active: true,
                battery_pct: Some(15),
                charging: true,
                max_supported_hz: 8000,
            }),
            8000
        );

        // Stateful controller: hysteresis + dwell + manual override + change-only emission
        let mut ctrl = PollingRateController::new(policy);
        let game = PollingRateContext { game_active: true, battery_pct: Some(80), charging: false, max_supported_hz: 8000 };
        let desk = PollingRateContext { game_active: false, battery_pct: Some(80), charging: false, max_supported_hz: 8000 };
        assert_eq!(ctrl.evaluate(game, 0), Some(8000));
        assert_eq!(ctrl.evaluate(game, 100), None); // no redundant write
        assert_eq!(ctrl.evaluate(desk, 500), None); // within 2000ms dwell
        assert_eq!(ctrl.evaluate(desk, 2499), None);
        assert_eq!(ctrl.evaluate(desk, 2500), Some(1000)); // dwell elapsed -> step down
        // Battery Schmitt trigger: latch at 20%, stay latched at 22%, clear at 25%
        let b20 = PollingRateContext { game_active: true, battery_pct: Some(20), charging: false, max_supported_hz: 8000 };
        let b22 = PollingRateContext { game_active: true, battery_pct: Some(22), charging: false, max_supported_hz: 8000 };
        let b25 = PollingRateContext { game_active: true, battery_pct: Some(25), charging: false, max_supported_hz: 8000 };
        assert_eq!(ctrl.evaluate(b20, 3000), Some(500));
        assert_eq!(ctrl.evaluate(b22, 3100), None);
        assert_eq!(ctrl.evaluate(b25, 3200), Some(8000));
        // User manual override wins until cleared
        ctrl.manual_override_hz = Some(2000);
        assert_eq!(ctrl.evaluate(b20, 3300), Some(2000));
        assert_eq!(ctrl.evaluate(b20, 3400), None);
    }
}
