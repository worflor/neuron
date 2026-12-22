// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Corporate & Enterprise Office Peripheral Protocols (zero vendor SDKs, zero kernel drivers).
//!
//! Absorbs five entire workplace/enterprise software categories into Neuron:
//! 1. **Jiecang / Fully Jarvis / Uplift Standing Desks** (`9600 8N1` UART, exact mm target + stop)
//! 2. **SCPI Lab & Engineering Bench PSUs** (`TCP :5025` ASCII with OVP/OCP safety guardrails)
//! 3. **Shelly Gen2/3/4 Corporate Power Metering & Relays** (local HTTP `:80` JSON-RPC)
//! 4. **Pulse-Eight USB-CEC Conference-Room Display Bridge** (`0x2548:0x1002`, `0xFF/0xFE/0xFD` escaping)
//! 5. **USB-IF HID Braille Displays (`Usage Page 0x41`)** (ISO/TR 11548-1 8-dot + Perkins chords)

// ============================================================================
// 1. Jiecang / Jarvis / Uplift Standing Desk UART (9600 8N1, 5V lines!)
// ============================================================================

pub const DESK_ADDR_HANDSET: u8 = 0xF1;
pub const DESK_ADDR_CONTROLLER: u8 = 0xF2;
pub const DESK_FRAME_END: u8 = 0x7E;

pub const DESK_CMD_RAISE: u8 = 0x01;
pub const DESK_CMD_LOWER: u8 = 0x02;
pub const DESK_CMD_MEM_1: u8 = 0x05;
pub const DESK_CMD_MEM_2: u8 = 0x06;
pub const DESK_CMD_SETTINGS: u8 = 0x07;
pub const DESK_CMD_GOTO_MM: u8 = 0x1B;
pub const DESK_CMD_MEM_3: u8 = 0x27;
pub const DESK_CMD_MEM_4: u8 = 0x28;
pub const DESK_CMD_STOP: u8 = 0x2B;

/// Build a Jiecang handset packet into a stack buffer: `[0xF1, 0xF1, cmd, len, params..., sum, 0x7E]`.
#[must_use]
pub fn encode_desk_command(cmd: u8, params: &[u8], out: &mut [u8; 16]) -> Option<usize> {
    // Safety guardrail: never emit blind factory calibrate (0x91) automatically.
    if cmd == 0x91 || params.len() > 8 {
        return None;
    }
    let len = params.len() as u8;
    out[0] = DESK_ADDR_HANDSET;
    out[1] = DESK_ADDR_HANDSET;
    out[2] = cmd;
    out[3] = len;
    out[4..4 + params.len()].copy_from_slice(params);
    let mut sum = cmd.wrapping_add(len);
    for &p in params {
        sum = sum.wrapping_add(p);
    }
    let idx = 4 + params.len();
    out[idx] = sum;
    out[idx + 1] = DESK_FRAME_END;
    Some(idx + 2)
}

/// Build an exact-height standing desk command (`height_mm` safely clamped to `580..=1320` mm).
#[must_use]
pub fn encode_desk_goto_mm(height_mm: u16, out: &mut [u8; 16]) -> Option<usize> {
    let clamped = height_mm.clamp(580, 1320);
    let params = clamped.to_be_bytes();
    encode_desk_command(DESK_CMD_GOTO_MM, &params, out)
}

// ============================================================================
// 2. SCPI Bench PSU / Lab Meter (Raw TCP :5025 ASCII)
// ============================================================================

pub const SCPI_DEFAULT_PORT: u16 = 5025;

/// Software safety envelope checked before enabling a lab bench power output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScpiSafetyLimits {
    pub max_volts: f64,
    pub max_amps: f64,
}

/// Format an `*IDN?` identification query.
#[must_use]
pub const fn scpi_idn() -> &'static [u8] {
    b"*IDN?\n"
}

/// Format an output off emergency cutoff (`:OUTP CH<n>,OFF\n`).
#[must_use]
pub fn scpi_output_off(channel: u8) -> String {
    format!(":OUTP CH{},OFF\n", channel.max(1))
}

/// Format a Rigol-style voltage/current setpoint only if within [`ScpiSafetyLimits`].
#[must_use]
pub fn scpi_set_rigol_guarded(
    channel: u8,
    volts: f64,
    amps: f64,
    limits: ScpiSafetyLimits,
) -> Option<String> {
    if !volts.is_finite() || !amps.is_finite() || volts < 0.0 || amps < 0.0 {
        return None;
    }
    if volts > limits.max_volts || amps > limits.max_amps {
        return None;
    }
    let ch = channel.max(1);
    Some(format!(":INST CH{ch};:VOLT {volts:.3};:CURR {amps:.3}\n"))
}

// ============================================================================
// 3. Shelly Gen2 / Gen3 / Gen4 Local HTTP JSON-RPC (:80)
// ============================================================================

/// Format a local HTTP/1.1 GET path for Shelly relay status (`output`, `apower`, `voltage`, `tC`).
#[must_use]
pub fn shelly_status_path(switch_id: u8) -> String {
    format!("/rpc/Switch.GetStatus?id={switch_id}")
}

/// Format a local HTTP/1.1 GET path to toggle a Shelly Gen2/3/4 smart plug or relay.
#[must_use]
pub fn shelly_set_path(switch_id: u8, on: bool) -> String {
    format!("/rpc/Switch.Set?id={switch_id}&on={on}")
}

/// Format a JSON-RPC 2.0 POST body for `/rpc`.
#[must_use]
pub fn shelly_set_jsonrpc(req_id: u32, switch_id: u8, on: bool) -> String {
    format!(
        "{{\"id\":{req_id},\"method\":\"Switch.Set\",\"params\":{{\"id\":{switch_id},\"on\":{on}}}}}"
    )
}

// ============================================================================
// 4. Pulse-Eight USB-CEC Conference-Room Bridge (0x2548:0x1002, 38400 baud)
// ============================================================================

pub const CEC_VID_PULSE8: u16 = 0x2548;
pub const CEC_PID_PULSE8: u16 = 0x1002;
pub const CEC_BAUD: u32 = 38400;

pub const CEC_MSGSTART: u8 = 0xFF;
pub const CEC_MSGEND: u8 = 0xFE;
pub const CEC_MSGESC: u8 = 0xFD;
pub const CEC_ESCOFFSET: u8 = 3;

pub const CEC_CODE_PING: u8 = 0x01;
pub const CEC_CODE_TRANSMIT: u8 = 0x0B;
pub const CEC_CODE_TRANSMIT_EOM: u8 = 0x0C;
pub const CEC_CODE_SET_CONTROLLED: u8 = 0x18;

/// Encode a Pulse-Eight USB-CEC serial frame with `0xFD` byte escaping (zero heap allocs).
#[must_use]
pub fn encode_cec_frame(msg_code: u8, payload: &[u8], out: &mut [u8; 64]) -> Option<usize> {
    let mut pos = 0usize;
    out[pos] = CEC_MSGSTART;
    pos += 1;

    for &b in std::iter::once(&msg_code).chain(payload.iter()) {
        if b >= CEC_MSGESC {
            if pos + 2 >= out.len() {
                return None;
            }
            out[pos] = CEC_MSGESC;
            out[pos + 1] = b - CEC_ESCOFFSET;
            pos += 2;
        } else {
            if pos + 1 >= out.len() {
                return None;
            }
            out[pos] = b;
            pos += 1;
        }
    }
    out[pos] = CEC_MSGEND;
    Some(pos + 1)
}

/// Decode a Pulse-Eight USB-CEC serial frame (`0xFF ... 0xFE`), reversing `0xFD` escapes.
#[must_use]
pub fn decode_cec_frame(frame: &[u8], out: &mut [u8; 32]) -> Option<usize> {
    if frame.len() < 2 || frame[0] != CEC_MSGSTART || *frame.last()? != CEC_MSGEND {
        return None;
    }
    let body = &frame[1..frame.len() - 1];
    let mut i = 0usize;
    let mut w = 0usize;
    while i < body.len() {
        let b = if body[i] == CEC_MSGESC {
            i += 1;
            body.get(i)?.checked_add(CEC_ESCOFFSET)?
        } else {
            body[i]
        };
        if w >= out.len() {
            return None;
        }
        out[w] = b;
        w += 1;
        i += 1;
    }
    Some(w)
}

// ============================================================================
// 5. USB-IF HID Braille Display (Usage Page 0x41 / HUTRR 78)
// ============================================================================

pub const PAGE_BRAILLE: u16 = 0x0041;
pub const USAGE_BRAILLE_DISPLAY: u16 = 0x0001;
pub const USAGE_BRAILLE_ROW: u16 = 0x0002;
pub const USAGE_BRAILLE_8DOT_CELL: u16 = 0x0003;
pub const USAGE_BRAILLE_6DOT_CELL: u16 = 0x0004;
pub const USAGE_BRAILLE_ROUTER_KEY: u16 = 0x0100;
pub const USAGE_BRAILLE_DOT_1: u16 = 0x0201;
pub const USAGE_BRAILLE_DOT_8: u16 = 0x0208;
pub const USAGE_BRAILLE_PAN_LEFT: u16 = 0x021A;
pub const USAGE_BRAILLE_PAN_RIGHT: u16 = 0x021B;

/// Physical left-to-right Perkins Braille key order (`7, 3, 2, 1, 4, 5, 6, 8`, excluding space).
pub const PERKINS_PHYSICAL_DOT_ORDER: [u8; 8] = [7, 3, 2, 1, 4, 5, 6, 8];

/// Convert a 1..=8 dot mask slice into an ISO/TR 11548-1 single-byte Braille cell.
/// Example: UEB `'h'` = dots `[1, 2, 5]` -> `0b0001_0011` (`19`).
#[must_use]
pub const fn braille_cell_from_dots(dots: &[u8]) -> u8 {
    let mut cell = 0u8;
    let mut i = 0;
    while i < dots.len() {
        let d = dots[i];
        if d >= 1 && d <= 8 {
            cell |= 1u8 << (d - 1);
        }
        i += 1;
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desk_jarvis_goto_696mm_matches_verified_wire_bytes() {
        let mut buf = [0u8; 16];
        let n = encode_desk_goto_mm(696, &mut buf).unwrap();
        assert_eq!(&buf[..n], &[0xF1, 0xF1, 0x1B, 0x02, 0x02, 0xB8, 0xD7, 0x7E]);
        // Blind calibrate (0x91) must always be refused.
        assert!(encode_desk_command(0x91, &[], &mut buf).is_none());
    }

    #[test]
    fn scpi_safety_guard_and_shelly_rpc_helpers() {
        let lim = ScpiSafetyLimits { max_volts: 12.0, max_amps: 2.0 };
        assert_eq!(scpi_set_rigol_guarded(1, 5.0, 1.0, lim).as_deref(), Some(":INST CH1;:VOLT 5.000;:CURR 1.000\n"));
        assert!(scpi_set_rigol_guarded(1, 24.0, 1.0, lim).is_none());
        assert_eq!(shelly_status_path(0), "/rpc/Switch.GetStatus?id=0");
        assert_eq!(shelly_set_path(0, false), "/rpc/Switch.Set?id=0&on=false");
        assert_eq!(shelly_set_jsonrpc(7, 0, true), "{\"id\":7,\"method\":\"Switch.Set\",\"params\":{\"id\":0,\"on\":true}}");
    }

    #[test]
    fn pulse8_cec_escaping_roundtrip_and_braille_cell() {
        let mut enc = [0u8; 64];
        let mut dec = [0u8; 32];
        // Include 0xFD, 0xFE, 0xFF which must all be escaped.
        let n = encode_cec_frame(CEC_CODE_TRANSMIT_EOM, &[0xFD, 0xFE, 0xFF, 0x36], &mut enc).unwrap();
        let m = decode_cec_frame(&enc[..n], &mut dec).unwrap();
        assert_eq!(&dec[..m], &[CEC_CODE_TRANSMIT_EOM, 0xFD, 0xFE, 0xFF, 0x36]);

        // UEB 'h' = dots 1, 2, 5 = 0b0001_0011 = 19
        assert_eq!(braille_cell_from_dots(&[1, 2, 5]), 0b0001_0011);
    }
}
