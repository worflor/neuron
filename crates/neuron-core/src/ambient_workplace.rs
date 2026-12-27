// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Enterprise Workplace Ambient Lighting, Audience-Split Semantic Arbitration, & Admin Policy.
//!
//! Enforces four core invariants for business-deployed RGB & status beacons:
//! 1. **Strict Mute Truth & Disconnect Safety:** [`MicLedDirective`] is driven *exclusively* by
//!    [`MicMuteState`], and `MicMuteState::Unknown` emits `ClearStaleUnknown` so a disconnected
//!    authoritative source never leaves a stale mute LED illuminated indefinitely.
//! 2. **Audience-Split Routing:** Outward-facing `RoomBusylight` (Kuando/Luxafor) and inward-facing
//!    `DeskSurface` (X-keys/Stream Deck/Razer) arbitrate independently so an AI agent requesting
//!    approval never drops your hallway beacon out of solid red while presenting to 200 colleagues.
//! 3. **Freshness & Accessibility:** Stale feeds expire cleanly (`expire_stale_signals`) instead
//!    of communicating confidently wrong state, and [`AccessibilityPrefs`] supports reduced motion,
//!    brightness caps, and colorblind-safe high-contrast cues without losing semantic meaning.
//! 4. **Monotonic Fail-Closed IT Policy:** `P_effective = P_org ∩ P_user` (`WorkplacePolicy::intersect`)
//!    ensures user preferences can only further restrict—never weaken—organizational policy, and
//!    `VidPolicy::AllowList(vec![])` is strictly deny-all.

use crate::hid_ups::UpsPowerEdge;

/// Authoritative physical or OS-reported microphone mute state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MicMuteState {
    #[default]
    Unknown,
    LiveUnmuted,
    Muted,
}

/// Explicit hardware directive for the dedicated microphone mute indicator LED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicLedDirective {
    /// Authoritative source confirms mic is muted — illuminate mute indicator.
    AssertMuted,
    /// Authoritative source confirms mic is live — extinguish mute indicator.
    AssertLive,
    /// Authoritative source is unknown or disconnected — explicitly clear any stale mute LED
    /// rather than leaving a stuck indicator that lies about microphone state.
    ClearStaleUnknown,
}

impl MicLedDirective {
    #[must_use]
    pub const fn hardware_led_state(self) -> bool {
        matches!(self, Self::AssertMuted)
    }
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

/// Physical power-backup alert derived from [`UpsPowerEdge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAlert {
    /// Utility AC lost (`UpsPowerEdge::OnBattery`).
    OnBattery,
    /// Below capacity limit (`UpsPowerEdge::LowBattery`) — imminent shutdown.
    LowBattery,
}

impl PowerAlert {
    #[must_use]
    pub const fn from_ups_edge(edge: UpsPowerEdge) -> Option<Self> {
        match edge {
            UpsPowerEdge::OnBattery => Some(Self::OnBattery),
            UpsPowerEdge::LowBattery => Some(Self::LowBattery),
            UpsPowerEdge::OnAcPower | UpsPowerEdge::BatteryRestored => None,
        }
    }
}

/// Unified semantic inputs collected from OS audio, Teams/Zoom, Claude Code, and HID UPS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkplaceSignals {
    pub mic: MicMuteState,
    /// True when local VAD / Teams "You're muted" detector sees speech while muted.
    pub speaking_while_muted: bool,
    pub presence: PresenceState,
    pub agent: AgentSignal,
    pub power_alert: Option<PowerAlert>,
    /// True when an active meeting has `<= N` minutes remaining.
    pub meeting_ending_soon: bool,
    /// True when the local user's hand is raised in Teams/Zoom.
    pub hand_raised: bool,
}

/// Monotonic millisecond timestamps for each authoritative signal source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignalTimestampsMs {
    pub mic_ms: u64,
    pub presence_ms: u64,
    pub agent_ms: u64,
    pub power_ms: u64,
}

/// Maximum allowed staleness (in ms) before a disconnected source degrades safely to unknown/idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignalFreshnessPolicy {
    pub mic_ttl_ms: u64,
    pub presence_ttl_ms: u64,
    pub agent_ttl_ms: u64,
    pub power_ttl_ms: u64,
}

impl Default for SignalFreshnessPolicy {
    fn default() -> Self {
        Self {
            mic_ttl_ms: 10_000,
            presence_ttl_ms: 60_000,
            agent_ttl_ms: 300_000,
            power_ttl_ms: 30_000,
        }
    }
}

/// Expire stale or disconnected signal feeds so Neuron never displays confidently wrong state.
#[must_use]
pub const fn expire_stale_signals(
    mut signals: WorkplaceSignals,
    ts: SignalTimestampsMs,
    now_ms: u64,
    ttl: SignalFreshnessPolicy,
) -> WorkplaceSignals {
    if now_ms < ts.mic_ms || now_ms - ts.mic_ms > ttl.mic_ttl_ms {
        signals.mic = MicMuteState::Unknown;
        signals.speaking_while_muted = false;
    }
    if now_ms < ts.presence_ms || now_ms - ts.presence_ms > ttl.presence_ttl_ms {
        signals.presence = PresenceState::Unknown;
        signals.meeting_ending_soon = false;
        signals.hand_raised = false;
    }
    if now_ms < ts.agent_ms || now_ms - ts.agent_ms > ttl.agent_ttl_ms {
        signals.agent = AgentSignal::Idle;
    }
    if now_ms < ts.power_ms || now_ms - ts.power_ms > ttl.power_ttl_ms {
        signals.power_alert = None;
    }
    signals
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
    pub const TALKING_WHILE_MUTED: Self = Self { r: 255, g: 0, b: 140, pulse: true, label: "talking-while-muted" };
    pub const POWER_EMERGENCY_RED: Self = Self { r: 255, g: 16, b: 16, pulse: true, label: "power-emergency" };
    pub const POWER_BATTERY_AMBER: Self = Self { r: 255, g: 130, b: 0, pulse: true, label: "power-on-battery" };
    pub const INPUT_REQUIRED_AMBER: Self = Self { r: 255, g: 165, b: 0, pulse: true, label: "input-required" };
    pub const AGENT_ERROR_RED: Self = Self { r: 255, g: 24, b: 24, pulse: true, label: "agent-error" };
    pub const IN_CALL_RED: Self = Self { r: 220, g: 0, b: 0, pulse: false, label: "in-call" };
    pub const MEETING_ENDING_AMBER: Self = Self { r: 255, g: 180, b: 30, pulse: true, label: "meeting-ending-soon" };
    pub const HAND_RAISED_CYAN: Self = Self { r: 0, g: 180, b: 255, pulse: false, label: "hand-raised" };
    pub const AGENT_FINISHED_GREEN: Self = Self { r: 0, g: 230, b: 90, pulse: true, label: "agent-finished" };
    pub const FOCUS_VIOLET: Self = Self { r: 138, g: 43, b: 226, pulse: false, label: "focus-mode" };
    pub const AVAILABLE_GREEN: Self = Self { r: 0, g: 180, b: 60, pulse: false, label: "available" };
    pub const BUSY_AMBER: Self = Self { r: 255, g: 140, b: 0, pulse: false, label: "busy" };

    /// Scale RGB channels by `brightness_pct` (`10..=100`).
    #[must_use]
    pub const fn scaled(self, brightness_pct: u8) -> Self {
        let pct = if brightness_pct < 10 {
            10
        } else if brightness_pct > 100 {
            100
        } else {
            brightness_pct
        } as u16;
        Self {
            r: (((self.r as u16) * pct + 50) / 100) as u8,
            g: (((self.g as u16) * pct + 50) / 100) as u8,
            b: (((self.b as u16) * pct + 50) / 100) as u8,
            pulse: self.pulse,
            label: self.label,
        }
    }
}

/// Visual accessibility preferences preserving semantic meaning under reduced motion or colorblindness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessibilityPrefs {
    /// Convert flashing/pulsing cues into calm persistent lighting (no strobe).
    pub reduced_motion: bool,
    /// Global brightness ceiling (`10..=100`%).
    pub max_brightness_pct: u8,
    /// Remap red/green cues onto an Okabe-Ito-inspired high-contrast Blue/Amber/Magenta/White palette.
    pub colorblind_safe: bool,
}

impl Default for AccessibilityPrefs {
    fn default() -> Self {
        Self {
            reduced_motion: false,
            max_brightness_pct: 100,
            colorblind_safe: false,
        }
    }
}

/// Configurable IT/user arbitration rules governing how signals route across output audiences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArbitrationRules {
    /// Keep `RoomBusylight` solid red during `InCall`/`Presenting` even when `AgentSignal` fires.
    pub protect_room_beacon_in_call: bool,
    /// Suppress non-urgent `AgentSignal::Finished` on `DeskSurface` while `Presenting`.
    pub suppress_non_urgent_agent_while_presenting: bool,
    /// Pulse `DeskSurface` + flag `mic_led_blink` when speech is detected while muted.
    pub enable_talking_while_muted_alert: bool,
    /// Allow UPS `OnBattery`/`LowBattery` alerts to override `DoNotDisturb` and `Presenting`.
    pub emergency_ups_overrides_all: bool,
    /// Only paint `RoomBusylight` red for `MicMuteState::Muted` when actually `InCall`/`Presenting`.
    pub room_mute_red_only_in_call: bool,
}

impl Default for ArbitrationRules {
    fn default() -> Self {
        Self {
            protect_room_beacon_in_call: true,
            suppress_non_urgent_agent_while_presenting: true,
            enable_talking_while_muted_alert: true,
            emergency_ups_overrides_all: true,
            room_mute_red_only_in_call: true,
        }
    }
}

/// Audience-split workplace output plan with deterministic audit reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelPlan {
    /// Dedicated mute indicator LED (Logi Dock / HID Telephony `0x08/0x09` + `0x08/0x21`).
    /// Driven **exclusively** by [`MicMuteState`] — never mutated by presence, agent, or power.
    pub mic_led: MicLedDirective,
    /// True when the dedicated mute indicator should blink (talking-while-muted, suppressed if reduced_motion).
    pub mic_led_blink: bool,
    /// Outward-facing door/monitor beacon (Kuando Busylight Omega, Luxafor Flag).
    pub room_busylight: AmbientCue,
    /// Inward-facing desk surface (X-keys XK-24M-RGB, Stream Deck, Razer strip).
    pub desk_surface: AmbientCue,
    /// Audit label for which arbitration rule won `room_busylight`.
    pub room_reason: &'static str,
    /// Audit label for which arbitration rule won `desk_surface`.
    pub desk_reason: &'static str,
}

const fn remap_colorblind_cue(cue: AmbientCue) -> AmbientCue {
    // High-contrast Okabe-Ito-inspired remapping:
    // Available/Finished (green) -> Sky Blue (0, 158, 255)
    // InCall/Error/Muted (red) -> Vermilion/Magenta (213, 94, 0) or (204, 121, 167)
    let (r, g, b) = match cue.label.as_bytes() {
        b"available" | b"agent-finished" => (0, 158, 255),
        b"mic-muted" | b"in-call" | b"agent-error" | b"power-emergency" => (213, 94, 0),
        _ => (cue.r, cue.g, cue.b),
    };
    AmbientCue { r, g, b, pulse: cue.pulse, label: cue.label }
}

/// Apply [`AccessibilityPrefs`] (reduced motion, brightness cap, colorblind-safe palette) to a [`ChannelPlan`].
#[must_use]
pub const fn apply_accessibility(mut plan: ChannelPlan, prefs: AccessibilityPrefs) -> ChannelPlan {
    if prefs.colorblind_safe {
        plan.room_busylight = remap_colorblind_cue(plan.room_busylight);
        plan.desk_surface = remap_colorblind_cue(plan.desk_surface);
    }
    if prefs.reduced_motion {
        plan.mic_led_blink = false;
        plan.room_busylight.pulse = false;
        plan.desk_surface.pulse = false;
    }
    if prefs.max_brightness_pct < 100 {
        plan.room_busylight = plan.room_busylight.scaled(prefs.max_brightness_pct);
        plan.desk_surface = plan.desk_surface.scaled(prefs.max_brightness_pct);
    }
    plan
}

/// Arbitrate live [`WorkplaceSignals`] into an audience-split [`ChannelPlan`].
#[must_use]
pub const fn arbitrate_workplace(
    signals: WorkplaceSignals,
    rules: ArbitrationRules,
) -> ChannelPlan {
    // 1. Dedicated Mute LED: strict authoritative truth; Unknown explicitly clears stale LEDs.
    let mic_led = match signals.mic {
        MicMuteState::Muted => MicLedDirective::AssertMuted,
        MicMuteState::LiveUnmuted => MicLedDirective::AssertLive,
        MicMuteState::Unknown => MicLedDirective::ClearStaleUnknown,
    };
    let mic_led_blink = rules.enable_talking_while_muted_alert
        && matches!(signals.mic, MicMuteState::Muted)
        && signals.speaking_while_muted;

    let in_live_session = matches!(
        signals.presence,
        PresenceState::InCall | PresenceState::Presenting
    );

    // 2. Emergency physical power loss (UPS) overrides everything if enabled.
    if rules.emergency_ups_overrides_all {
        if let Some(alert) = signals.power_alert {
            let cue = match alert {
                PowerAlert::LowBattery => AmbientCue::POWER_EMERGENCY_RED,
                PowerAlert::OnBattery => AmbientCue::POWER_BATTERY_AMBER,
            };
            return ChannelPlan {
                mic_led,
                mic_led_blink,
                room_busylight: cue,
                desk_surface: cue,
                room_reason: "ups-emergency-override",
                desk_reason: "ups-emergency-override",
            };
        }
    }

    // 3. Outward-facing Room Busylight (for coworkers walking by).
    let (room_busylight, room_reason) = if in_live_session && rules.protect_room_beacon_in_call {
        let cue = if matches!(signals.mic, MicMuteState::Muted) {
            AmbientCue::MIC_MUTED_RED
        } else {
            AmbientCue::IN_CALL_RED
        };
        (cue, "protected-in-call")
    } else {
        match signals.agent {
            AgentSignal::Error => (AmbientCue::AGENT_ERROR_RED, "agent-error"),
            AgentSignal::InputRequired => (AmbientCue::INPUT_REQUIRED_AMBER, "agent-input-required"),
            _ => match signals.presence {
                PresenceState::InCall | PresenceState::Presenting => {
                    let cue = if matches!(signals.mic, MicMuteState::Muted) {
                        AmbientCue::MIC_MUTED_RED
                    } else {
                        AmbientCue::IN_CALL_RED
                    };
                    (cue, "in-call")
                }
                PresenceState::DoNotDisturb => (AmbientCue::FOCUS_VIOLET, "focus-dnd"),
                PresenceState::Busy | PresenceState::BeRightBack | PresenceState::Away => {
                    (AmbientCue::BUSY_AMBER, "busy")
                }
                PresenceState::Available => {
                    if !rules.room_mute_red_only_in_call && matches!(signals.mic, MicMuteState::Muted) {
                        (AmbientCue::MIC_MUTED_RED, "mic-muted")
                    } else {
                        (AmbientCue::AVAILABLE_GREEN, "available")
                    }
                }
                PresenceState::Offline | PresenceState::Unknown => {
                    if !rules.room_mute_red_only_in_call && matches!(signals.mic, MicMuteState::Muted) {
                        (AmbientCue::MIC_MUTED_RED, "mic-muted")
                    } else {
                        (AmbientCue::OFF, "idle")
                    }
                }
            },
        }
    };

    // 4. Inward-facing Desk Surface (private cues for the user).
    let (desk_surface, desk_reason) = if mic_led_blink {
        (AmbientCue::TALKING_WHILE_MUTED, "talking-while-muted")
    } else {
        match signals.agent {
            AgentSignal::Error => (AmbientCue::AGENT_ERROR_RED, "agent-error"),
            AgentSignal::InputRequired => (AmbientCue::INPUT_REQUIRED_AMBER, "agent-input-required"),
            AgentSignal::Finished
                if !(matches!(signals.presence, PresenceState::Presenting)
                    && rules.suppress_non_urgent_agent_while_presenting) =>
            {
                (AmbientCue::AGENT_FINISHED_GREEN, "agent-finished")
            }
            _ if in_live_session && signals.hand_raised => {
                (AmbientCue::HAND_RAISED_CYAN, "hand-raised")
            }
            _ if in_live_session && signals.meeting_ending_soon => {
                (AmbientCue::MEETING_ENDING_AMBER, "meeting-ending-soon")
            }
            _ => (room_busylight, "mirror-room"),
        }
    };

    ChannelPlan {
        mic_led,
        mic_led_blink,
        room_busylight,
        desk_surface,
        room_reason,
        desk_reason,
    }
}

/// Partial-failure recovery strategy for coordinated multi-bus KVM switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvmFailurePolicy {
    /// If DDC/CI monitor switch fails after switching Logitech host, roll the receiver back.
    RollbackHostOnDisplayFailure { previous_host_slot: u8 },
    /// Leave completed steps in place and report partial completion.
    BestEffort,
}

/// Coordinated multi-bus KVM switch plan (DDC/CI monitor `VCP 0x60` + Logi Bolt Easy-Switch).
/// Modeled honestly as a two-phase transaction with verification and partial-failure recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KvmSwitchPlan {
    pub monitor_input_vcp60: u8,
    pub logi_host_slot: u8,
    pub mute_mic_on_leave: bool,
    pub display_switch_delay_ms: u16,
    pub failure_policy: KvmFailurePolicy,
}

/// Explicit USB Vendor ID policy — never fails open on an empty allowlist.
/// Note: USB VIDs are a compatibility/policy restriction, not cryptographic hardware identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VidPolicy {
    /// Personal / unmanaged workstations: permit any USB Vendor ID.
    AllowAll,
    /// Managed enterprise workstations: permit **only** listed VIDs (empty list = deny all).
    AllowList(Vec<u16>),
}

impl VidPolicy {
    /// Monotonic intersection: `AllowAll ∩ X = X`, `AllowList(A) ∩ AllowList(B) = AllowList(A ∩ B)`.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::AllowAll, Self::AllowAll) => Self::AllowAll,
            (Self::AllowAll, Self::AllowList(xs)) | (Self::AllowList(xs), Self::AllowAll) => {
                let mut out = xs.clone();
                out.sort_unstable();
                out.dedup();
                Self::AllowList(out)
            }
            (Self::AllowList(a), Self::AllowList(b)) => {
                let mut out: Vec<u16> = a.iter().copied().filter(|v| b.contains(v)).collect();
                out.sort_unstable();
                out.dedup();
                Self::AllowList(out)
            }
        }
    }
}

/// Structured audit record emitted whenever [`WorkplacePolicy`] denies an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDenial {
    pub boundary: &'static str,
    pub reason: &'static str,
    pub vid: Option<u16>,
}

impl core::fmt::Display for PolicyDenial {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.vid {
            Some(v) => write!(f, "workplace policy denied {} (vid={v:#06x}): {}", self.boundary, self.reason),
            None => write!(f, "workplace policy denied {}: {}", self.boundary, self.reason),
        }
    }
}

impl std::error::Error for PolicyDenial {}

/// Offline, Intune/GPO-friendly administrator policy for managed workplace deployments.
///
/// Managed IT locations (read-only, root/SYSTEM-owned):
/// - Windows: `HKLM\SOFTWARE\Policies\WofloLabs\Neuron` > `%ProgramData%\WofloLabs\Neuron\policy.toml`
/// - Linux: `/etc/neuron/policy.toml` (`0644`, `uid == 0`, `O_NOFOLLOW`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkplacePolicy {
    pub allow_script_macros: bool,
    pub allow_hardware_writes: bool,
    pub allow_lighting: bool,
    pub require_signed_bundles: bool,
    pub vid_policy: VidPolicy,
}

impl Default for WorkplacePolicy {
    fn default() -> Self {
        Self {
            allow_script_macros: true,
            allow_hardware_writes: true,
            allow_lighting: true,
            require_signed_bundles: false,
            vid_policy: VidPolicy::AllowAll,
        }
    }
}

impl WorkplacePolicy {
    /// Fail-closed locked-down preset for regulated corporate workstations:
    /// no script execution, no hardware register writes, signed bundles required,
    /// and **deny-all VIDs** until IT explicitly allowlists approved hardware.
    #[must_use]
    pub fn enterprise_restricted() -> Self {
        Self {
            allow_script_macros: false,
            allow_hardware_writes: false,
            allow_lighting: true,
            require_signed_bundles: true,
            vid_policy: VidPolicy::AllowList(Vec::new()),
        }
    }

    /// Compute `P_effective = P_org ∩ P_user`.
    /// User preferences can only further restrict organizational policy, never weaken it.
    #[must_use]
    pub fn intersect(&self, user: &Self) -> Self {
        Self {
            allow_script_macros: self.allow_script_macros && user.allow_script_macros,
            allow_hardware_writes: self.allow_hardware_writes && user.allow_hardware_writes,
            allow_lighting: self.allow_lighting && user.allow_lighting,
            require_signed_bundles: self.require_signed_bundles || user.require_signed_bundles,
            vid_policy: self.vid_policy.intersect(&user.vid_policy),
        }
    }

    #[must_use]
    pub fn permits_vid(&self, vid: u16) -> bool {
        match &self.vid_policy {
            VidPolicy::AllowAll => true,
            VidPolicy::AllowList(list) => list.contains(&vid),
        }
    }

    pub fn enforce_vid(&self, vid: u16) -> Result<(), PolicyDenial> {
        if self.permits_vid(vid) {
            Ok(())
        } else {
            Err(PolicyDenial {
                boundary: "usb-vid",
                reason: "vendor id not in enterprise allowlist",
                vid: Some(vid),
            })
        }
    }

    pub fn enforce_lighting(&self, vid: u16) -> Result<(), PolicyDenial> {
        self.enforce_vid(vid)?;
        if self.allow_lighting {
            Ok(())
        } else {
            Err(PolicyDenial {
                boundary: "lighting",
                reason: "lighting output disabled by workplace policy",
                vid: Some(vid),
            })
        }
    }

    pub fn enforce_hardware_write(&self, vid: u16) -> Result<(), PolicyDenial> {
        self.enforce_vid(vid)?;
        if self.allow_hardware_writes {
            Ok(())
        } else {
            Err(PolicyDenial {
                boundary: "hardware-write",
                reason: "hardware configuration writes disabled by workplace policy",
                vid: Some(vid),
            })
        }
    }

    pub fn enforce_script_macro(&self) -> Result<(), PolicyDenial> {
        if self.allow_script_macros {
            Ok(())
        } else {
            Err(PolicyDenial {
                boundary: "script-macro",
                reason: "script macro execution disabled by workplace policy",
                vid: None,
            })
        }
    }

    pub fn enforce_signed_bundle(&self, signature_verified: bool) -> Result<(), PolicyDenial> {
        if !self.require_signed_bundles || signature_verified {
            Ok(())
        } else {
            Err(PolicyDenial {
                boundary: "signed-bundle",
                reason: "unsigned or unverified bundle rejected by workplace policy",
                vid: None,
            })
        }
    }
}

/// Maximum size of a policy file read by [`verify_linux_policy_file_acl`] (64 KiB).
pub const MAX_POLICY_FILE_BYTES: u64 = 64 * 1024;

/// Layered authority model: `P_effective = P_organization ∩ P_user ∩ P_session`.
///
/// Each authority owns its own layer. Lower-privilege layers (`user`, `session`) can further
/// restrict permissions but can never expand `organization` permissions, while trusted IT updates
/// to `organization` can legitimately relax restrictions without restarting the process.
#[derive(Debug, Clone, Default)]
pub struct LayeredWorkplacePolicy {
    pub organization: WorkplacePolicy,
    pub user: WorkplacePolicy,
    pub session: WorkplacePolicy,
}

impl LayeredWorkplacePolicy {
    #[must_use]
    pub fn effective(&self) -> WorkplacePolicy {
        self.organization
            .intersect(&self.user)
            .intersect(&self.session)
    }
}

struct CachedLayeredPolicy {
    layers: LayeredWorkplacePolicy,
    effective: std::sync::Arc<WorkplacePolicy>,
}

impl Default for CachedLayeredPolicy {
    fn default() -> Self {
        let layers = LayeredWorkplacePolicy::default();
        let effective = std::sync::Arc::new(layers.effective());
        Self { layers, effective }
    }
}

static LAYERED_POLICY: std::sync::OnceLock<std::sync::RwLock<CachedLayeredPolicy>> =
    std::sync::OnceLock::new();
static POLICY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

thread_local! {
    static TLS_POLICY_CACHE: std::cell::RefCell<Option<(u64, std::sync::Arc<WorkplacePolicy>)>> =
        const { std::cell::RefCell::new(None) };
}

fn policy_lock() -> &'static std::sync::RwLock<CachedLayeredPolicy> {
    LAYERED_POLICY.get_or_init(|| std::sync::RwLock::new(CachedLayeredPolicy::default()))
}

/// Zero-allocation, lock-free-fast-path handle to the precomputed effective [`WorkplacePolicy`]
/// (`org ∩ user ∩ session`). Steady-state callers execute a single `Acquire` atomic generation load
/// + thread-local cache hit with zero `RwLock` contention across cores.
#[must_use]
pub fn active_workplace_policy_arc() -> std::sync::Arc<WorkplacePolicy> {
    let gen = POLICY_GEN.load(std::sync::atomic::Ordering::Acquire);
    let cached = TLS_POLICY_CACHE.try_with(|cell| {
        let borrow = cell.borrow();
        if let Some((cached_gen, ref arc)) = *borrow {
            if cached_gen == gen {
                return Some(std::sync::Arc::clone(arc));
            }
        }
        None
    });
    if let Ok(Some(arc)) = cached {
        return arc;
    }
    let fresh = {
        let guard = policy_lock().read().unwrap_or_else(|e| e.into_inner());
        let arc = std::sync::Arc::clone(&guard.effective);
        // Re-read generation while holding the read lock so TLS never caches a stale generation.
        let confirmed_gen = POLICY_GEN.load(std::sync::atomic::Ordering::Acquire);
        (confirmed_gen, arc)
    };
    let _ = TLS_POLICY_CACHE.try_with(|cell| {
        *cell.borrow_mut() = Some((fresh.0, std::sync::Arc::clone(&fresh.1)));
    });
    fresh.1
}

/// Read the effective runtime [`WorkplacePolicy`] (`organization ∩ user ∩ session`).
#[must_use]
pub fn active_workplace_policy() -> WorkplacePolicy {
    (*active_workplace_policy_arc()).clone()
}

/// Update the trusted IT/organization policy layer (e.g. from root-owned `/etc/neuron/policy.toml`
/// or `HKLM\SOFTWARE\Policies\WofloLabs\Neuron`). Can legitimately tighten or relax org rules
/// without a restart, while user/session restrictions remain intersected.
pub fn set_organization_workplace_policy(policy: WorkplacePolicy) {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    guard.layers.organization = policy;
    guard.effective = std::sync::Arc::new(guard.layers.effective());
    POLICY_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Update the user policy layer. Can never expand permissions beyond `organization`.
pub fn set_user_workplace_policy(policy: WorkplacePolicy) {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    guard.layers.user = policy;
    guard.effective = std::sync::Arc::new(guard.layers.effective());
    POLICY_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Update the ephemeral session policy layer. Can never expand permissions beyond
/// `organization ∩ user`.
pub fn set_session_workplace_policy(policy: WorkplacePolicy) {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    guard.layers.session = policy;
    guard.effective = std::sync::Arc::new(guard.layers.effective());
    POLICY_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Convenience setter for untrusted/user-layer updates; routes to [`set_user_workplace_policy`]
/// so calling this with `WorkplacePolicy::default()` can NEVER weaken an installed IT
/// `organization` policy.
pub fn set_active_workplace_policy(policy: WorkplacePolicy) {
    set_user_workplace_policy(policy);
}

/// Default read-only organization IT policy paths per platform.
pub const LINUX_ORG_POLICY_PATH: &str = "/etc/neuron/policy.toml";
pub const MACOS_ORG_POLICY_PATH: &str = "/Library/Application Support/WofloLabs/Neuron/policy.toml";
pub const WINDOWS_ORG_POLICY_PATH: &str = r"C:\ProgramData\WofloLabs\Neuron\policy.toml";

/// Return the default organization policy file path for the current target OS.
#[must_use]
pub const fn default_org_policy_path() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        MACOS_ORG_POLICY_PATH
    }
    #[cfg(target_os = "windows")]
    {
        WINDOWS_ORG_POLICY_PATH
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        LINUX_ORG_POLICY_PATH
    }
}

/// Verify Unix (Linux, macOS, BSD) read-only IT policy file ownership & permissions via a
/// TOCTOU-free `openat(O_NOFOLLOW | O_CLOEXEC)` directory-descriptor chain from `/`.
///
/// Every ancestor directory and the final file must be owned by root (`uid == 0`), free of
/// symlinks, non-world-writable, and bounded to [`MAX_POLICY_FILE_BYTES`]. On macOS, the
/// system-managed `/Library/Application Support` directory (`gid == 80`, `admin`) is permitted
/// to carry group-write (`0o020`) while world-write (`0o002`) remains unconditionally forbidden.
#[cfg(unix)]
pub fn verify_unix_policy_file_acl(path: &std::path::Path) -> anyhow::Result<String> {
    use std::ffi::CString;
    use std::io::Read as _;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Component;

    if !path.is_absolute() {
        anyhow::bail!("policy path must be absolute");
    }

    let mut segments: Vec<CString> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => {
                let c = CString::new(seg.as_bytes())
                    .map_err(|_| anyhow::anyhow!("policy path segment contains NUL byte"))?;
                segments.push(c);
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                anyhow::bail!("policy path must be normalized without '.' or '..' components");
            }
        }
    }
    let Some((leaf, dirs)) = segments.split_last() else {
        anyhow::bail!("policy path must point to a regular file, not '/'");
    };

    // Helper: fstat an open fd and verify root ownership & directory permissions.
    let check_dir_fd = |fd: i32, depth: usize, parent_name: &str, name: &str| -> anyhow::Result<()> {
        let mut st: libc::stat = unsafe { core::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            anyhow::bail!("policy ancestor '{name}' is not a real directory");
        }
        if st.st_uid != 0 {
            anyhow::bail!("policy ancestor '{name}' is not owned by root (uid={})", st.st_uid);
        }
        let mode = st.st_mode & 0o777;
        #[cfg(target_os = "macos")]
        let allow_admin_group_write =
            depth == 2 && parent_name == "Library" && name == "Application Support" && st.st_gid == 80;
        #[cfg(not(target_os = "macos"))]
        let allow_admin_group_write = {
            let _ = (depth, parent_name, name);
            false
        };
        let forbidden_bits = if allow_admin_group_write { 0o002 } else { 0o022 };
        if (mode & forbidden_bits) != 0 {
            anyhow::bail!(
                "policy ancestor '{name}' is group- or world-writable (mode={mode:o})"
            );
        }
        Ok(())
    };

    // Open root '/' and walk each directory component with openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC).
    let root_raw = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
    check_dir_fd(std::os::fd::AsRawFd::as_raw_fd(&dir_fd), 0, "", "/")?;
    let mut prev_name = String::from("/");

    for (idx, seg) in dirs.iter().enumerate() {
        let next_raw = unsafe {
            libc::openat(
                std::os::fd::AsRawFd::as_raw_fd(&dir_fd),
                seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        let seg_str = seg.to_string_lossy();
        check_dir_fd(
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd),
            idx + 1,
            &prev_name,
            &seg_str,
        )?;
        prev_name = seg_str.into_owned();
    }

    let file_raw = unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if file_raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { std::fs::File::from_raw_fd(file_raw) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("policy path is not a regular file");
    }
    if meta.uid() != 0 {
        anyhow::bail!("policy file is not owned by root (uid={})", meta.uid());
    }
    if (meta.mode() & 0o022) != 0 {
        anyhow::bail!(
            "policy file is group- or world-writable (mode={:o})",
            meta.mode() & 0o777
        );
    }
    if meta.len() > MAX_POLICY_FILE_BYTES {
        anyhow::bail!(
            "policy file exceeds max size ({} > {MAX_POLICY_FILE_BYTES})",
            meta.len()
        );
    }
    let mut content = String::new();
    file.take(MAX_POLICY_FILE_BYTES + 1).read_to_string(&mut content)?;
    if content.len() as u64 > MAX_POLICY_FILE_BYTES {
        anyhow::bail!("policy file content exceeds max size ({MAX_POLICY_FILE_BYTES})");
    }
    Ok(content)
}

/// Backwards-compatible alias for [`verify_unix_policy_file_acl`] on Linux.
#[cfg(target_os = "linux")]
pub use verify_unix_policy_file_acl as verify_linux_policy_file_acl;

/// Verify Windows IT policy file owner SID, reparse-point safety, and DACL write/delete/ACL ACEs
/// (`%ProgramData%\WofloLabs\Neuron\policy.toml`):
/// rejects relative paths, symlinks/NTFS junctions (`FILE_ATTRIBUTE_REPARSE_POINT`) on any
/// ancestor or the file itself, requires owner SID to be `SYSTEM` or `Administrators`, rejects
/// NULL DACLs and unsupported or non-admin write/delete/ACL allow ACEs, and bounds reads to
/// [`MAX_POLICY_FILE_BYTES`].
#[cfg(target_os = "windows")]
pub fn verify_windows_policy_file_acl(path: &std::path::Path) -> anyhow::Result<String> {
    use std::io::Read as _;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::FromRawHandle as _;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 4;
    const ACL_SIZE_INFORMATION_CLASS: u32 = 2;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_ALLOWED_COMPOUND_ACE_TYPE: u8 = 4;
    const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 5;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
    const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 11;
    const UNTRUSTED_WRITE_MASK: u32 = 0x0002 // FILE_WRITE_DATA
        | 0x0004 // FILE_APPEND_DATA
        | 0x0010 // FILE_WRITE_EA
        | 0x0100 // FILE_WRITE_ATTRIBUTES
        | 0x0001_0000 // DELETE
        | 0x0004_0000 // WRITE_DAC
        | 0x0008_0000 // WRITE_OWNER
        | 0x1000_0000 // GENERIC_ALL
        | 0x4000_0000; // GENERIC_WRITE
    const WIN_LOCAL_SYSTEM_SID: i32 = 22;
    const WIN_BUILTIN_ADMINISTRATORS_SID: i32 = 26;

    #[repr(C)]
    struct AclSizeInformation {
        ace_count: u32,
        acl_bytes_in_use: u32,
        acl_bytes_free: u32,
    }
    #[repr(C)]
    struct AceHeader {
        ace_type: u8,
        ace_flags: u8,
        ace_size: u16,
    }
    #[repr(C)]
    struct AccessAllowedAce {
        header: AceHeader,
        mask: u32,
        sid_start: u32,
    }

    #[repr(C)]
    struct ByHandleFileInfo {
        file_attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    const _: () = assert!(
        core::mem::size_of::<ByHandleFileInfo>() == 52
            && core::mem::align_of::<ByHandleFileInfo>() == 4
    );

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn GetFileInformationByHandle(
            h_file: *mut core::ffi::c_void,
            lp_file_information: *mut ByHandleFileInfo,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            h_file: *mut core::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn GetSecurityInfo(
            handle: *mut core::ffi::c_void,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut core::ffi::c_void,
            ppsid_group: *mut *mut core::ffi::c_void,
            pp_dacl: *mut *mut core::ffi::c_void,
            pp_sacl: *mut *mut core::ffi::c_void,
            pp_security_descriptor: *mut *mut core::ffi::c_void,
        ) -> u32;
        fn EqualSid(p_sid1: *mut core::ffi::c_void, p_sid2: *mut core::ffi::c_void) -> i32;
        fn IsWellKnownSid(p_sid: *mut core::ffi::c_void, well_known_sid_type: i32) -> i32;
        fn IsValidSid(p_sid: *mut core::ffi::c_void) -> i32;
        fn GetLengthSid(p_sid: *mut core::ffi::c_void) -> u32;
        fn GetAclInformation(
            p_acl: *mut core::ffi::c_void,
            p_acl_information: *mut core::ffi::c_void,
            n_acl_information_length: u32,
            dw_acl_information_class: u32,
        ) -> i32;
        fn GetAce(
            p_acl: *mut core::ffi::c_void,
            dw_ace_index: u32,
            p_ace: *mut *mut core::ffi::c_void,
        ) -> i32;
    }

    if !path.is_absolute() {
        anyhow::bail!("policy path must be absolute");
    }
    let to_wide = |p: &std::path::Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(core::iter::once(0)).collect()
    };

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_DELETE_CHILD: u32 = 0x0000_0040;
    // Shared OS-root ancestors (e.g. C:\ProgramData) legitimately grant Users append/create on
    // stock Windows, but must never grant non-admins delete, delete-child, or ACL takeover.
    const ANCESTOR_ROOT_UNTRUSTED_MASK: u32 =
        0x0001_0000 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | FILE_DELETE_CHILD;

    // NT SERVICE\TrustedInstaller (S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464)
    // owns OS roots such as `C:\` on stock Windows 10/11.
    const fn sid_s_1_5_80(a: u32, b: u32, c: u32, d: u32, e: u32) -> [u8; 32] {
        let mut s = [0u8; 32];
        s[0] = 1; // SID_REVISION
        s[1] = 6; // sub-authority count
        s[7] = 5; // SECURITY_NT_AUTHORITY (0,0,0,0,0,5)
        let subs = [80u32, a, b, c, d, e];
        let mut i = 0;
        while i < subs.len() {
            let le = subs[i].to_le_bytes();
            let o = 8 + i * 4;
            s[o] = le[0];
            s[o + 1] = le[1];
            s[o + 2] = le[2];
            s[o + 3] = le[3];
            i += 1;
        }
        s
    }
    const TRUSTED_INSTALLER_SID: [u8; 32] = sid_s_1_5_80(
        956_008_885,
        3_418_522_649,
        1_831_038_044,
        1_853_292_631,
        2_271_478_464,
    );

    let is_trusted_sid = |sid: *mut core::ffi::c_void, allow_trusted_installer: bool| -> bool {
        let mut ti = TRUSTED_INSTALLER_SID;
        !sid.is_null()
            && unsafe {
                IsValidSid(sid) != 0
                    && (IsWellKnownSid(sid, WIN_LOCAL_SYSTEM_SID) != 0
                        || IsWellKnownSid(sid, WIN_BUILTIN_ADMINISTRATORS_SID) != 0
                        || (allow_trusted_installer
                            && EqualSid(sid, ti.as_mut_ptr().cast()) != 0))
            }
    };

    let verify_handle_owner_and_dacl =
        |handle: *mut core::ffi::c_void,
         label: &str,
         untrusted_mask: u32,
         allow_trusted_installer: bool|
         -> anyhow::Result<()> {
            let mut owner_sid: *mut core::ffi::c_void = core::ptr::null_mut();
            let mut dacl: *mut core::ffi::c_void = core::ptr::null_mut();
            let mut sd: *mut core::ffi::c_void = core::ptr::null_mut();
            let sec_err = unsafe {
                GetSecurityInfo(
                    handle,
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut owner_sid,
                    core::ptr::null_mut(),
                    &mut dacl,
                    core::ptr::null_mut(),
                    &mut sd,
                )
            };
            if sec_err != 0 || owner_sid.is_null() || dacl.is_null() {
                if !sd.is_null() {
                    unsafe { LocalFree(sd) };
                }
                anyhow::bail!(
                    "failed to query Windows owner/DACL security info (or NULL DACL) for {label} (error {sec_err})"
                );
            }
            let owner_ok = is_trusted_sid(owner_sid, allow_trusted_installer);
            let mut dacl_err: Option<&'static str> = None;
            if owner_ok {
                let mut acl_info: AclSizeInformation = unsafe { core::mem::zeroed() };
                let ok = unsafe {
                    GetAclInformation(
                        dacl,
                        (&raw mut acl_info).cast(),
                        core::mem::size_of::<AclSizeInformation>() as u32,
                        ACL_SIZE_INFORMATION_CLASS,
                    )
                };
                if ok == 0 {
                    dacl_err = Some("GetAclInformation failed for DACL");
                } else {
                    for idx in 0..acl_info.ace_count {
                        let mut ace_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
                        if unsafe { GetAce(dacl, idx, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                            dacl_err = Some("GetAce failed while inspecting DACL");
                            break;
                        }
                        let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
                        const INHERIT_ONLY_ACE: u8 = 0x08;
                        if (header.ace_flags & INHERIT_ONLY_ACE) != 0 {
                            continue;
                        }
                        match header.ace_type {
                            ACCESS_ALLOWED_ACE_TYPE => {
                                let ace_size = usize::from(header.ace_size);
                                if ace_size < core::mem::size_of::<AccessAllowedAce>() {
                                    dacl_err = Some("DACL contains truncated ACCESS_ALLOWED_ACE");
                                    break;
                                }
                                let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
                                if (ace.mask & untrusted_mask) != 0 {
                                    let sid_ptr = core::ptr::addr_of!(ace.sid_start)
                                        .cast_mut()
                                        .cast::<core::ffi::c_void>();
                                    let sid_avail = ace_size.saturating_sub(core::mem::offset_of!(
                                        AccessAllowedAce,
                                        sid_start
                                    ));
                                    let sid_valid = unsafe { IsValidSid(sid_ptr) } != 0
                                        && (unsafe { GetLengthSid(sid_ptr) } as usize) <= sid_avail;
                                    if !sid_valid || !is_trusted_sid(sid_ptr, allow_trusted_installer) {
                                        dacl_err = Some(
                                            "DACL grants write/delete/ACL permission to invalid or non-admin SID",
                                        );
                                        break;
                                    }
                                }
                            }
                            ACCESS_ALLOWED_COMPOUND_ACE_TYPE
                            | ACCESS_ALLOWED_OBJECT_ACE_TYPE
                            | ACCESS_ALLOWED_CALLBACK_ACE_TYPE
                            | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {
                                dacl_err = Some("DACL contains unsupported allow ACE type");
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !sd.is_null() {
                unsafe { LocalFree(sd) };
            }
            if !owner_ok {
                anyhow::bail!("{label} owner SID is neither SYSTEM nor Administrators");
            }
            if let Some(reason) = dacl_err {
                anyhow::bail!("{label}: {reason}");
            }
            Ok(())
        };

    let verify_final_path =
        |handle: *mut core::ffi::c_void, expected: &std::path::Path, label: &str| -> anyhow::Result<()> {
            let mut buf = vec![0u16; 512];
            let mut len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
            if len == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if len as usize >= buf.len() {
                buf.resize(len as usize + 1, 0);
                len = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0) };
                if len == 0 || len as usize >= buf.len() {
                    anyhow::bail!("GetFinalPathNameByHandleW failed for {label}");
                }
            }
            let resolved = String::from_utf16_lossy(&buf[..len as usize]);
            let norm = |s: &str| -> String {
                let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                    format!(r"\\{rest}")
                } else {
                    s.strip_prefix(r"\\?\").unwrap_or(s).to_string()
                };
                stripped.trim_end_matches('\\').to_ascii_lowercase()
            };
            let expected_str = expected.to_string_lossy();
            if norm(&resolved) != norm(&expected_str) {
                anyhow::bail!(
                    "{label} resolved path '{}' does not match expected '{}' (reparse/redirect detected)",
                    resolved,
                    expected.display()
                );
            }
            Ok(())
        };

    // Walk every ancestor directory by opening handles directly (no-reparse), verifying
    // directory attributes, canonical final path, owner SID, and DACL.
    let mut anc = path.parent();
    let mut depth = 0usize;
    while let Some(dir) = anc {
        if dir.as_os_str().is_empty() {
            break;
        }
        let wide = to_wide(dir);
        let dir_handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                core::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                core::ptr::null_mut(),
            )
        };
        if dir_handle.is_null() || dir_handle == (-1isize) as *mut core::ffi::c_void {
            return Err(std::io::Error::last_os_error().into());
        }
        let _dir_file = unsafe { std::fs::File::from_raw_handle(dir_handle) };
        let mut dir_info: ByHandleFileInfo = unsafe { core::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(dir_handle, &mut dir_info) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (dir_info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            anyhow::bail!("policy ancestor '{}' is a reparse point / symlink", dir.display());
        }
        if (dir_info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            anyhow::bail!("policy ancestor '{}' is not a directory", dir.display());
        }
        let label = format!("policy ancestor '{}'", dir.display());
        verify_final_path(dir_handle, dir, &label)?;
        // Enforce strict write-mask on the immediate policy parent directory; on higher shared
        // OS directories (e.g. C:\ProgramData, C:\), enforce owner SID + no non-admin delete/ACL takeover.
        let mask = if depth == 0 {
            UNTRUSTED_WRITE_MASK
        } else {
            ANCESTOR_ROOT_UNTRUSTED_MASK
        };
        verify_handle_owner_and_dacl(dir_handle, &label, mask, depth > 0)?;
        depth += 1;
        anc = dir.parent();
    }

    // Open without following reparse points and immediately wrap in File for RAII close.
    let wide = to_wide(path);
    let raw_handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            core::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            core::ptr::null_mut(),
        )
    };
    if raw_handle.is_null() || raw_handle == (-1isize) as *mut core::ffi::c_void {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { std::fs::File::from_raw_handle(raw_handle) };

    let mut info: ByHandleFileInfo = unsafe { core::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(raw_handle, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if (info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        anyhow::bail!("policy file is a reparse point / symlink");
    }
    if (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        anyhow::bail!("policy path is a directory, not a regular file");
    }
    let file_size = (u64::from(info.file_size_high) << 32) | u64::from(info.file_size_low);
    if file_size > MAX_POLICY_FILE_BYTES {
        anyhow::bail!("policy file exceeds max size ({file_size} > {MAX_POLICY_FILE_BYTES})");
    }
    verify_final_path(raw_handle, path, "policy file")?;
    verify_handle_owner_and_dacl(raw_handle, "policy file", UNTRUSTED_WRITE_MASK, false)?;

    let mut content = String::new();
    file.take(MAX_POLICY_FILE_BYTES + 1).read_to_string(&mut content)?;
    if content.len() as u64 > MAX_POLICY_FILE_BYTES {
        anyhow::bail!("policy file content exceeds max size ({MAX_POLICY_FILE_BYTES})");
    }
    Ok(content)
}

/// Parse an IT-managed USB VID allowlist string (`"*"` / `"all"` -> [`VidPolicy::AllowAll`];
/// empty -> fail-closed [`VidPolicy::AllowList`] with 0 entries; otherwise comma/semicolon/whitespace
/// separated 16-bit hex VIDs with optional `0x` prefix).
pub fn parse_vid_allowlist(raw: &str) -> anyhow::Result<VidPolicy> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("*") || trimmed.eq_ignore_ascii_case("all") {
        return Ok(VidPolicy::AllowAll);
    }
    let mut vids = Vec::new();
    for tok in trimmed.split(|c: char| c == ',' || c == ';' || c.is_ascii_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        let hex = tok
            .strip_prefix("0x")
            .or_else(|| tok.strip_prefix("0X"))
            .unwrap_or(tok);
        if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            anyhow::bail!("invalid USB VID token '{tok}' in vid_allowlist");
        }
        let vid = u16::from_str_radix(hex, 16)?;
        vids.push(vid);
    }
    vids.sort_unstable();
    vids.dedup();
    Ok(VidPolicy::AllowList(vids))
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RawVidAllowlist {
    Str(String),
    List(Vec<String>),
    Nums(Vec<u16>),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkplacePolicyToml {
    preset: Option<String>,
    allow_script_macros: Option<bool>,
    allow_hardware_writes: Option<bool>,
    allow_lighting: Option<bool>,
    require_signed_bundles: Option<bool>,
    vid_allowlist: Option<RawVidAllowlist>,
}

/// Parse an IT-managed `policy.toml` document with `#[serde(deny_unknown_fields)]` so typos fail
/// closed instead of silently leaving a policy capability enabled.
pub fn parse_workplace_policy_toml(toml_src: &str) -> anyhow::Result<WorkplacePolicy> {
    let raw: RawWorkplacePolicyToml = toml::from_str(toml_src)?;
    let mut policy = match raw.preset.as_deref() {
        Some("enterprise_restricted") => WorkplacePolicy::enterprise_restricted(),
        Some("default") | None => WorkplacePolicy::default(),
        Some(other) => anyhow::bail!("unknown workplace policy preset '{other}'"),
    };
    if let Some(v) = raw.allow_script_macros {
        policy.allow_script_macros = v;
    }
    if let Some(v) = raw.allow_hardware_writes {
        policy.allow_hardware_writes = v;
    }
    if let Some(v) = raw.allow_lighting {
        policy.allow_lighting = v;
    }
    if let Some(v) = raw.require_signed_bundles {
        policy.require_signed_bundles = v;
    }
    if let Some(vl) = raw.vid_allowlist {
        policy.vid_policy = match vl {
            RawVidAllowlist::Str(s) => parse_vid_allowlist(&s)?,
            RawVidAllowlist::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in &items {
                    let trimmed = item.trim();
                    anyhow::ensure!(
                        !trimmed.is_empty()
                            && !trimmed.contains(|c: char| c == ',' || c == ';' || c.is_whitespace()),
                        "invalid VID allowlist element '{item}'"
                    );
                    match parse_vid_allowlist(trimmed)? {
                        VidPolicy::AllowList(vids) => out.extend(vids),
                        VidPolicy::AllowAll => {
                            anyhow::bail!(
                                "wildcard '{item}' cannot appear inside a VID allowlist array; use vid_allowlist = \"*\""
                            );
                        }
                    }
                }
                out.sort_unstable();
                out.dedup();
                VidPolicy::AllowList(out)
            }
            RawVidAllowlist::Nums(mut vids) => {
                vids.sort_unstable();
                vids.dedup();
                VidPolicy::AllowList(vids)
            }
        };
    }
    Ok(policy)
}

/// Read managed IT policy overrides from `HKLM\SOFTWARE\Policies\WofloLabs\Neuron` on Windows
/// using `KEY_READ | KEY_WOW64_64KEY` and an RAII `RegCloseKey` guard. Returns `None` when the key
/// does not exist or contains no recognized policy values (so an empty key never shadows `%ProgramData%`).
#[cfg(target_os = "windows")]
pub fn read_windows_hklm_workplace_policy() -> anyhow::Result<Option<WorkplacePolicy>> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
        KEY_WOW64_64KEY, REG_DWORD, REG_MULTI_SZ, REG_SZ,
    };

    struct OwnedRegKey(HKEY);
    impl Drop for OwnedRegKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: handle opened by RegOpenKeyExW and closed exactly once.
                unsafe { RegCloseKey(self.0) };
            }
        }
    }

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(core::iter::once(0)).collect() };
    let subkey = to_wide(r"SOFTWARE\Policies\WofloLabs\Neuron");
    let mut hkey: HKEY = core::ptr::null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut hkey,
        )
    };
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_MORE_DATA: u32 = 234;
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS || hkey.is_null() {
        anyhow::bail!("HKLM workplace policy key could not be opened (rc={rc})");
    }
    let _guard = OwnedRegKey(hkey);

    let read_dword = |name: &str| -> anyhow::Result<Option<u32>> {
        let wname = to_wide(name);
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut len: u32 = 4;
        let r = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                core::ptr::null(),
                &mut ty,
                (&raw mut val).cast::<u8>(),
                &mut len,
            )
        };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if r != ERROR_SUCCESS {
            anyhow::bail!("HKLM policy value '{name}' could not be read (rc={r})");
        }
        if ty != REG_DWORD || len != 4 {
            anyhow::bail!("HKLM policy value '{name}' must be REG_DWORD (ty={ty}, len={len})");
        }
        Ok(Some(val))
    };

    let read_str = |name: &str| -> anyhow::Result<Option<String>> {
        let wname = to_wide(name);
        let mut ty: u32 = 0;
        let mut bytes: u32 = 0;
        let r0 = unsafe {
            RegQueryValueExW(
                hkey,
                wname.as_ptr(),
                core::ptr::null(),
                &mut ty,
                core::ptr::null_mut(),
                &mut bytes,
            )
        };
        if r0 == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if r0 != ERROR_SUCCESS {
            anyhow::bail!("HKLM policy value '{name}' could not be queried (rc={r0})");
        }
        if ty != REG_SZ && ty != REG_MULTI_SZ {
            anyhow::bail!("HKLM policy value '{name}' must be REG_SZ/REG_MULTI_SZ (ty={ty})");
        }
        if u64::from(bytes) > MAX_POLICY_FILE_BYTES {
            anyhow::bail!("HKLM policy value '{name}' exceeds max size ({bytes} > {MAX_POLICY_FILE_BYTES})");
        }
        let mut req_bytes = bytes;
        let mut buf: Vec<u16> = Vec::new();
        let mut len: u32 = 0;
        let mut ok = false;
        for _ in 0..2 {
            if u64::from(req_bytes) > MAX_POLICY_FILE_BYTES {
                anyhow::bail!("HKLM policy value '{name}' exceeds max size");
            }
            let units = (req_bytes as usize).div_ceil(2);
            buf.resize(units, 0);
            len = (buf.len() * 2) as u32;
            let r1 = unsafe {
                RegQueryValueExW(
                    hkey,
                    wname.as_ptr(),
                    core::ptr::null(),
                    &mut ty,
                    buf.as_mut_ptr().cast::<u8>(),
                    &mut len,
                )
            };
            if r1 == ERROR_SUCCESS {
                ok = true;
                break;
            }
            if r1 == ERROR_MORE_DATA {
                req_bytes = len;
                continue;
            }
            anyhow::bail!("HKLM policy value '{name}' read failed (rc={r1})");
        }
        if !ok || !len.is_multiple_of(2) {
            anyhow::bail!("HKLM policy value '{name}' returned invalid UTF-16 byte length ({len})");
        }
        let valid_units = (len as usize) / 2;
        let slice = &buf[..valid_units.min(buf.len())];
        if ty == REG_MULTI_SZ {
            let parts: Vec<String> = slice
                .split(|&c| c == 0)
                .filter(|seg| !seg.is_empty())
                .map(String::from_utf16_lossy)
                .collect();
            Ok(Some(parts.join(",")))
        } else {
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            Ok(Some(String::from_utf16_lossy(&slice[..end])))
        }
    };

    let mut any_set = false;
    let mut policy = match read_str("preset")?.as_deref() {
        None => WorkplacePolicy::default(),
        Some("default") => {
            any_set = true;
            WorkplacePolicy::default()
        }
        Some("enterprise_restricted") => {
            any_set = true;
            WorkplacePolicy::enterprise_restricted()
        }
        Some(other) => anyhow::bail!("unknown HKLM workplace policy preset '{other}'"),
    };
    if let Some(v) = read_dword("allow_script_macros")? {
        policy.allow_script_macros = v != 0;
        any_set = true;
    }
    if let Some(v) = read_dword("allow_hardware_writes")? {
        policy.allow_hardware_writes = v != 0;
        any_set = true;
    }
    if let Some(v) = read_dword("allow_lighting")? {
        policy.allow_lighting = v != 0;
        any_set = true;
    }
    if let Some(v) = read_dword("require_signed_bundles")? {
        policy.require_signed_bundles = v != 0;
        any_set = true;
    }
    if let Some(raw_vids) = read_str("vid_allowlist")? {
        any_set = true;
        policy.vid_policy = parse_vid_allowlist(&raw_vids)?;
    }
    Ok(any_set.then_some(policy))
}

/// Unified cross-OS organization IT policy loader:
/// - **Windows**: `HKLM\SOFTWARE\Policies\WofloLabs\Neuron` intersected with verified `%ProgramData%\WofloLabs\Neuron\policy.toml` (stricter wins)
/// - **macOS**: verified `/Library/Application Support/WofloLabs/Neuron/policy.toml`
/// - **Linux / BSD**: verified `/etc/neuron/policy.toml`
///
/// Returns `Ok(None)` when no org policy is deployed, and fails closed (`Err`) if a deployed
/// policy file fails ACL/symlink verification or TOML validation.
#[cfg(target_os = "windows")]
fn windows_known_program_data_path() -> std::path::PathBuf {
    use std::os::windows::ffi::OsStringExt as _;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    // FOLDERID_ProgramData = {62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}
    const FOLDERID_PROGRAM_DATA: Guid = Guid {
        data1: 0x62AB_5D82,
        data2: 0xFDC1,
        data3: 0x4DC3,
        data4: [0xA9, 0xDD, 0x07, 0x0D, 0x1D, 0x49, 0x5D, 0x97],
    };

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut core::ffi::c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    let mut raw: *mut u16 = core::ptr::null_mut();
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_PROGRAM_DATA,
            0,
            core::ptr::null_mut(),
            &mut raw,
        )
    };
    if hr == 0 && !raw.is_null() {
        let mut len = 0usize;
        while len < 32_768 && unsafe { *raw.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { core::slice::from_raw_parts(raw, len) };
        let os = std::ffi::OsString::from_wide(slice);
        unsafe { CoTaskMemFree(raw.cast()) };
        let p = std::path::PathBuf::from(os);
        if p.is_absolute() {
            return p.join("WofloLabs").join("Neuron").join("policy.toml");
        }
    }
    std::path::PathBuf::from(WINDOWS_ORG_POLICY_PATH)
}

fn is_io_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Load and lock the system-deployed organization IT workplace policy if present.
/// Returns `Ok(true)` if an org policy was loaded and locked, `Ok(false)` if no org policy
/// file/registry key is deployed, and `Err` (fail-closed) if a deployed policy fails ACL or
/// TOML/registry validation.
pub fn init_org_workplace_policy_from_system() -> anyhow::Result<bool> {
    if let Some(policy) = load_org_workplace_policy()? {
        set_organization_workplace_policy(policy);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Validate a target LAN/local `SocketAddr` before transmitting network frames or credentials.
///
/// Rejects port `0`, unspecified (`0.0.0.0`/`::`), multicast, broadcast (`255.255.255.255`),
/// cloud-metadata endpoints (`169.254.0.0/16`, `fd00:ec2::254`), unscoped IPv6 link-local
/// (`fe80::/10` with `scope_id == 0`), and public Internet routable addresses. Permits loopback,
/// RFC 1918 private IPv4, IPv6 ULA (`fc00::/7` excluding AWS IMDS), and scoped IPv6 link-local.
pub fn validate_lan_socket_addr(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    anyhow::ensure!(addr.port() != 0, "LAN target port must be non-zero");
    let check_v4 = |v4: std::net::Ipv4Addr| -> anyhow::Result<()> {
        anyhow::ensure!(!v4.is_unspecified(), "LAN target IP must not be unspecified ({v4})");
        anyhow::ensure!(!v4.is_multicast(), "LAN target IP must not be multicast ({v4})");
        anyhow::ensure!(!v4.is_broadcast(), "LAN target IP must not be broadcast ({v4})");
        anyhow::ensure!(
            !v4.is_link_local(),
            "LAN target IP must not target link-local metadata range 169.254.0.0/16 ({v4})"
        );
        anyhow::ensure!(
            v4.is_loopback() || v4.is_private(),
            "LAN target IP must be loopback or RFC 1918 private LAN (got public/non-LAN {v4})"
        );
        Ok(())
    };
    match addr {
        std::net::SocketAddr::V4(s4) => check_v4(*s4.ip()),
        std::net::SocketAddr::V6(s6) => {
            let v6 = *s6.ip();
            anyhow::ensure!(!v6.is_unspecified(), "LAN target IP must not be unspecified ({v6})");
            anyhow::ensure!(!v6.is_multicast(), "LAN target IP must not be multicast ({v6})");
            if let Some(v4) = v6.to_ipv4_mapped() {
                return check_v4(v4);
            }
            // Reject AWS IPv6 IMDS fd00:ec2::254.
            let segs = v6.segments();
            anyhow::ensure!(
                !(segs[0] == 0xfd00 && segs[1] == 0x0ec2 && segs[2..7] == [0, 0, 0, 0, 0] && segs[7] == 0x0254),
                "LAN target IP must not target IPv6 cloud metadata endpoint ({v6})"
            );
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            if is_link_local {
                anyhow::ensure!(
                    s6.scope_id() != 0,
                    "LAN target IPv6 link-local address must specify a non-zero interface scope_id ({v6})"
                );
                return Ok(());
            }
            anyhow::ensure!(
                v6.is_loopback() || is_ula,
                "LAN target IPv6 address must be loopback, ULA (fc00::/7), or scoped link-local (got {v6})"
            );
            Ok(())
        }
    }
}

/// Resolve `host:port` once and verify every returned IP against [`validate_lan_socket_addr`],
/// returning a pinned `SocketAddr` to prevent DNS rebinding onto non-LAN or metadata targets.
pub fn resolve_and_validate_lan(host: &str, port: u16) -> anyhow::Result<std::net::SocketAddr> {
    use std::net::ToSocketAddrs as _;
    anyhow::ensure!(!host.trim().is_empty(), "LAN target hostname must not be empty");
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("failed to resolve LAN host '{host}:{port}': {e}"))?
        .collect();
    anyhow::ensure!(!addrs.is_empty(), "LAN host '{host}:{port}' resolved to no addresses");
    for addr in &addrs {
        validate_lan_socket_addr(*addr)?;
    }
    Ok(addrs[0])
}

pub fn load_org_workplace_policy() -> anyhow::Result<Option<WorkplacePolicy>> {
    #[cfg(target_os = "windows")]
    {
        let hklm = read_windows_hklm_workplace_policy()?;
        let path = windows_known_program_data_path();
        let file_policy = match verify_windows_policy_file_acl(&path) {
            Ok(content) => Some(parse_workplace_policy_toml(&content)?),
            Err(e) if is_io_not_found(&e) => None,
            Err(e) => return Err(e),
        };
        Ok(match (hklm, file_policy) {
            (Some(a), Some(b)) => Some(a.intersect(&b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        })
    }
    #[cfg(unix)]
    {
        let path = std::path::Path::new(default_org_policy_path());
        match verify_unix_policy_file_acl(path) {
            Ok(content) => Ok(Some(parse_workplace_policy_toml(&content)?)),
            Err(e) if is_io_not_found(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presenting_to_200_protects_room_beacon_while_alerting_desk_privately() {
        let plan = arbitrate_workplace(
            WorkplaceSignals {
                mic: MicMuteState::Muted,
                presence: PresenceState::Presenting,
                agent: AgentSignal::InputRequired,
                ..Default::default()
            },
            ArbitrationRules::default(),
        );
        assert_eq!(plan.mic_led, MicLedDirective::AssertMuted);
        assert_eq!(plan.room_busylight.label, "mic-muted");
        assert_eq!(plan.room_reason, "protected-in-call");
        assert_eq!(plan.desk_surface.label, "input-required");
        assert!(plan.desk_surface.pulse);
    }

    #[test]
    fn policy_intersection_never_weakens_org_restrictions() {
        let mut org = WorkplacePolicy::enterprise_restricted();
        org.vid_policy = VidPolicy::AllowList(vec![0x046D, 0x27BB]);

        let user = WorkplacePolicy::default(); // permissive user attempts to allow everything
        let eff = org.intersect(&user);
        assert!(!eff.allow_script_macros);
        assert!(!eff.allow_hardware_writes);
        assert!(eff.require_signed_bundles);
        assert!(eff.permits_vid(0x046D));
        assert!(!eff.permits_vid(0x1532));

        // User CAN further restrict lighting off
        let quiet_user = WorkplacePolicy { allow_lighting: false, ..Default::default() };
        let eff2 = org.intersect(&quiet_user);
        assert!(!eff2.allow_lighting);
    }

    #[test]
    fn stale_signals_expire_and_accessibility_prefs_remove_strobe() {
        let raw = WorkplaceSignals {
            mic: MicMuteState::Muted,
            speaking_while_muted: true,
            presence: PresenceState::Presenting,
            agent: AgentSignal::InputRequired,
            power_alert: Some(PowerAlert::OnBattery),
            ..Default::default()
        };
        let ts = SignalTimestampsMs { mic_ms: 0, presence_ms: 50_000, agent_ms: 50_000, power_ms: 0 };
        let fresh = expire_stale_signals(raw, ts, 60_000, SignalFreshnessPolicy::default());
        assert_eq!(fresh.mic, MicMuteState::Unknown);
        assert!(!fresh.speaking_while_muted);
        assert_eq!(fresh.power_alert, None);

        let plan = arbitrate_workplace(fresh, ArbitrationRules::default());
        assert_eq!(plan.mic_led, MicLedDirective::ClearStaleUnknown);
        assert!(!plan.mic_led.hardware_led_state());

        let acc = apply_accessibility(
            plan,
            AccessibilityPrefs { reduced_motion: true, max_brightness_pct: 50, colorblind_safe: true },
        );
        assert!(!acc.desk_surface.pulse);
        assert_eq!(acc.room_busylight.r, 107); // 213 * 50% rounded
    }

    #[test]
    fn layered_policy_prevents_user_expansion_but_allows_it_relaxation() {
        let mut org = WorkplacePolicy::enterprise_restricted();
        org.allow_lighting = false;
        org.vid_policy = VidPolicy::AllowList(vec![0x046D]);
        let mut layered = LayeredWorkplacePolicy {
            organization: org.clone(),
            user: WorkplacePolicy::default(), // user tries to allow everything
            session: WorkplacePolicy::default(),
        };
        let eff = layered.effective();
        assert!(!eff.allow_lighting, "user layer must never expand org lighting ban");
        assert!(eff.permits_vid(0x046D));
        assert!(!eff.permits_vid(0x1532));

        // User further restricts session; effective is tighter.
        layered.session.allow_hardware_writes = false;
        assert!(!layered.effective().allow_hardware_writes);

        // IT legitimately relaxes lighting without restart; session restriction still holds.
        org.allow_lighting = true;
        layered.organization = org;
        assert!(layered.effective().allow_lighting);
        assert!(!layered.effective().allow_hardware_writes);
    }

    #[test]
    fn org_policy_toml_and_vid_allowlist_parsers_fail_closed_on_typos() {
        assert_eq!(parse_vid_allowlist("*").unwrap(), VidPolicy::AllowAll);
        assert_eq!(parse_vid_allowlist("").unwrap(), VidPolicy::AllowList(vec![]));
        assert_eq!(
            parse_vid_allowlist("0x1532, 046d; 0x1532").unwrap(),
            VidPolicy::AllowList(vec![0x046D, 0x1532])
        );
        assert!(parse_vid_allowlist("0xZZZZ").is_err());
        assert!(parse_vid_allowlist("0x10000").is_err());

        let pol = parse_workplace_policy_toml(
            r#"
            preset = "enterprise_restricted"
            allow_lighting = true
            vid_allowlist = ["0x046D", "0x1532"]
            "#,
        )
        .unwrap();
        assert!(pol.allow_lighting);
        assert!(!pol.allow_hardware_writes);
        assert_eq!(pol.vid_policy, VidPolicy::AllowList(vec![0x046D, 0x1532]));

        // Unknown key typo must fail closed.
        assert!(parse_workplace_policy_toml("allow_lightng = false").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_hklm_workplace_policy_read_never_panics() {
        let _ = read_windows_hklm_workplace_policy();
    }
}
