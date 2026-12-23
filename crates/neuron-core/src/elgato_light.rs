// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Elgato Key Light / Key Light Air / Key Light Mini / Ring Light / Light Strip local HTTP JSON
//! protocol (TCP port `9123`, mDNS `_elg._tcp.local.`).
//!
//! Zero external HTTP dependencies: speaks clean HTTP/1.1 over `std::net::TcpStream` with strict
//! timeouts, a bounded response cap, and **no `Origin` header** (Elgato firmware returns `403` to
//! any request carrying an `Origin` header as a browser CSRF guard).

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor, ZoneGeometry};

/// Default TCP port for Elgato Key Light / Ring Light / Light Strip HTTP API.
pub const ELGATO_LIGHT_DEFAULT_PORT: u16 = 9123;
/// Minimum color temperature in mireds (~`7000 K`, cool daylight).
pub const ELGATO_MIN_MIREDS: u16 = 143;
/// Maximum color temperature in mireds (~`2900 K`, warm tungsten).
pub const ELGATO_MAX_MIREDS: u16 = 344;
/// Maximum HTTP response bytes accepted from a local light (safety cap).
const MAX_HTTP_RESPONSE_BYTES: usize = 16 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_millis(800);

/// Convert color temperature in Kelvin (`2900..=7000 K`) to Elgato mireds (`143..=344`).
#[must_use]
pub const fn kelvin_to_mireds(kelvin: u32) -> u16 {
    if kelvin == 0 {
        return ELGATO_MAX_MIREDS;
    }
    let mireds = (1_000_000 + kelvin / 2) / kelvin;
    if mireds < ELGATO_MIN_MIREDS as u32 {
        ELGATO_MIN_MIREDS
    } else if mireds > ELGATO_MAX_MIREDS as u32 {
        ELGATO_MAX_MIREDS
    } else {
        mireds as u16
    }
}

/// Convert Elgato mireds (`143..=344`) back to approximate Kelvin (`2900..=7000 K`).
#[must_use]
pub const fn mireds_to_kelvin(mireds: u16) -> u32 {
    let clamped = if mireds < ELGATO_MIN_MIREDS {
        ELGATO_MIN_MIREDS
    } else if mireds > ELGATO_MAX_MIREDS {
        ELGATO_MAX_MIREDS
    } else {
        mireds
    };
    (1_000_000 + (clamped as u32) / 2) / (clamped as u32)
}

/// Convert 8-bit RGB into Elgato Light Strip `(hue_deg [0..360), saturation [0..100], brightness [0..100])`.
#[must_use]
pub fn rgb_to_elgato_hsv(rgb: [u8; 3]) -> (f32, f32, u8) {
    let r = f32::from(rgb[0]) / 255.0;
    let g = f32::from(rgb[1]) / 255.0;
    let b = f32::from(rgb[2]) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let sat = if max <= 1e-6 { 0.0 } else { (delta / max) * 100.0 };
    let val = (max * 100.0).round().clamp(0.0, 100.0) as u8;
    (hue.clamp(0.0, 359.99), sat.clamp(0.0, 100.0), val)
}

/// Single light entry inside `/elgato/lights`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElgatoLightState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hue: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saturation: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
}

/// Wire envelope for `GET` / `PUT /elgato/lights`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElgatoLightsPayload {
    pub number_of_lights: u8,
    pub lights: Vec<ElgatoLightState>,
}

/// Response from `GET /elgato/accessory-info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElgatoAccessoryInfo {
    pub product_name: String,
    pub hardware_board_type: u16,
    #[serde(default)]
    pub firmware_build_number: u32,
    #[serde(default)]
    pub firmware_version: String,
    #[serde(default)]
    pub serial_number: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub features: Vec<String>,
}

/// Response from `GET /elgato/battery-info` (Key Light Mini).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElgatoBatteryInfo {
    #[serde(default)]
    pub power_source: u8,
    #[serde(default)]
    pub level: u8,
    #[serde(default)]
    pub status: u8,
    #[serde(default)]
    pub current_battery_voltage: u16,
}

/// Build an HTTP/1.1 request without an `Origin` header (avoiding Elgato's `403` CSRF guard).
fn http_request(addr: SocketAddr, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String)> {
    crate::ambient_workplace::validate_lan_socket_addr(addr)?;
    let mut stream = TcpStream::connect_timeout(&addr, HTTP_TIMEOUT)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;

    let req = match body {
        Some(json) => format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
            json.len()
        ),
        None => format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    };
    stream.write_all(req.as_bytes())?;

    let start = std::time::Instant::now();
    let deadline = start + HTTP_TIMEOUT;
    let mut last_timeout_update = start;
    let mut raw = Vec::with_capacity(512);
    let mut expected_total: Option<usize> = None;
    let mut headers_parsed = false;
    let mut chunk = [0u8; 512];
    while raw.len() < MAX_HTTP_RESPONSE_BYTES {
        let now = std::time::Instant::now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            bail!("Elgato HTTP response exceeded total wall-clock deadline from {addr}");
        };
        if now.saturating_duration_since(last_timeout_update) >= Duration::from_millis(15) {
            let _ = stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
            last_timeout_update = now;
        }
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        if n == 0 {
            break;
        }
        let take_n = n.min(MAX_HTTP_RESPONSE_BYTES - raw.len());
        raw.extend_from_slice(&chunk[..take_n]);
        if !headers_parsed {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let he = pos + 4;
                headers_parsed = true;
                let head_str = String::from_utf8_lossy(&raw[..he]);
                for line in head_str.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim();
                        if key.eq_ignore_ascii_case("transfer-encoding")
                            && v.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"))
                        {
                            bail!("unsupported Transfer-Encoding: chunked from Elgato light at {addr}");
                        }
                        if key.eq_ignore_ascii_case("content-length") {
                            if let Ok(cl) = v.trim().parse::<usize>() {
                                let Some(total) = he.checked_add(cl) else {
                                    bail!("Elgato HTTP Content-Length overflow from {addr}");
                                };
                                if total > MAX_HTTP_RESPONSE_BYTES {
                                    bail!("Elgato HTTP response exceeds limit ({total} > {MAX_HTTP_RESPONSE_BYTES})");
                                }
                                expected_total = Some(total);
                            }
                        }
                    }
                }
            }
        }
        if let Some(total) = expected_total {
            if raw.len() >= total {
                raw.truncate(total);
                break;
            }
        }
    }
    if expected_total.is_none() && raw.len() >= MAX_HTTP_RESPONSE_BYTES {
        let mut probe = [0u8; 1];
        if matches!(stream.read(&mut probe), Ok(1..)) {
            bail!("Elgato HTTP response exceeded {MAX_HTTP_RESPONSE_BYTES} bytes");
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let Some((head, resp_body)) = text.split_once("\r\n\r\n") else {
        bail!("malformed HTTP response from Elgato light at {addr}");
    };
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, resp_body.to_string()))
}

/// Local LAN client for any plain-HTTP Elgato Key Light / Air / Mini / Ring Light / Light Strip.
#[derive(Debug, Clone)]
pub struct ElgatoLightBackend {
    pub name: String,
    pub addr: SocketAddr,
    pub supports_color: bool,
}

impl ElgatoLightBackend {
    #[must_use]
    pub fn new(name: impl Into<String>, addr: SocketAddr, supports_color: bool) -> Self {
        Self {
            name: name.into(),
            addr,
            supports_color,
        }
    }

    pub fn accessory_info(&self) -> Result<ElgatoAccessoryInfo> {
        let (status, body) = http_request(self.addr, "GET", "/elgato/accessory-info", None)?;
        ensure!(status == 200, "Elgato /elgato/accessory-info returned HTTP {status}");
        Ok(serde_json::from_str(&body)?)
    }

    pub fn get_lights(&self) -> Result<ElgatoLightsPayload> {
        let (status, body) = http_request(self.addr, "GET", "/elgato/lights", None)?;
        ensure!(status == 200, "Elgato /elgato/lights returned HTTP {status}");
        Ok(serde_json::from_str(&body)?)
    }

    pub fn put_light(&self, state: ElgatoLightState) -> Result<ElgatoLightsPayload> {
        self.put_light_inner(state, false)
    }

    /// Explicit blackout (`on: 0, brightness: 0`): allowed even when workplace policy revokes lighting.
    pub fn blackout(&self) -> Result<ElgatoLightsPayload> {
        self.put_light_inner(
            ElgatoLightState {
                on: Some(0),
                brightness: Some(0),
                temperature: None,
                hue: None,
                saturation: None,
                duration_ms: None,
            },
            true,
        )
    }

    fn put_light_inner(
        &self,
        state: ElgatoLightState,
        is_explicit_blackout: bool,
    ) -> Result<ElgatoLightsPayload> {
        if !is_explicit_blackout
            && !crate::ambient_workplace::active_workplace_policy_arc().allow_lighting
        {
            anyhow::bail!("workplace policy denied Elgato lighting write");
        }
        let payload = ElgatoLightsPayload {
            number_of_lights: 1,
            lights: vec![state],
        };
        let json = serde_json::to_string(&payload)?;
        let (status, body) = http_request(self.addr, "PUT", "/elgato/lights", Some(&json))?;
        ensure!(status == 200, "Elgato PUT /elgato/lights returned HTTP {status}");
        Ok(serde_json::from_str(&body)?)
    }

    /// Set power (`on`), brightness (`0..=100`), and color temperature in Kelvin (`2900..=7000 K`).
    pub fn set_white(&self, on: bool, brightness: u8, kelvin: u32) -> Result<ElgatoLightsPayload> {
        self.put_light(ElgatoLightState {
            on: Some(u8::from(on)),
            brightness: Some(brightness.min(100)),
            temperature: Some(kelvin_to_mireds(kelvin)),
            hue: None,
            saturation: None,
            duration_ms: None,
        })
    }

    /// Set RGB color on an Elgato Light Strip (HSV) or luminance-mapped brightness on white-only
    /// Key Light / Air / Mini / Ring Light models. Non-zero RGB never rounds down to `on: 0`.
    pub fn set_rgb(&self, rgb: [u8; 3]) -> Result<ElgatoLightsPayload> {
        let is_black = rgb == [0, 0, 0];
        if !self.supports_color {
            let luma = ((u16::from(rgb[0]) * 54 + u16::from(rgb[1]) * 183 + u16::from(rgb[2]) * 19)
                / 256) as u8;
            let brightness = if is_black {
                0
            } else {
                ((u16::from(luma) * 100 + 127) / 255).clamp(1, 100) as u8
            };
            return self.put_light(ElgatoLightState {
                on: Some(u8::from(!is_black)),
                brightness: Some(brightness),
                temperature: None,
                hue: None,
                saturation: None,
                duration_ms: None,
            });
        }
        let (hue, saturation, raw_bri) = rgb_to_elgato_hsv(rgb);
        let brightness = if is_black { 0 } else { raw_bri.max(1) };
        self.put_light(ElgatoLightState {
            on: Some(u8::from(!is_black)),
            brightness: Some(brightness),
            temperature: None,
            hue: Some(hue),
            saturation: Some(saturation),
            duration_ms: None,
        })
    }

    /// Blink/flash the light for physical identification (`POST /elgato/identify`).
    pub fn identify(&self) -> Result<()> {
        if !crate::ambient_workplace::active_workplace_policy_arc().allow_lighting {
            anyhow::bail!("workplace policy denied Elgato lighting identify");
        }
        let (status, _) = http_request(self.addr, "POST", "/elgato/identify", None)?;
        ensure!(status == 200, "Elgato POST /elgato/identify returned HTTP {status}");
        Ok(())
    }

    /// Read Key Light Mini battery state (`GET /elgato/battery-info`).
    pub fn battery_info(&self) -> Result<ElgatoBatteryInfo> {
        let (status, body) = http_request(self.addr, "GET", "/elgato/battery-info", None)?;
        ensure!(status == 200, "Elgato /elgato/battery-info returned HTTP {status}");
        Ok(serde_json::from_str(&body)?)
    }
}

impl CapabilityBackend for ElgatoLightBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut capabilities = vec!["brightness", "color-temperature"];
        if self.supports_color {
            capabilities.push("lighting-rgb");
        }
        HardwareDescriptor {
            dialect: "elgato-light",
            name: Some(self.name.clone()),
            capabilities,
            zones: vec![ZoneGeometry::Single],
        }
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let b = self.battery_info().ok()?;
        Some(BatteryInfo {
            percent: b.level.min(100),
            charging: matches!(b.status, 1 | 2),
            voltage_mv: (b.current_battery_voltage > 0).then_some(b.current_battery_voltage),
            source: "elgato-light",
        })
    }

    fn read_brightness_percent(&self) -> Option<u8> {
        let payload = self.get_lights().ok()?;
        payload.lights.first()?.brightness.map(|b| b.min(100))
    }

    fn write_brightness_percent(&self, percent: u8) -> Result<u8> {
        let p = percent.min(100);
        let resp = self.put_light(ElgatoLightState {
            on: Some(u8::from(p > 0)),
            brightness: Some(p),
            temperature: None,
            hue: None,
            saturation: None,
            duration_ms: None,
        })?;
        Ok(resp.lights.first().and_then(|l| l.brightness).unwrap_or(p).min(100))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn mireds_kelvin_and_rgb_hsv_roundtrip() {
        assert_eq!(kelvin_to_mireds(7000), 143);
        assert_eq!(kelvin_to_mireds(2900), 344);
        assert_eq!(kelvin_to_mireds(5000), 200);
        assert_eq!(mireds_to_kelvin(200), 5000);
        let (h, s, v) = rgb_to_elgato_hsv([0, 255, 0]);
        assert!((h - 120.0).abs() < 0.1 && (s - 100.0).abs() < 0.1 && v == 100);
    }

    #[test]
    fn elgato_light_backend_talks_to_local_mock_server_without_origin_header() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(!req.to_ascii_lowercase().contains("origin:"), "must never send Origin header");
                    let body = r#"{"numberOfLights":1,"lights":[{"on":1,"brightness":65,"temperature":200}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let light = ElgatoLightBackend::new("Key Light", addr, false);
        assert_eq!(light.read_brightness_percent(), Some(65));
        assert_eq!(light.write_brightness_percent(65)?, 65);
        let _ = srv.join();
        Ok(())
    }
}
