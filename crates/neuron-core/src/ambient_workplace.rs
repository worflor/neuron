// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Enterprise Workplace Ambient Lighting & Admin Policy Spine.
//!
//! Enforces the core safety invariant for business-deployed RGB & status beacons:
//! **actual hardware/microphone mute state is strictly separate from social/Teams presence**
//! so a green "Available" desk light can never falsely reassure someone that their mic is muted
//! (or unmuted). Also defines an Intune/GPO-friendly offline [`WorkplacePolicy`] schema so IT
//! teams can deploy Neuron with zero mandatory cloud accounts.

/// Authoritative physical or OS-reported microphone mute state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MicMuteState {
    #[default]
    Unknown,
    LiveUnmuted,
    Muted,
}

/// Social / calendar availability state (Teams, Zoom, Slack, Webex).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PresenceState {
    #[default]
    Unknown,
    Available,
    Busy,
    InCall,
    Presenting,
    DoNotDisturb,
    BeRightBack,
    Away,
    Offline,
}

/// Local developer / AI-agent / build workflow signal (e.g., Claude Code hooks, CI watcher).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgentSignal {
    #[default]
    Idle,
    Working,
    Finished,
    InputRequired,
    Error,
}

/// Resolved RGB + pulse behavior for a status beacon or desk lighting zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmbientCue {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub pulse: bool,
    pub label: &'static str,
}

impl AmbientCue {
    pub const OFF: Self = Self { r: 0, g: 0, b: 0, pulse: false, label: "off" };
    pub const MIC_MUTED_RED: Self = Self { r: 255, g: 0, b: 0, pulse: false, label: "mic-muted" };
    pub const INPUT_REQUIRED_AMBER: Self = Self { r: 255, g: 165, b: 0, pulse: true, label: "input-required" };
    pub const AGENT_ERROR_RED: Self = Self { r: 255, g: 24, b: 24, pulse: true, label: "agent-error" };
    pub const IN_CALL_RED: Self = Self { r: 220, g: 0, b: 0, pulse: false, label: "in-call" };
    pub const AGENT_FINISHED_GREEN: Self = Self { r: 0, g: 230, b: 90, pulse: true, label: "agent-finished" };
    pub const FOCUS_VIOLET: Self = Self { r: 138, g: 43, b: 226, pulse: false, label: "focus-mode" };
    pub const AVAILABLE_GREEN: Self = Self { r: 0, g: 180, b: 60, pulse: false, label: "available" };
    pub const BUSY_AMBER: Self = Self { r: 255, g: 140, b: 0, pulse: false, label: "busy" };
}

/// Split-channel workplace output ensuring a dedicated mic-mute indicator can NEVER be overridden
/// by social availability or ambient focus themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkplaceLightingPlan {
    /// Dedicated mute indicator LED (e.g., HID Telephony `0x08/0x09` Mute, dedicated key/beacon).
    /// Always reflects [`MicMuteState`] strictly — never presence!
    pub mic_led_on: Option<bool>,
    /// Ambient / presence / workflow beacon (Kuando Busylight, Luxafor, desk RGB strip).
    pub ambient: AmbientCue,
}

/// Resolve the live workplace lighting plan with strict safety precedence:
/// - `mic_led_on` is driven **exclusively** by `mic` (`Unknown` -> `None`, never guesses).
/// - `ambient` never renders `AVAILABLE_GREEN` while `mic == LiveUnmuted` in an active call,
///   and prioritizes urgent workflow cues (`Error` / `InputRequired` > `InCall` > `Finished` >
///   `DND`/Focus > presence).
#[must_use]
pub const fn resolve_workplace_lighting(
    mic: MicMuteState,
    presence: PresenceState,
    agent: AgentSignal,
) -> WorkplaceLightingPlan {
    let mic_led_on = match mic {
        MicMuteState::Muted => Some(true),
        MicMuteState::LiveUnmuted => Some(false),
        MicMuteState::Unknown => None,
    };

    let ambient = match agent {
        AgentSignal::Error => AmbientCue::AGENT_ERROR_RED,
        AgentSignal::InputRequired => AmbientCue::INPUT_REQUIRED_AMBER,
        _ => match presence {
            PresenceState::InCall | PresenceState::Presenting => {
                if matches!(mic, MicMuteState::Muted) {
                    AmbientCue::MIC_MUTED_RED
                } else {
                    AmbientCue::IN_CALL_RED
                }
            }
            _ => match agent {
                AgentSignal::Finished => AmbientCue::AGENT_FINISHED_GREEN,
                _ => match presence {
                    PresenceState::InCall | PresenceState::Presenting => AmbientCue::IN_CALL_RED,
                    PresenceState::DoNotDisturb => AmbientCue::FOCUS_VIOLET,
                    PresenceState::Busy => AmbientCue::BUSY_AMBER,
                    PresenceState::BeRightBack | PresenceState::Away => AmbientCue::BUSY_AMBER,
                    PresenceState::Available => {
                        // Safety invariant: never paint "all-clear green" if mic is explicitly muted
                        // outside a call, or let mute stay distinct on its own channel.
                        if matches!(mic, MicMuteState::Muted) {
                            AmbientCue::MIC_MUTED_RED
                        } else {
                            AmbientCue::AVAILABLE_GREEN
                        }
                    }
                    PresenceState::Offline | PresenceState::Unknown => {
                        if matches!(mic, MicMuteState::Muted) {
                            AmbientCue::MIC_MUTED_RED
                        } else {
                            AmbientCue::OFF
                        }
                    }
                },
            },
        },
    };

    WorkplaceLightingPlan { mic_led_on, ambient }
}

/// Offline, Intune/GPO-friendly administrator policy for managed workplace deployments.
///
/// Default consumer configuration permits all local features; IT admins can tighten policy via
/// a local read-only config file without requiring any Neuron cloud account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkplacePolicy {
    /// If `false`, arbitrary script/Python macro execution is disabled.
    pub allow_script_macros: bool,
    /// If `false`, hardware configuration writes (DPI, actuation, firmware flags) are blocked.
    pub allow_hardware_writes: bool,
    /// Allow ambient RGB / status beacon lighting output.
    pub allow_lighting: bool,
    /// Require signed configuration bundles for org-distributed profiles.
    pub require_signed_bundles: bool,
    /// Optional USB Vendor ID allowlist; if non-empty, only listed VIDs may be controlled.
    pub allowed_vids: Vec<u16>,
}

impl Default for WorkplacePolicy {
    fn default() -> Self {
        Self {
            allow_script_macros: true,
            allow_hardware_writes: true,
            allow_lighting: true,
            require_signed_bundles: false,
            allowed_vids: Vec::new(),
        }
    }
}

impl WorkplacePolicy {
    /// Conservative locked-down preset for regulated corporate workstations (no script execution,
    /// no hardware register writes, lighting/presence + signed bundles only).
    #[must_use]
    pub fn enterprise_restricted() -> Self {
        Self {
            allow_script_macros: false,
            allow_hardware_writes: false,
            allow_lighting: true,
            require_signed_bundles: true,
            allowed_vids: Vec::new(),
        }
    }

    /// Returns `true` if the given USB Vendor ID is permitted under this policy.
    #[must_use]
    pub fn permits_vid(&self, vid: u16) -> bool {
        self.allowed_vids.is_empty() || self.allowed_vids.contains(&vid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_state_is_never_masked_green_by_available_presence() {
        let plan = resolve_workplace_lighting(
            MicMuteState::Muted,
            PresenceState::Available,
            AgentSignal::Idle,
        );
        assert_eq!(plan.mic_led_on, Some(true));
        assert_eq!(plan.ambient.label, "mic-muted");
        assert_eq!(plan.ambient.r, 255);
        assert_eq!(plan.ambient.g, 0);

        // Unknown mic state must never guess false/true on the hardware mute LED.
        let unk = resolve_workplace_lighting(
            MicMuteState::Unknown,
            PresenceState::Available,
            AgentSignal::Finished,
        );
        assert_eq!(unk.mic_led_on, None);
        assert_eq!(unk.ambient.label, "agent-finished");
    }

    #[test]
    fn agent_input_required_and_error_preempt_focus_and_calls() {
        let plan = resolve_workplace_lighting(
            MicMuteState::LiveUnmuted,
            PresenceState::InCall,
            AgentSignal::InputRequired,
        );
        assert_eq!(plan.mic_led_on, Some(false));
        assert_eq!(plan.ambient.label, "input-required");
        assert!(plan.ambient.pulse);

        let focus = resolve_workplace_lighting(
            MicMuteState::LiveUnmuted,
            PresenceState::DoNotDisturb,
            AgentSignal::Idle,
        );
        assert_eq!(focus.ambient.label, "focus-mode");
    }

    #[test]
    fn enterprise_policy_restricts_scripts_writes_and_vid_allowlist() {
        let mut pol = WorkplacePolicy::enterprise_restricted();
        assert!(!pol.allow_script_macros);
        assert!(!pol.allow_hardware_writes);
        assert!(pol.allow_lighting);
        assert!(pol.require_signed_bundles);
        assert!(pol.permits_vid(0x046D));

        pol.allowed_vids.push(0x046D); // Logitech only
        assert!(pol.permits_vid(0x046D));
        assert!(!pol.permits_vid(0x1532));
    }
}
