// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Neuron Signals (`neuron.signal.v1`) — minimal zero-content event schema stub.
//!
//! **Signals vs. Cues**: A *Signal* tells Neuron what is happening elsewhere (state, origin,
//! urgency, risk, progress, TTL). A *Cue* is the user's configured environmental response
//! (backed internally by Neuron's `Trigger -> Action` spine).
//!
//! Intentionally kept as schema/types only for now. Full local IPC transport (Unix Domain Socket
//! / Windows Named Pipe), CLI hook shims (Claude Code / Gemini CLI / Codex), and two-way physical
//! approval loops (`Hold-to-Allow`, one-shot nonce invalidation, lockout switch) are reserved for
//! a dedicated pass.
//!
//! Privacy invariant: Signals NEVER accept or store raw prompts, LLM responses, code diffs, file
//! contents, command strings, or chat bodies — only bounded enum state, urgency, risk class,
//! optional progress percentage, opaque `dedup_key`, and TTL.

/// Canonical schema identifier for Neuron local signal events.
pub const SIGNAL_SCHEMA_V1: &str = "neuron.signal.v1";

/// Maximum TTL accepted for a single signal state event (1 hour).
pub const SIGNAL_MAX_TTL_MS: u64 = 3_600_000;

/// Origin category of a signal event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalSourceType {
    AgentCli,
    Ide,
    Terminal,
    Ci,
    Observability,
    Focus,
    Environment,
}

/// Canonical 7-state finite state machine shared across all physical representations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalState {
    Idle,
    Working,
    Progress,
    WaitingInput,
    NeedsApproval,
    Error,
    Done,
}

/// Alert salience / deep-focus routing tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SignalUrgency {
    Low,
    Normal,
    High,
    Critical,
}

/// Risk classification governing whether physical two-way confirmation requires hold-to-confirm
/// or focus-first behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SignalRiskClass {
    None,
    ReadOnly,
    FileWrite,
    ShellExec,
    Network,
    Destructive,
}

impl SignalRiskClass {
    /// True when single-tap physical approval is forbidden (requires hold-to-confirm or focus-first).
    #[must_use]
    pub const fn requires_guarded_confirm(self) -> bool {
        matches!(self, Self::ShellExec | Self::Network | Self::Destructive)
    }
}

/// Minimal, zero-content signal event envelope (stub for future IPC pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalEvent {
    pub source_type: SignalSourceType,
    pub source_id: String,
    pub dedup_key: String,
    pub state: SignalState,
    pub urgency: SignalUrgency,
    pub risk_class: SignalRiskClass,
    pub progress_pct: Option<u8>,
    pub ttl_ms: u64,
    pub action_nonce: Option<String>,
}

impl SignalEvent {
    /// Basic boundary validation ensuring identifiers stay bounded and TTL/progress stay valid.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.source_id.is_empty()
            && self.source_id.len() <= 64
            && self.dedup_key.len() <= 128
            && self.ttl_ms > 0
            && self.ttl_ms <= SIGNAL_MAX_TTL_MS
            && self.progress_pct.is_none_or(|p| p <= 100)
            && self.action_nonce.as_ref().is_none_or(|n| !n.is_empty() && n.len() <= 64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_event_stub_validates_bounds_and_risk_guard() {
        let ev = SignalEvent {
            source_type: SignalSourceType::AgentCli,
            source_id: "claude-code".into(),
            dedup_key: "sha256:abc".into(),
            state: SignalState::NeedsApproval,
            urgency: SignalUrgency::High,
            risk_class: SignalRiskClass::ShellExec,
            progress_pct: None,
            ttl_ms: 30_000,
            action_nonce: Some("nonce-1".into()),
        };
        assert_eq!(SIGNAL_SCHEMA_V1, "neuron.signal.v1");
        assert!(ev.is_valid());
        assert!(ev.risk_class.requires_guarded_confirm());
        assert!(!SignalRiskClass::ReadOnly.requires_guarded_confirm());
    }
}
