// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! E-Ink Desk Badges (TRMNL BYOS) & Zero-Driver Industrial HID Indicators / Relays.
//!
//! Zero kernel drivers, zero cloud accounts, zero non-commercial firmware deps:
//! 1. **TRMNL OG / X / DIY BYOS** (MIT BYOS HTTP display API): local Bring-Your-Own-Server display
//!    specification (`800×480` OG, `1872×1404` X) and HTTP JSON display response builder.
//! 2. **DCT Tech USB HID Relay Boards (`0x16C0:0x05DF`)**: 9-byte Feature Report command protocol
//!    (`0xFF` on / `0xFD` off / `0xFE` all on / `0xFC` all off, 1..=8 channels) + [`DctRelayBackend`].
//! 3. **Delcom USB HID Visual Indicator (`0x0FC5:0xB080`)**: 8-byte major/minor LED & flash frame.
//! 4. **Patlite LR6-USB Signal Tower (`0x191A:0x8003`)**: 8-byte HID 5-tier LED + buzzer frame.

use anyhow::Result;

use crate::facet::{CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

// ============================================================================
// 1. TRMNL E-Ink BYOS (MIT-compatible local HTTP server contract)
// ============================================================================

/// Supported TRMNL e-paper panel geometries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrmnlModel {
    /// TRMNL OG / BWRY 7.5" (`800 × 480`).
    Og75,
    /// TRMNL X 10.3" (`1872 × 1404`).
    X103,
}

impl TrmnlModel {
    #[must_use]
    pub const fn dimensions(self) -> (u16, u16) {
        match self {
            Self::Og75 => (800, 480),
            Self::X103 => (1872, 1404),
        }
    }

    #[must_use]
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Og75 => 2, // 4 grayscale levels
            Self::X103 => 4, // 16 grayscale levels
        }
    }
}

/// Validated TRMNL BYOS `/api/display` JSON response builder: rejects non-`http(s)://` URLs
/// and path-traversal characters (`/` / `\` / `..`) in `filename`.
pub fn build_trmnl_byos_display_json_checked(
    image_url: &str,
    filename: &str,
    refresh_rate_secs: u32,
) -> Result<String> {
    let lower = image_url.to_ascii_lowercase();
    anyhow::ensure!(
        lower.starts_with("http://") || lower.starts_with("https://"),
        "TRMNL image_url must use http:// or https:// scheme"
    );
    anyhow::ensure!(
        !filename.is_empty()
            && !filename.contains('/')
            && !filename.contains('\\')
            && !filename.contains(".."),
        "TRMNL filename must not contain path separators or traversal"
    );
    Ok(build_trmnl_byos_display_json(image_url, filename, refresh_rate_secs))
}

/// Build a TRMNL BYOS `/api/display` JSON response payload pointing the badge at a local image URL.
/// `refresh_rate_secs` is clamped to `60..=86400` to protect e-ink battery life.
#[must_use]
pub fn build_trmnl_byos_display_json(
    image_url: &str,
    filename: &str,
    refresh_rate_secs: u32,
) -> String {
    let refresh = refresh_rate_secs.clamp(60, 86_400);
    format!(
        r#"{{"status":0,"image_url":"{}","filename":"{}","refresh_rate":{},"update_firmware":false,"reset_firmware":false}}"#,
        escape_json_str(image_url),
        escape_json_str(filename),
        refresh
    )
}

use crate::open_desk::escape_json_str;

// ============================================================================
// 2. DCT Tech USB HID Relay Boards (0x16C0:0x05DF, 1..=8 channels)
// ============================================================================

pub const VID_DCT_RELAY: u16 = 0x16C0;
pub const PID_DCT_RELAY: u16 = 0x05DF;

/// Build a 9-byte DCT Tech USB HID Relay Feature Report (`[0x00, cmd, ch, 0...]`).
/// `channel_1based` must be `1..=8`.
#[must_use]
pub fn build_dct_relay_cmd(channel_1based: u8, on: bool) -> Option<[u8; 9]> {
    if !(1..=8).contains(&channel_1based) {
        return None;
    }
    let cmd = if on { 0xFF } else { 0xFD };
    Some([0x00, cmd, channel_1based, 0, 0, 0, 0, 0, 0])
}

/// Build a 9-byte DCT Tech all-channels-on (`0xFE`) or all-channels-off (`0xFC`) Feature Report.
#[must_use]
pub const fn build_dct_relay_all_cmd(on: bool) -> [u8; 9] {
    [0x00, if on { 0xFE } else { 0xFC }, 0, 0, 0, 0, 0, 0, 0]
}

/// Decode relay state bitmask from byte 7 of a DCT Tech `GET_FEATURE` status report.
#[must_use]
pub fn decode_dct_relay_state(report: &[u8]) -> Option<u8> {
    report.get(7).copied()
}

/// Live [`CapabilityBackend`] for DCT Tech USB HID Relay Boards (`0x16C0:0x05DF`).
pub struct DctRelayBackend {
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl DctRelayBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self { name, transport }
    }

    pub fn set_channel(&self, channel_1based: u8, on: bool) -> Result<()> {
        let Some(pkt) = build_dct_relay_cmd(channel_1based, on) else {
            anyhow::bail!("relay channel {channel_1based} out of range (expected 1..=8)");
        };
        if let Err(denial) = crate::ambient_workplace::active_workplace_policy_arc()
            .enforce_hardware_write(VID_DCT_RELAY)
        {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        self.transport.set_feature(&pkt)
    }

    pub fn set_all(&self, on: bool) -> Result<()> {
        if let Err(denial) = crate::ambient_workplace::active_workplace_policy_arc()
            .enforce_hardware_write(VID_DCT_RELAY)
        {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        self.transport.set_feature(&build_dct_relay_all_cmd(on))
    }

    pub fn read_state_mask(&self) -> Result<u8> {
        let mut buf = [0u8; 9];
        let n = self.transport.get_feature(&mut buf)?;
        decode_dct_relay_state(&buf[..n])
            .ok_or_else(|| anyhow::anyhow!("truncated DCT relay status report ({n} bytes)"))
    }
}

impl CapabilityBackend for DctRelayBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "dct-usb-relay",
            name: self.name.clone(),
            capabilities: vec!["usb-relay"],
            zones: Vec::new(),
        }
    }
}

// ============================================================================
// 3. Delcom USB HID Visual Indicator (0x0FC5:0xB080)
// ============================================================================

pub const VID_DELCOM: u16 = 0x0FC5;
pub const PID_DELCOM_INDICATOR: u16 = 0xB080;

/// Build an 8-byte Delcom USB HID LED color control frame (`major = 0x65`, `minor = 0x0C`).
/// Bitmask: bit 0 = Green, bit 1 = Red, bit 2 = Blue/Yellow (active-low on hardware: `0` = ON).
#[must_use]
pub const fn build_delcom_led_cmd(green: bool, red: bool, blue: bool) -> [u8; 8] {
    let lsb = (if green { 0 } else { 1 })
        | (if red { 0 } else { 2 })
        | (if blue { 0 } else { 4 });
    [0x65, 0x0C, lsb, 0xFF, 0, 0, 0, 0]
}

/// Live [`CapabilityBackend`] for Delcom USB HID Visual Indicators (`0x0FC5:0xB080`).
pub struct DelcomIndicatorBackend {
    pub name: Option<String>,
    transport: Box<dyn Transport>,
}

impl DelcomIndicatorBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn Transport>) -> Self {
        Self { name, transport }
    }

    pub fn set_leds(&self, green: bool, red: bool, blue: bool) -> Result<()> {
        if let Err(denial) =
            crate::ambient_workplace::active_workplace_policy_arc().enforce_lighting(VID_DELCOM)
        {
            anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
        }
        let cmd = build_delcom_led_cmd(green, red, blue);
        if crate::transport::hid_schema::prefix_zero_for_unnumbered_platform() {
            let mut framed = [0u8; 9];
            framed[1..9].copy_from_slice(&cmd);
            self.transport.set_feature(&framed)
        } else {
            self.transport.set_feature(&cmd)
        }
    }
}

impl CapabilityBackend for DelcomIndicatorBackend {
    fn describe(&self) -> HardwareDescriptor {
        HardwareDescriptor {
            dialect: "delcom-indicator",
            name: self.name.clone(),
            capabilities: vec!["status-indicator"],
            zones: Vec::new(),
        }
    }
}

// ============================================================================
// 4. Patlite LR6-USB Signal Tower (0x191A:0x8003)
// ============================================================================

pub const VID_PATLITE: u16 = 0x191A;
pub const PID_PATLITE_LR6_USB: u16 = 0x8003;

/// Per-tier LED mode for Patlite LR6-USB signal towers (`0` = off, `1` = solid, `2..=4` = pattern).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatliteTierMode {
    Off = 0x00,
    On = 0x01,
    Flash1 = 0x02,
    NoChange = 0x09,
}

/// Build an 8-byte Patlite LR6-USB HID output report (command `0x00 0x00`, buzzer, 5 tiers).
/// Downgrade flashing Patlite tier patterns to steady `On` under `reduced_motion` and silence
/// the buzzer when `mute_buzzer` is requested.
#[must_use]
pub const fn apply_patlite_accessibility(
    mode: PatliteTierMode,
    buzzer: u8,
    reduced_motion: bool,
    mute_buzzer: bool,
) -> (PatliteTierMode, u8) {
    let safe_mode = match (mode, reduced_motion) {
        (PatliteTierMode::Flash1, true) => PatliteTierMode::On,
        (m, _) => m,
    };
    let safe_buzzer = if mute_buzzer { 0 } else { buzzer };
    (safe_mode, safe_buzzer)
}

pub const fn build_patlite_lr6_cmd(
    red: PatliteTierMode,
    amber: PatliteTierMode,
    green: PatliteTierMode,
    blue: PatliteTierMode,
    white: PatliteTierMode,
    buzzer_pattern: u8,
) -> [u8; 8] {
    let b2 = buzzer_pattern & 0x0F;
    let b4 = ((red as u8) << 4) | (amber as u8);
    let b5 = ((green as u8) << 4) | (blue as u8);
    let b6 = (white as u8) << 4;
    [0x00, 0x00, b2, 0x00, b4, b5, b6, 0x00]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trmnl_byos_json_clamps_refresh_and_escapes() {
        let j = build_trmnl_byos_display_json("http://127.0.0.1/img.bmp", "desk\"1.bmp", 10);
        assert!(j.contains(r#""refresh_rate":60"#));
        assert!(j.contains(r#""filename":"desk\"1.bmp""#));
        assert_eq!(TrmnlModel::Og75.dimensions(), (800, 480));
        assert_eq!(TrmnlModel::X103.dimensions(), (1872, 1404));
    }

    #[test]
    fn industrial_hid_relay_delcom_and_patlite_frames() {
        assert_eq!(build_dct_relay_cmd(1, true), Some([0x00, 0xFF, 1, 0, 0, 0, 0, 0, 0]));
        assert_eq!(build_dct_relay_cmd(3, false), Some([0x00, 0xFD, 3, 0, 0, 0, 0, 0, 0]));
        assert_eq!(build_dct_relay_cmd(0, true), None);
        assert_eq!(build_dct_relay_all_cmd(false)[1], 0xFC);

        // Active-low Delcom: red ON => bit 1 cleared => 0b101 = 5
        assert_eq!(build_delcom_led_cmd(false, true, false), [0x65, 0x0C, 5, 0xFF, 0, 0, 0, 0]);

        let p = build_patlite_lr6_cmd(
            PatliteTierMode::On,
            PatliteTierMode::Off,
            PatliteTierMode::NoChange,
            PatliteTierMode::Off,
            PatliteTierMode::Off,
            0,
        );
        assert_eq!(p[4], 0x10);
        assert_eq!(p[5], 0x90);
    }
}
