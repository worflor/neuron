// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Semantic Pixel Display Capability & Local Desk Appliance Encoders.
//!
//! "One meaning, multiple representations": projects Neuron's [`ChannelPlan`] onto symbolic
//! pixel displays (Ulanzi TC001 / AWTRIX 3, Divoom Pixoo-64, LaMetric TIME) so employees —
//! including colorblind users — see literal text + icon cues (`"WAIT"`, `"DONE"`, `"LIVE"`,
//! `"UPS!"`) without relying on color alone.
//!
//! **Security & Hardware Guardrails:**
//! - Every LAN display must be explicitly enrolled via [`EnrolledLanDevice`] (no blind subnet spray).
//! - All JSON strings are strictly escaped (no injection from dynamic labels/titles).
//! - AWTRIX 3 payloads never set `save: true` on dynamic updates (prevents ESP32 flash wear).

use std::net::IpAddr;

use crate::ambient_workplace::{ChannelPlan, MicLedDirective};

/// Explicit enrollment record for a local LAN desk display or ambient light.
/// Prevents accidental writes to unrelated devices on corporate or shared networks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledLanDevice {
    pub id: String,
    pub ip: IpAddr,
    pub port: u16,
    pub kind: &'static str,
}

impl EnrolledLanDevice {
    /// Reject unspecified (`0.0.0.0`/`::`), multicast, cloud-metadata link-local (`169.254.0.0/16`),
    /// and port `0` addresses before transmitting over a corporate LAN.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.port != 0, "enrolled LAN device port must be non-zero");
        let ip = self.ip;
        anyhow::ensure!(!ip.is_unspecified(), "enrolled LAN device IP must not be unspecified");
        anyhow::ensure!(!ip.is_multicast(), "enrolled LAN device IP must not be multicast");
        match ip {
            std::net::IpAddr::V4(v4) => {
                anyhow::ensure!(
                    !v4.is_link_local(),
                    "enrolled LAN device IP must not target link-local metadata range 169.254.0.0/16"
                );
                anyhow::ensure!(!v4.is_broadcast(), "enrolled LAN device IP must not be broadcast");
            }
            std::net::IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    anyhow::ensure!(
                        !v4.is_unspecified()
                            && !v4.is_multicast()
                            && !v4.is_link_local()
                            && !v4.is_broadcast(),
                        "enrolled LAN device IPv4-mapped IPv6 address targets disallowed range"
                    );
                }
                anyhow::ensure!(
                    (v6.segments()[0] & 0xffc0) != 0xfe80,
                    "enrolled LAN device IP must not target IPv6 link-local fe80::/10"
                );
            }
        }
        Ok(())
    }
}

/// Canonical symbolic icon intent rendered by pixel clocks and mini-displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticIcon {
    Idle,
    Working,
    Waiting,
    Done,
    Error,
    InCall,
    Muted,
    Focus,
    PowerWarning,
}

/// Hardware-independent symbolic display frame derived from Neuron's semantic compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticDisplayFrame {
    /// Short human-readable status word (e.g., `"WAIT"`, `"DONE"`, `"LIVE"`, `"UPS!"`).
    pub text: String,
    pub icon: SemanticIcon,
    pub rgb: (u8, u8, u8),
    pub hold: bool,
}

impl SemanticDisplayFrame {
    /// Project an arbitrated [`ChannelPlan`] into a symbolic [`SemanticDisplayFrame`].
    #[must_use]
    pub fn from_channel_plan(plan: &ChannelPlan) -> Self {
        let cue = plan.desk_surface;
        let (text, icon, hold) = match cue.label {
            "power-emergency" => ("UPS LOW", SemanticIcon::PowerWarning, true),
            "power-on-battery" => ("ON BATT", SemanticIcon::PowerWarning, true),
            "talking-while-muted" => ("MUTED!", SemanticIcon::Muted, true),
            "agent-error" => ("ERR", SemanticIcon::Error, true),
            "input-required" => ("WAIT", SemanticIcon::Waiting, true),
            "agent-finished" => ("DONE", SemanticIcon::Done, false),
            "hand-raised" => ("HAND UP", SemanticIcon::Waiting, false),
            "meeting-ending-soon" => ("5M LEFT", SemanticIcon::InCall, false),
            "in-call" => ("LIVE", SemanticIcon::InCall, false),
            "mic-muted" => ("MUTED", SemanticIcon::Muted, false),
            "focus-mode" => ("FOCUS", SemanticIcon::Focus, false),
            "available" => ("FREE", SemanticIcon::Idle, false),
            _ => match plan.mic_led {
                MicLedDirective::AssertMuted => ("MUTED", SemanticIcon::Muted, false),
                _ => ("IDLE", SemanticIcon::Idle, false),
            },
        };
        Self {
            text: text.to_string(),
            icon,
            rgb: (cue.r, cue.g, cue.b),
            hold,
        }
    }
}

/// Minimal strict JSON string escaper (zero external deps, rejects control chars cleanly).
#[must_use]
pub fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Encode an **Ulanzi TC001 / AWTRIX 3** notification JSON payload (`POST /api/notify` or MQTT
/// `[PREFIX]/notify`). Never emits `save: true` to protect ESP32 flash longevity.
#[must_use]
pub fn encode_awtrix3_notify_json(frame: &SemanticDisplayFrame, duration_secs: u16) -> String {
    let text = escape_json_str(&frame.text);
    let (r, g, b) = frame.rgb;
    let dur = duration_secs.clamp(1, 300);
    format!(
        "{{\"text\":\"{text}\",\"color\":[{r},{g},{b}],\"duration\":{dur},\"hold\":{},\"wakeup\":true}}",
        frame.hold
    )
}

/// Encode a **Divoom Pixoo-64** `Draw/ResetHttpGifId` JSON command (`POST http://<ip>:80/post`).
/// Required before pushing a fresh image/animation sequence so frames do not stick.
#[must_use]
pub const fn encode_pixoo64_reset_gif_id() -> &'static str {
    "{\"Command\":\"Draw/ResetHttpGifId\"}"
}

/// Encode a **Divoom Pixoo-64** `Draw/SendHttpText` JSON command (`POST http://<ip>:80/post`).
#[must_use]
pub fn encode_pixoo64_text_json(frame: &SemanticDisplayFrame, text_id: u8) -> String {
    let text = escape_json_str(&frame.text);
    let (r, g, b) = frame.rgb;
    format!(
        "{{\"Command\":\"Draw/SendHttpText\",\"TextId\":{text_id},\"x\":0,\"y\":24,\"dir\":0,\"font\":2,\"TextWidth\":64,\"speed\":10,\"TextString\":\"{text}\",\"color\":\"#{r:02X}{g:02X}{b:02X}\",\"align\":2}}"
    )
}

/// Encode a **LaMetric TIME** local REST notification JSON body (`POST http://<ip>:8080/api/v2/device/notifications`).
#[must_use]
pub fn encode_lametric_notification_json(frame: &SemanticDisplayFrame) -> String {
    let text = escape_json_str(&frame.text);
    let priority = if frame.hold { "critical" } else { "info" };
    let icon_id = match frame.icon {
        SemanticIcon::Waiting => "i2534",
        SemanticIcon::Done => "i405",
        SemanticIcon::Error | SemanticIcon::PowerWarning => "i555",
        SemanticIcon::InCall | SemanticIcon::Muted => "i1195",
        _ => "i87",
    };
    format!(
        "{{\"priority\":\"{priority}\",\"model\":{{\"frames\":[{{\"icon\":\"{icon_id}\",\"text\":\"{text}\"}}],\"cycles\":1}}}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ambient_workplace::{
        arbitrate_workplace, AgentSignal, ArbitrationRules, MicMuteState, PresenceState,
        WorkplaceSignals,
    };

    #[test]
    fn semantic_display_renders_wait_across_awtrix_pixoo_and_lametric() {
        let plan = arbitrate_workplace(
            WorkplaceSignals {
                mic: MicMuteState::Muted,
                presence: PresenceState::Presenting,
                agent: AgentSignal::InputRequired,
                ..Default::default()
            },
            ArbitrationRules::default(),
        );
        let frame = SemanticDisplayFrame::from_channel_plan(&plan);
        assert_eq!(frame.text, "WAIT");
        assert_eq!(frame.icon, SemanticIcon::Waiting);
        assert!(frame.hold);

        let awtrix = encode_awtrix3_notify_json(&frame, 10);
        assert!(awtrix.contains("\"text\":\"WAIT\""));
        assert!(awtrix.contains("\"color\":[255,165,0]"));
        assert!(!awtrix.contains("\"save\":true"));

        let pixoo = encode_pixoo64_text_json(&frame, 1);
        assert!(pixoo.contains("\"Command\":\"Draw/SendHttpText\""));
        assert!(pixoo.contains("#FFA500"));

        let lametric = encode_lametric_notification_json(&frame);
        assert!(lametric.contains("\"priority\":\"critical\""));
        assert!(lametric.contains("\"text\":\"WAIT\""));
    }
}
