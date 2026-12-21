// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-cloud Ambient LAN RGB Protocols: Yeelight (`:55443`), Nanoleaf (`:16021`/`:60222`),
//! and Twinkly (`:5555`/`:7777`).
//!
//! All encoders are pure `std` Rust with zero external crates and require explicit device
//! enrollment (no unprompted subnet flooding).

/// Yeelight LAN TCP JSON-RPC port (Monitor Light Bar Pro, bulbs, strips).
pub const YEELIGHT_TCP_PORT: u16 = 55443;

/// Nanoleaf OpenAPI HTTP port & External Control v2 UDP streaming port.
pub const NANOLEAF_HTTP_PORT: u16 = 16021;
pub const NANOLEAF_UDP_STREAM_PORT: u16 = 60222;

/// Twinkly LAN UDP discovery & real-time RGB/RGBW streaming ports.
pub const TWINKLY_DISCOVER_PORT: u16 = 5555;
pub const TWINKLY_RT_UDP_PORT: u16 = 7777;

/// Twinkly LAN discovery payload (`\x01discover`).
pub const TWINKLY_DISCOVER_PAYLOAD: &[u8; 9] = b"\x01discover";

/// Max RGB chunk size per Twinkly Gen2 v3 UDP fragment (`<= 900` bytes).
pub const TWINKLY_V3_MAX_CHUNK_BYTES: usize = 900;

// ============================================================================
// 1. Yeelight LAN (TCP :55443 JSON-RPC, CRLF terminated)
// ============================================================================

/// Encode a Yeelight `set_rgb` JSON-RPC command (`0x00RRGGBB`, smooth transition in ms).
#[must_use]
pub fn encode_yeelight_set_rgb(req_id: u32, r: u8, g: u8, b: u8, duration_ms: u16) -> String {
    let rgb_int: u32 = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
    let dur = duration_ms.max(30);
    format!("{{\"id\":{req_id},\"method\":\"set_rgb\",\"params\":[{rgb_int},\"smooth\",{dur}]}}\r\n")
}

/// Encode a Yeelight `set_ct_abx` color-temperature command (`1700..=6500` K).
#[must_use]
pub fn encode_yeelight_set_ct(req_id: u32, kelvin: u16, duration_ms: u16) -> String {
    let k = kelvin.clamp(1700, 6500);
    let dur = duration_ms.max(30);
    format!("{{\"id\":{req_id},\"method\":\"set_ct_abx\",\"params\":[{k},\"smooth\",{dur}]}}\r\n")
}

/// Encode a Yeelight `set_bright` brightness command (`1..=100`%).
#[must_use]
pub fn encode_yeelight_set_bright(req_id: u32, pct: u8, duration_ms: u16) -> String {
    let p = pct.clamp(1, 100);
    let dur = duration_ms.max(30);
    format!("{{\"id\":{req_id},\"method\":\"set_bright\",\"params\":[{p},\"smooth\",{dur}]}}\r\n")
}

/// Encode a Yeelight `set_power` command (`on`/`off`).
#[must_use]
pub fn encode_yeelight_set_power(req_id: u32, on: bool, duration_ms: u16) -> String {
    let state = if on { "on" } else { "off" };
    let dur = duration_ms.max(30);
    format!("{{\"id\":{req_id},\"method\":\"set_power\",\"params\":[\"{state}\",\"smooth\",{dur}]}}\r\n")
}

// ============================================================================
// 2. Nanoleaf OpenAPI (HTTP :16021 + UDP :60222 extControl v2)
// ============================================================================

/// Format the Nanoleaf state PUT path (`/api/v1/<token>/state`).
/// Validate a Nanoleaf API auth token (alphanumeric, `-`, `_` only; rejects path/header injection).
#[must_use]
pub fn is_valid_nanoleaf_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[must_use]
pub fn nanoleaf_state_path(auth_token: &str) -> String {
    let safe: String = auth_token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(128)
        .collect();
    format!("/api/v1/{safe}/state")
}

/// Encode a Nanoleaf `PUT /state` JSON body for on/off + brightness (`0..=100`).
#[must_use]
pub fn encode_nanoleaf_state_json(on: bool, brightness_pct: u8) -> String {
    let b = brightness_pct.min(100);
    format!("{{\"on\":{{\"value\":{on}}},\"brightness\":{{\"value\":{b}}}}}")
}

/// Encode the Nanoleaf `PUT /effects` command enabling External Control v2 UDP `:60222` streaming.
#[must_use]
pub const fn encode_nanoleaf_ext_control_v2_json() -> &'static str {
    "{\"write\":{\"command\":\"display\",\"animType\":\"extControl\",\"extControlVersion\":\"v2\"}}"
}

// ============================================================================
// 3. Twinkly LAN Real-Time UDP :7777 (Gen2 v3 Fragmented Frames)
// ============================================================================

/// Encode a Twinkly Gen2 v3 real-time UDP frame into a stack buffer (zero heap allocations):
/// `[0x03][8B raw auth token][0x00, 0x00][fragment_idx][<=900B RGB/RGBW chunk]`.
///
/// Returns `Some(total_len)` if `chunk` fits in `1..=900` bytes, else `None`.
#[must_use]
pub fn encode_twinkly_rt_v3(
    raw_token: [u8; 8],
    fragment_idx: u8,
    rgb_chunk: &[u8],
    out: &mut [u8; 12 + TWINKLY_V3_MAX_CHUNK_BYTES],
) -> Option<usize> {
    if rgb_chunk.is_empty() || rgb_chunk.len() > TWINKLY_V3_MAX_CHUNK_BYTES {
        return None;
    }
    out[0] = 0x03;
    out[1..9].copy_from_slice(&raw_token);
    out[9] = 0x00;
    out[10] = 0x00;
    out[11] = fragment_idx;
    out[12..12 + rgb_chunk.len()].copy_from_slice(rgb_chunk);
    Some(12 + rgb_chunk.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yeelight_nanoleaf_and_twinkly_wire_frames() {
        let y = encode_yeelight_set_rgb(1, 0xFF, 0xA5, 0x00, 200);
        assert_eq!(y, "{\"id\":1,\"method\":\"set_rgb\",\"params\":[16753920,\"smooth\",200]}\r\n");
        assert!(encode_yeelight_set_ct(2, 5000, 10).contains("\"params\":[5000,\"smooth\",30]"));

        assert_eq!(nanoleaf_state_path("tok123"), "/api/v1/tok123/state");
        assert_eq!(
            encode_nanoleaf_state_json(true, 150),
            "{\"on\":{\"value\":true},\"brightness\":{\"value\":100}}"
        );

        let mut buf = [0u8; 12 + TWINKLY_V3_MAX_CHUNK_BYTES];
        let tok = [1, 2, 3, 4, 5, 6, 7, 8];
        let n = encode_twinkly_rt_v3(tok, 0, &[255, 0, 128, 0, 255, 0], &mut buf).unwrap();
        assert_eq!(n, 18);
        assert_eq!(buf[0], 0x03);
        assert_eq!(&buf[1..9], &tok);
        assert_eq!(&buf[9..12], &[0, 0, 0]);
        assert_eq!(&buf[12..18], &[255, 0, 128, 0, 255, 0]);
    }
}
