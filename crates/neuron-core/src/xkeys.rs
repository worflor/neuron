// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! P.I. Engineering X-keys (`VID 0x05F3`) USB HID protocol.
//!
//! Replaces MacroWorks and the P.I. Engineering SDK for enterprise/broadcast/control-room
//! programmable keypads (`XK-4`, `XK-12 Jog & Shuttle`, `XK-16`, `XK-24`, `XK-24M-RGB`,
//! `XK-60`, `XK-80`, and X-blox RGBx2 modules) using fixed 36-byte zero-padded stack frames.
//!
//! **Key hardware traps enforced here:**
//! - Always dispatch by PID, never USB product string (`XK-60` reports `"xkeys 80 HID"`).
//! - `XK-24M-RGB` (`REMAP_24`) command `0xB5` uses **`G, R, B`** byte order (NOT `R, G, B`).
//! - `RGBx2` (`0xA5`) uses standard **`R, G, B`** order.

pub const VID_PI_ENGINEERING: u16 = 0x05F3;

/// All X-keys output reports are zero-padded to 36 bytes (byte 0 = Report ID `0x00`).
pub const XKEYS_OUT_LEN: usize = 36;

/// Backlight protocol layout across X-keys product families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XKeysBacklightMode {
    /// Blue + Red LEDs with offset (`+32` on XK-24/XK-12, `+80` on XK-60/XK-80).
    LegacyDual { red_offset: u8 },
    /// Blue-only stick buttons (`XK-4`, `XK-16`).
    StickBlue,
    /// Per-key RGB on `XK-24M-RGB` (`0x057C`) — **note `G, R, B` wire order**.
    Remap24Rgb,
    /// Two-bank RGB (`0xA5`) on X-blox modules — **`R, G, B` wire order**.
    Rgbx2,
}

/// Identified X-keys hardware model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XKeysModelInfo {
    pub name: &'static str,
    pub backlight: XKeysBacklightMode,
    pub button_bytes: usize,
    pub timestamp_offset: usize,
    pub has_jog_shuttle: bool,
}

impl XKeysModelInfo {
    /// Identify an X-keys device strictly by VID/PID (never by USB product string).
    #[must_use]
    pub const fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        if vid != VID_PI_ENGINEERING {
            return None;
        }
        match pid {
            0x0403 | 0x0405 => Some(Self {
                name: "X-keys XK-24",
                backlight: XKeysBacklightMode::LegacyDual { red_offset: 32 },
                button_bytes: 4,
                timestamp_offset: 6,
                has_jog_shuttle: false,
            }),
            0x057C => Some(Self {
                name: "X-keys XK-24M-RGB",
                backlight: XKeysBacklightMode::Remap24Rgb,
                button_bytes: 4,
                timestamp_offset: 6,
                has_jog_shuttle: false,
            }),
            0x0467 | 0x0469 => Some(Self {
                name: "X-keys XK-4 Stick",
                backlight: XKeysBacklightMode::StickBlue,
                button_bytes: 4,
                timestamp_offset: 6,
                has_jog_shuttle: false,
            }),
            0x0419 | 0x041B | 0x04BD | 0x04C0 => Some(Self {
                name: "X-keys XK-16 Stick",
                backlight: XKeysBacklightMode::StickBlue,
                button_bytes: 4,
                timestamp_offset: 6,
                has_jog_shuttle: false,
            }),
            0x0426 | 0x0428 => Some(Self {
                name: "X-keys XK-12 Jog & Shuttle",
                backlight: XKeysBacklightMode::LegacyDual { red_offset: 32 },
                button_bytes: 4,
                timestamp_offset: 8,
                has_jog_shuttle: true,
            }),
            0x0461 | 0x0463 | 0x04CF | 0x04D2 => Some(Self {
                name: "X-keys XK-60",
                backlight: XKeysBacklightMode::LegacyDual { red_offset: 80 },
                button_bytes: 10,
                timestamp_offset: 12,
                has_jog_shuttle: false,
            }),
            0x0441 | 0x0443 | 0x04C1 | 0x04C4 => Some(Self {
                name: "X-keys XK-80",
                backlight: XKeysBacklightMode::LegacyDual { red_offset: 80 },
                button_bytes: 10,
                timestamp_offset: 12,
                has_jog_shuttle: false,
            }),
            0x0555..=0x055A | 0x0562..=0x0567 | 0x056C..=0x0571 | 0x0574..=0x0579 | 0x05D8..=0x05DD => {
                Some(Self {
                    name: "X-keys X-blox RGB",
                    backlight: XKeysBacklightMode::Rgbx2,
                    button_bytes: 4,
                    timestamp_offset: 6,
                    has_jog_shuttle: false,
                })
            }
            _ => None,
        }
    }
}

/// LED state byte for X-keys indicator and legacy backlight commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum XKeysLedState {
    Off = 0,
    On = 1,
    Flash = 2,
}

/// Build the 36-byte Set Indicator LED frame (`0xB3`): `green` = index `6`, `red` = index `7`.
#[must_use]
pub const fn cmd_set_indicator_led(is_red: bool, state: XKeysLedState) -> [u8; XKEYS_OUT_LEN] {
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xB3;
    pkt[2] = if is_red { 7 } else { 6 };
    pkt[3] = state as u8;
    pkt
}

/// Build the 36-byte Set Individual Legacy Dual-Color Backlight frame (`0xB5`).
#[must_use]
pub const fn cmd_set_legacy_backlight(
    col_1based: u8,
    row_1based: u8,
    red_bank: bool,
    red_offset: u8,
    state: XKeysLedState,
) -> [u8; XKEYS_OUT_LEN] {
    let blue_idx = col_1based.saturating_sub(1).saturating_mul(8).saturating_add(row_1based.saturating_sub(1));
    let idx = if red_bank { blue_idx.saturating_add(red_offset) } else { blue_idx };
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xB5;
    pkt[2] = idx;
    pkt[3] = state as u8;
    pkt[4] = 1;
    pkt
}

/// Build the 36-byte `XK-24M-RGB` (`REMAP_24`) individual RGB backlight frame (`0xB5`).
/// Automatically swaps into the hardware's required **`G, R, B`** wire order!
#[must_use]
pub const fn cmd_set_remap24_rgb(
    col_1based: u8,
    row_1based: u8,
    r: u8,
    g: u8,
    b: u8,
    flash: bool,
) -> [u8; XKEYS_OUT_LEN] {
    let idx = col_1based.saturating_sub(1).saturating_mul(8).saturating_add(row_1based.saturating_sub(1));
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xB5;
    pkt[2] = idx;
    pkt[3] = g; // Hardware trap: G, R, B order!
    pkt[4] = r;
    pkt[5] = b;
    pkt[6] = if flash { 1 } else { 0 };
    pkt
}

/// Build the 36-byte `RGBx2` X-blox module individual RGB backlight frame (`0xA5`, `R, G, B` order).
#[must_use]
pub const fn cmd_set_rgbx2(
    key_index_1based: u8,
    bank_index: u8,
    r: u8,
    g: u8,
    b: u8,
    flash: bool,
) -> [u8; XKEYS_OUT_LEN] {
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xA5;
    pkt[2] = key_index_1based.saturating_sub(1);
    pkt[3] = if bank_index > 1 { 1 } else { bank_index };
    pkt[4] = r;
    pkt[5] = g;
    pkt[6] = b;
    pkt[7] = if flash { 1 } else { 0 };
    pkt
}

/// Build the 36-byte Set Backlight Intensity frame (`0xBB`).
#[must_use]
pub const fn cmd_set_intensity(blue_intensity: u8, red_intensity: u8) -> [u8; XKEYS_OUT_LEN] {
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xBB;
    pkt[2] = blue_intensity;
    pkt[3] = red_intensity;
    pkt
}

/// Build the 36-byte Generate Data (`0xB1`) state dump request.
#[must_use]
pub const fn cmd_generate_data() -> [u8; XKEYS_OUT_LEN] {
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xB1;
    pkt
}

/// Build the 36-byte Get Firmware Version & UID (`0xD6`) query.
#[must_use]
pub const fn cmd_get_descriptor() -> [u8; XKEYS_OUT_LEN] {
    let mut pkt = [0u8; XKEYS_OUT_LEN];
    pkt[1] = 0xD6;
    pkt
}


/// Decoded X-keys HID input report (buttons, jog/shuttle, unit ID, and hardware timestamp).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XKeysInputReport {
    pub unit_id: u8,
    pub button_bytes: Vec<u8>,
    pub jog_delta: Option<i8>,
    pub shuttle_ring: Option<i8>,
    pub timestamp_ms: Option<u32>,
}

/// Decode a standard X-keys input report using the model's known layout offsets.
#[must_use]
pub fn decode_xkeys_input(model: &XKeysModelInfo, raw: &[u8]) -> Option<XKeysInputReport> {
    let raw = if raw.len() > 2 + model.button_bytes && raw[0] == 0x00 && raw.get(2).copied().unwrap_or(0xFF) <= 3 {
        &raw[1..]
    } else {
        raw
    };
    if raw.len() < 2 + model.button_bytes {
        return None;
    }
    // Special descriptor/response reports (e.g., 0xD6 = 214) have status byte > 3.
    if raw[1] > 3 {
        return None;
    }
    let button_bytes = raw[2..2 + model.button_bytes].to_vec();
    let (jog_delta, shuttle_ring) = if model.has_jog_shuttle && raw.len() >= 8 {
        (Some(raw[6] as i8), Some(raw[7] as i8))
    } else {
        (None, None)
    };
    let timestamp_ms = raw
        .get(model.timestamp_offset..model.timestamp_offset + 4)
        .and_then(|sl| <[u8; 4]>::try_from(sl).ok())
        .map(u32::from_be_bytes);
    Some(XKeysInputReport {
        unit_id: raw[0],
        button_bytes,
        jog_delta,
        shuttle_ring,
        timestamp_ms,
    })
}

/// Live [`crate::facet::CapabilityBackend`] for P.I. Engineering X-keys (`VID 0x05F3`).
pub struct XKeysBackend {
    pub model: XKeysModelInfo,
    pub name: Option<String>,
    transport: Box<dyn crate::transport::Transport>,
}

impl XKeysBackend {
    #[must_use]
    pub fn new(
        model: XKeysModelInfo,
        name: Option<String>,
        transport: Box<dyn crate::transport::Transport>,
    ) -> Self {
        Self { model, name, transport }
    }

    pub fn set_indicator(&self, is_red: bool, state: XKeysLedState) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_PI_ENGINEERING))?;
        let pkt = cmd_set_indicator_led(is_red, state);
        self.transport.write_output(&pkt)
    }

    pub fn set_rgb_key(&self, col_1based: u8, row_1based: u8, r: u8, g: u8, b: u8, flash: bool) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_PI_ENGINEERING))?;
        let pkt = match self.model.backlight {
            XKeysBacklightMode::Remap24Rgb => cmd_set_remap24_rgb(col_1based, row_1based, r, g, b, flash),
            XKeysBacklightMode::Rgbx2 => {
                let bank = row_1based.saturating_sub(1).min(1);
                cmd_set_rgbx2(col_1based, bank, r, g, b, flash)
            }
            XKeysBacklightMode::LegacyDual { red_offset } => {
                let on = r > 0 || g > 0 || b > 0;
                let st = if !on { XKeysLedState::Off } else if flash { XKeysLedState::Flash } else { XKeysLedState::On };
                cmd_set_legacy_backlight(col_1based, row_1based, r > b, red_offset, st)
            }
            XKeysBacklightMode::StickBlue => {
                let on = r > 0 || g > 0 || b > 0;
                let st = if !on { XKeysLedState::Off } else if flash { XKeysLedState::Flash } else { XKeysLedState::On };
                cmd_set_legacy_backlight(col_1based, 1, false, 0, st)
            }
        };
        self.transport.write_output(&pkt)
    }
}

impl crate::facet::CapabilityBackend for XKeysBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "xkeys",
            name: self.name.clone().or_else(|| Some(self.model.name.to_string())),
            capabilities: vec!["xkeys-input", "xkeys-backlight"],
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xkeys_pids_grb_order_and_legacy_offsets() {
        let xk60 = XKeysModelInfo::from_vid_pid(VID_PI_ENGINEERING, 0x0461).unwrap();
        assert_eq!(xk60.name, "X-keys XK-60");
        assert_eq!(xk60.backlight, XKeysBacklightMode::LegacyDual { red_offset: 80 });

        let ind = cmd_set_indicator_led(true, XKeysLedState::Flash);
        assert_eq!(&ind[..4], &[0x00, 0xB3, 7, 2]);

        let red_led = cmd_set_legacy_backlight(2, 3, true, 32, XKeysLedState::On);
        assert_eq!(&red_led[..5], &[0x00, 0xB5, 42, 1, 1]);

        // Verify XK-24M-RGB emits G, R, B on the wire!
        let rgb = cmd_set_remap24_rgb(1, 1, 0xAA, 0xBB, 0xCC, true);
        assert_eq!(&rgb[..7], &[0x00, 0xB5, 0, 0xBB, 0xAA, 0xCC, 1]);

        // Verify X-blox RGBx2 emits R, G, B on the wire!
        let rgb2 = cmd_set_rgbx2(4, 1, 0xAA, 0xBB, 0xCC, false);
        assert_eq!(&rgb2[..8], &[0x00, 0xA5, 3, 1, 0xAA, 0xBB, 0xCC, 0]);
    }
}
