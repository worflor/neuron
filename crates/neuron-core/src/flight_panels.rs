// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Logitech / Saitek Pro Flight Panel USB HID protocol (`VID 0x06A3`).
//!
//! Replaces Logitech Flight Instrument Plugin, SPAD.neXt, and FSUIPC panel daemons — and turns
//! physical aviation toggle switches, landing-gear levers, rotary encoders, and 7-segment LCDs
//! into ultra-tactile studio/corporate/OBS desk controllers.

pub const VID_SAITEK: u16 = 0x06A3;
pub const PID_RADIO_PANEL: u16 = 0x0D05;
pub const PID_MULTI_PANEL: u16 = 0x0D06;
pub const PID_SWITCH_PANEL: u16 = 0x0D67;

/// Identified Logitech/Saitek Pro Flight panel model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlightPanelModel {
    SwitchPanel,
    MultiPanel,
    RadioPanel,
}

impl FlightPanelModel {
    #[must_use]
    pub const fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        if vid != VID_SAITEK {
            return None;
        }
        match pid {
            PID_SWITCH_PANEL => Some(Self::SwitchPanel),
            PID_MULTI_PANEL => Some(Self::MultiPanel),
            PID_RADIO_PANEL => Some(Self::RadioPanel),
            _ => None,
        }
    }
}

/// Decoded state of the 3-byte Switch Panel (`0x06A3:0x0D67`) Input report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchPanelInput {
    pub master_bat: bool,
    pub master_alt: bool,
    pub avionics_master: bool,
    pub fuel_pump: bool,
    pub de_ice: bool,
    pub pitot_heat: bool,
    pub cowl: bool,
    pub panel_lights: bool,
    pub beacon: bool,
    pub nav: bool,
    pub strobe: bool,
    pub taxi: bool,
    pub landing: bool,
    pub magneto_off: bool,
    pub magneto_r: bool,
    pub magneto_l: bool,
    pub magneto_both: bool,
    pub magneto_start: bool,
    pub gear_up: bool,
    pub gear_down: bool,
}

impl SwitchPanelInput {
    #[must_use]
    pub const fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 3 {
            return None;
        }
        let b0 = raw[0];
        let b1 = raw[1];
        let b2 = raw[2];
        Some(Self {
            master_bat: (b0 & 0x01) != 0,
            master_alt: (b0 & 0x02) != 0,
            avionics_master: (b0 & 0x04) != 0,
            fuel_pump: (b0 & 0x08) != 0,
            de_ice: (b0 & 0x10) != 0,
            pitot_heat: (b0 & 0x20) != 0,
            cowl: (b0 & 0x40) != 0,
            panel_lights: (b0 & 0x80) != 0,
            beacon: (b1 & 0x01) != 0,
            nav: (b1 & 0x02) != 0,
            strobe: (b1 & 0x04) != 0,
            taxi: (b1 & 0x08) != 0,
            landing: (b1 & 0x10) != 0,
            magneto_off: (b1 & 0x20) != 0,
            magneto_r: (b1 & 0x40) != 0,
            magneto_l: (b1 & 0x80) != 0,
            magneto_both: (b2 & 0x01) != 0,
            magneto_start: (b2 & 0x02) != 0,
            gear_up: (b2 & 0x04) != 0,
            gear_down: (b2 & 0x08) != 0,
        })
    }
}

/// Desired LED color for each of the 3 Switch Panel landing-gear annunciators (N, L, R).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GearLedColor {
    #[default]
    Off,
    Green,
    Red,
    /// Green + Red simultaneously illuminates yellow.
    Yellow,
}

/// Encode the 1-byte Switch Panel landing-gear LED bitmask (`0x01`..`0x20`).
#[must_use]
pub const fn encode_switch_panel_leds(nose: GearLedColor, left: GearLedColor, right: GearLedColor) -> [u8; 1] {
    let mut mask = 0u8;
    mask |= match nose {
        GearLedColor::Off => 0,
        GearLedColor::Green => 0x01,
        GearLedColor::Red => 0x08,
        GearLedColor::Yellow => 0x09,
    };
    mask |= match left {
        GearLedColor::Off => 0,
        GearLedColor::Green => 0x02,
        GearLedColor::Red => 0x10,
        GearLedColor::Yellow => 0x12,
    };
    mask |= match right {
        GearLedColor::Off => 0,
        GearLedColor::Green => 0x04,
        GearLedColor::Red => 0x20,
        GearLedColor::Yellow => 0x24,
    };
    [mask]
}

/// Encode a single Multi/Radio panel 7-segment character (`'0'..='9'`, `'-'`, or blank `0x0F`).
#[must_use]
pub const fn encode_7seg_digit(ch: char, with_dot: bool) -> u8 {
    let base = match ch {
        '0'..='9' => (ch as u8) - b'0',
        '-' => 0xDE,
        _ => 0x0F,
    };
    if with_dot && base <= 9 {
        0xD0 | base
    } else {
        base
    }
}

/// Encode a 12-byte Multi Panel (`0x06A3:0x0D06`) LCD + button LED report.
/// Note: byte 11 is always `0xFF`.
#[must_use]
pub const fn encode_multi_panel(top_5: [u8; 5], bottom_5: [u8; 5], button_leds: u8) -> [u8; 12] {
    [
        top_5[0], top_5[1], top_5[2], top_5[3], top_5[4],
        bottom_5[0], bottom_5[1], bottom_5[2], bottom_5[3], bottom_5[4],
        button_leds,
        0xFF,
    ]
}

/// Encode a 22-byte Radio Panel (`0x06A3:0x0D05`) 4x5-digit LCD report.
/// Always pads 2 trailing zero bytes required on Windows HID (20 bytes works on Linux only).
#[must_use]
pub const fn encode_radio_panel(
    top_left: [u8; 5],
    top_right: [u8; 5],
    bottom_left: [u8; 5],
    bottom_right: [u8; 5],
) -> [u8; 22] {
    [
        top_left[0], top_left[1], top_left[2], top_left[3], top_left[4],
        top_right[0], top_right[1], top_right[2], top_right[3], top_right[4],
        bottom_left[0], bottom_left[1], bottom_left[2], bottom_left[3], bottom_left[4],
        bottom_right[0], bottom_right[1], bottom_right[2], bottom_right[3], bottom_right[4],
        0x00, 0x00,
    ]
}


/// Windows/hidapi-safe 2-byte Switch Panel LED report (leading `0x00` Report ID).
#[must_use]
pub const fn encode_switch_panel_leds_hid(
    nose: GearLedColor,
    left: GearLedColor,
    right: GearLedColor,
) -> [u8; 2] {
    let [mask] = encode_switch_panel_leds(nose, left, right);
    [0x00, mask]
}

/// Windows/hidapi-safe 13-byte Multi Panel LCD report (leading `0x00` Report ID).
#[must_use]
pub const fn encode_multi_panel_hid(top_5: [u8; 5], bottom_5: [u8; 5], button_leds: u8) -> [u8; 13] {
    let p = encode_multi_panel(top_5, bottom_5, button_leds);
    [0x00, p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7], p[8], p[9], p[10], p[11]]
}

/// Windows/hidapi-safe 23-byte Radio Panel LCD report (leading `0x00` Report ID + 2 trailing zeros).
#[must_use]
pub const fn encode_radio_panel_hid(
    top_left: [u8; 5],
    top_right: [u8; 5],
    bottom_left: [u8; 5],
    bottom_right: [u8; 5],
) -> [u8; 23] {
    let p = encode_radio_panel(top_left, top_right, bottom_left, bottom_right);
    let mut out = [0u8; 23];
    let mut i = 0;
    while i < 22 {
        out[i + 1] = p[i];
        i += 1;
    }
    out
}


/// Live [`crate::facet::CapabilityBackend`] for Saitek/Logitech Pro Flight Panels.
///
/// Real Pro Flight Switch (`0x0D67`), Multi (`0x0D06`), and Radio (`0x0D05`) panels expect
/// LED and 7-segment LCD updates via **HID Feature Reports** (`set_feature`), NOT Output reports.
pub struct FlightPanelBackend {
    pub model: FlightPanelModel,
    pub name: Option<String>,
    transport: Box<dyn crate::transport::Transport>,
}

impl FlightPanelBackend {
    #[must_use]
    pub fn new(
        model: FlightPanelModel,
        name: Option<String>,
        transport: Box<dyn crate::transport::Transport>,
    ) -> Self {
        Self { model, name, transport }
    }

    /// Update the Pro Flight Switch Panel landing-gear LEDs via HID Feature Report.
    pub fn set_switch_leds(&self, nose: GearLedColor, left: GearLedColor, right: GearLedColor) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_SAITEK))?;
        let pkt = encode_switch_panel_leds_hid(nose, left, right);
        self.transport.set_feature(&pkt)
    }

    /// Update the Pro Flight Multi Panel 7-segment LCD & autopilot LEDs via HID Feature Report.
    pub fn set_multi_panel(&self, upper: [u8; 5], lower: [u8; 5], led_mask: u8) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_SAITEK))?;
        let pkt = encode_multi_panel_hid(upper, lower, led_mask);
        self.transport.set_feature(&pkt)
    }

    /// Update the Pro Flight Radio Panel 4×5-digit 7-segment LCDs via HID Feature Report.
    pub fn set_radio_panel(
        &self,
        upper_active: [u8; 5],
        upper_standby: [u8; 5],
        lower_active: [u8; 5],
        lower_standby: [u8; 5],
    ) -> anyhow::Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_SAITEK))?;
        let pkt = encode_radio_panel_hid(upper_active, upper_standby, lower_active, lower_standby);
        self.transport.set_feature(&pkt)
    }
}

impl crate::facet::CapabilityBackend for FlightPanelBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "flight-panel",
            name: self.name.clone(),
            capabilities: vec!["flight-panel-input", "flight-panel-display"],
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_panel_decode_and_windows_22byte_radio_padding() {
        assert_eq!(FlightPanelModel::from_vid_pid(VID_SAITEK, PID_SWITCH_PANEL), Some(FlightPanelModel::SwitchPanel));
        assert_eq!(FlightPanelModel::from_vid_pid(VID_SAITEK, PID_MULTI_PANEL), Some(FlightPanelModel::MultiPanel));
        assert_eq!(FlightPanelModel::from_vid_pid(VID_SAITEK, PID_RADIO_PANEL), Some(FlightPanelModel::RadioPanel));

        let sw = SwitchPanelInput::decode(&[0b0000_0101, 0b0000_0001, 0b0000_1000]).unwrap();
        assert!(sw.master_bat && sw.avionics_master && sw.beacon && sw.gear_down);
        assert_eq!(encode_switch_panel_leds(GearLedColor::Green, GearLedColor::Yellow, GearLedColor::Red), [0x33]);

        let radio = encode_radio_panel([1, 2, 0xD1, 5, 0], [0x0F; 5], [0x0F; 5], [0x0F; 5]);
        assert_eq!(radio.len(), 22);
        assert_eq!(&radio[20..22], &[0x00, 0x00]);
        assert_eq!(encode_7seg_digit('1', true), 0xD1);
    }
}
