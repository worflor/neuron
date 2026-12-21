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
    if now_ms.saturating_sub(ts.mic_ms) > ttl.mic_ttl_ms {
        signals.mic = MicMuteState::Unknown;
        signals.speaking_while_muted = false;
    }
    if now_ms.saturating_sub(ts.presence_ms) > ttl.presence_ttl_ms {
        signals.presence = PresenceState::Unknown;
        signals.meeting_ending_soon = false;
        signals.hand_raised = false;
    }
    if now_ms.saturating_sub(ts.agent_ms) > ttl.agent_ttl_ms {
        signals.agent = AgentSignal::Idle;
    }
    if now_ms.saturating_sub(ts.power_ms) > ttl.power_ttl_ms {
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
            (Self::AllowAll, x) | (x, Self::AllowAll) => x.clone(),
            (Self::AllowList(a), Self::AllowList(b)) => {
                Self::AllowList(a.iter().copied().filter(|v| b.contains(v)).collect())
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

fn policy_lock() -> &'static std::sync::RwLock<CachedLayeredPolicy> {
    LAYERED_POLICY.get_or_init(|| std::sync::RwLock::new(CachedLayeredPolicy::default()))
}

/// Zero-allocation handle to the precomputed effective [`WorkplacePolicy`] (`org ∩ user ∩ session`).
/// Performs only an atomic refcount increment (zero `Vec<u16>` clones or intersections on hot paths).
#[must_use]
pub fn active_workplace_policy_arc() -> std::sync::Arc<WorkplacePolicy> {
    std::sync::Arc::clone(
        &policy_lock()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .effective,
    )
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
}

/// Update the user policy layer. Can never expand permissions beyond `organization`.
pub fn set_user_workplace_policy(policy: WorkplacePolicy) {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    guard.layers.user = policy;
    guard.effective = std::sync::Arc::new(guard.layers.effective());
}

/// Update the ephemeral session policy layer. Can never expand permissions beyond
/// `organization ∩ user`.
pub fn set_session_workplace_policy(policy: WorkplacePolicy) {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    guard.layers.session = policy;
    guard.effective = std::sync::Arc::new(guard.layers.effective());
}

/// Convenience setter for untrusted/user-layer updates; routes to [`set_user_workplace_policy`]
/// so calling this with `WorkplacePolicy::default()` can NEVER weaken an installed IT
/// `organization` policy.
pub fn set_active_workplace_policy(policy: WorkplacePolicy) {
    set_user_workplace_policy(policy);
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn reset_workplace_policy_for_tests() {
    let mut guard = policy_lock().write().unwrap_or_else(|e| e.into_inner());
    *guard = CachedLayeredPolicy::default();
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
    let check_dir_fd = |fd: i32, depth: usize, name: &str| -> anyhow::Result<()> {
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
        let allow_admin_group_write = depth == 2 && name == "Application Support" && st.st_gid == 80;
        #[cfg(not(target_os = "macos"))]
        let allow_admin_group_write = {
            let _ = (depth, name);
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
            c"/".as_ptr().cast(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
    check_dir_fd(std::os::fd::AsRawFd::as_raw_fd(&dir_fd), 0, "/")?;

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
        check_dir_fd(std::os::fd::AsRawFd::as_raw_fd(&dir_fd), idx + 1, &seg_str)?;
    }

    let file_raw = unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&dir_fd),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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

/// Parse an IT-supplied comma/whitespace-separated hex USB VID allowlist (`"0x046D, 1532"`).
/// Empty input fails closed as `VidPolicy::AllowList(Vec::new())` (deny-all).
pub fn parse_vid_allowlist(raw: &str) -> anyhow::Result<VidPolicy> {
    let mut out = Vec::new();
    for tok in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        let hex = tok
            .strip_prefix("0x")
            .or_else(|| tok.strip_prefix("0X"))
            .unwrap_or(tok);
        let vid = u16::from_str_radix(hex, 16)
            .map_err(|_| anyhow::anyhow!("invalid USB VID token in workplace policy: '{tok}'"))?;
        if !out.contains(&vid) {
            out.push(vid);
        }
    }
    Ok(VidPolicy::AllowList(out))
}

/// Read managed IT organization policy from `HKLM\SOFTWARE\Policies\WofloLabs\Neuron` (read-only).
/// Returns `Ok(None)` when no managed policy key exists, `Ok(Some(policy))` when valid values are
/// present, and `Err` if a present value is malformed (never silently weakens policy).
#[cfg(windows)]
pub fn read_windows_hklm_workplace_policy() -> anyhow::Result<Option<WorkplacePolicy>> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    };
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_MORE_DATA: u32 = 234;
    const SUBKEY: &str = "SOFTWARE\\Policies\\WofloLabs\\Neuron";

    let key: Vec<u16> = SUBKEY.encode_utf16().chain([0]).collect();

    let read_dword = |name: &str| -> anyhow::Result<Option<bool>> {
        let val: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: UTF-16 names are NUL-terminated and live for the call; `data` matches `size`.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &raw mut size,
            )
        };
        match status {
            0 => Ok(Some(data != 0)),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
            other => anyhow::bail!("HKLM policy value '{name}' failed with Win32 error {other}"),
        }
    };

    let read_string = |name: &str| -> anyhow::Result<Option<String>> {
        let val: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let mut size: u32 = 0;
        // SAFETY: Query required byte length for `REG_SZ` value under HKLM policy subkey.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        match status {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
            0 | ERROR_MORE_DATA => {}
            other => anyhow::bail!("HKLM policy value '{name}' failed with Win32 error {other}"),
        }
        if size == 0 || size > MAX_POLICY_FILE_BYTES as u32 {
            anyhow::bail!("HKLM policy value '{name}' has invalid size {size}");
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut actual = (buf.len() * 2) as u32;
        // SAFETY: `buf` is properly aligned UTF-16 storage of `actual` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &raw mut actual,
            )
        };
        if status != 0 {
            anyhow::bail!("HKLM policy value '{name}' read failed with Win32 error {status}");
        }
        let units = (actual as usize) / 2;
        let slice = &buf[..units.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Ok(Some(String::from_utf16_lossy(&slice[..end])))
    };

    let mut found = false;
    let mut policy = WorkplacePolicy::default();
    for (name, field) in [
        ("AllowScriptMacros", &mut policy.allow_script_macros),
        ("AllowHardwareWrites", &mut policy.allow_hardware_writes),
        ("AllowLighting", &mut policy.allow_lighting),
        ("RequireSignedBundles", &mut policy.require_signed_bundles),
    ] {
        if let Some(v) = read_dword(name)? {
            *field = v;
            found = true;
        }
    }
    if let Some(raw_vids) = read_string("AllowedVids")? {
        policy.vid_policy = parse_vid_allowlist(&raw_vids)?;
        found = true;
    }
    Ok(found.then_some(policy))
}

/// Backwards-compatible alias for [`verify_unix_policy_file_acl`] on Linux.
#[cfg(target_os = "linux")]
pub use verify_unix_policy_file_acl as verify_linux_policy_file_acl;

/// Verify Windows IT policy file owner SID and reparse-point safety
/// (`%ProgramData%\WofloLabs\Neuron\policy.toml`):
/// rejects relative paths, symlinks/NTFS junctions (`FILE_ATTRIBUTE_REPARSE_POINT`) on any
/// ancestor or the file itself, requires owner SID to be `SYSTEM` or `Administrators`, and
/// bounds reads to [`MAX_POLICY_FILE_BYTES`]. Does not currently inspect DACL write ACEs.
#[cfg(target_os = "windows")]
pub fn verify_windows_policy_file_acl(path: &std::path::Path) -> anyhow::Result<String> {
    use std::io::Read as _;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::FromRawHandle as _;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x1;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const SE_FILE_OBJECT: u32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 1;
    const WIN_LOCAL_SYSTEM_SID: i32 = 22;
    const WIN_BUILTIN_ADMINISTRATORS_SID: i32 = 26;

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
    const _: () = {
        assert!(core::mem::size_of::<ByHandleFileInfo>() == 52);
        assert!(core::mem::align_of::<ByHandleFileInfo>() == 4);
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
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
        fn IsWellKnownSid(p_sid: *mut core::ffi::c_void, well_known_sid_type: i32) -> i32;
    }

    if !path.is_absolute() {
        anyhow::bail!("policy path must be absolute");
    }
    let to_wide = |p: &std::path::Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(core::iter::once(0)).collect()
    };

    // Walk every ancestor directory and reject NTFS junctions / symlinks.
    let mut anc = path.parent();
    while let Some(dir) = anc {
        if dir.as_os_str().is_empty() {
            break;
        }
        let wide = to_wide(dir);
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(std::io::Error::last_os_error().into());
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            anyhow::bail!("policy ancestor '{}' is a reparse point / symlink", dir.display());
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            anyhow::bail!("policy ancestor '{}' is not a directory", dir.display());
        }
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
            FILE_FLAG_OPEN_REPARSE_POINT,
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

    // Verify owner SID is SYSTEM or Built-in Administrators.
    let mut owner_sid: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut sd: *mut core::ffi::c_void = core::ptr::null_mut();
    let sec_err = unsafe {
        GetSecurityInfo(
            raw_handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            &mut sd,
        )
    };
    if sec_err != 0 || owner_sid.is_null() {
        if !sd.is_null() {
            unsafe { LocalFree(sd) };
        }
        anyhow::bail!("failed to query Windows security info for policy file (error {sec_err})");
    }
    let is_system = unsafe { IsWellKnownSid(owner_sid, WIN_LOCAL_SYSTEM_SID) } != 0;
    let is_admin = unsafe { IsWellKnownSid(owner_sid, WIN_BUILTIN_ADMINISTRATORS_SID) } != 0;
    if !sd.is_null() {
        unsafe { LocalFree(sd) };
    }
    if !is_system && !is_admin {
        anyhow::bail!("policy file owner SID is neither SYSTEM nor Administrators");
    }

    let mut content = String::new();
    file.take(MAX_POLICY_FILE_BYTES + 1).read_to_string(&mut content)?;
    if content.len() as u64 > MAX_POLICY_FILE_BYTES {
        anyhow::bail!("policy file content exceeds max size ({MAX_POLICY_FILE_BYTES})");
    }
    Ok(content)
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
    fn vid_allowlist_parser_fails_closed_on_empty_and_malformed_tokens() {
        assert_eq!(parse_vid_allowlist("").unwrap(), VidPolicy::AllowList(Vec::new()));
        assert_eq!(parse_vid_allowlist("  ,  ").unwrap(), VidPolicy::AllowList(Vec::new()));
        assert_eq!(
            parse_vid_allowlist("0x046D, 1532 0X046d").unwrap(),
            VidPolicy::AllowList(vec![0x046D, 0x1532])
        );
        assert!(parse_vid_allowlist("0x046D,not-hex").is_err());
        assert!(parse_vid_allowlist("0x10000").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_hklm_workplace_policy_read_never_panics() {
        let _ = read_windows_hklm_workplace_policy();
    }
}
