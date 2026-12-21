// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Nerve (`neuron.nerve.v1`) — minimal zero-content event schema stub.
//!
//! Intentionally kept as schema/types only for now. Full local IPC transport (Unix Domain Socket
//! / Windows Named Pipe), CLI hook shims (Claude Code / Gemini CLI / Codex), and two-way physical
//! approval loops (`Hold-to-Allow`, one-shot nonce invalidation, lockout switch) are reserved for
//! a dedicated pass.
//!
//! Privacy invariant: Nerve NEVER accepts or stores raw prompts, LLM responses, code diffs, file
//! contents, command strings, or chat bodies — only bounded enum state, urgency, risk class,
//! optional progress percentage, opaque `dedup_key`, and TTL.

/// Canonical schema identifier for Nerve local events.
pub const NERVE_SCHEMA_V1: &str = "neuron.nerve.v1";

/// Maximum TTL accepted for a single Nerve state event (1 hour).
pub const NERVE_MAX_TTL_MS: u64 = 3_600_000;

/// Origin category of a Nerve event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NerveSourceType {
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
pub enum NerveState {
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
pub enum NerveUrgency {
    Low,
    Normal,
    High,
    Critical,
}

/// Risk classification governing whether physical two-way confirmation requires hold-to-confirm
/// or focus-first behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NerveRiskClass {
    None,
    ReadOnly,
    FileWrite,
    ShellExec,
    Network,
    Destructive,
}

impl NerveRiskClass {
    /// True when single-tap physical approval is forbidden (requires hold-to-confirm or focus-first).
    #[must_use]
    pub const fn requires_guarded_confirm(self) -> bool {
        matches!(self, Self::ShellExec | Self::Network | Self::Destructive)
    }
}

/// Minimal, zero-content Nerve event envelope (stub for future IPC pass).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NerveEvent {
    pub source_type: NerveSourceType,
    pub source_id: String,
    pub dedup_key: String,
    pub state: NerveState,
    pub urgency: NerveUrgency,
    pub risk_class: NerveRiskClass,
    pub progress_pct: Option<u8>,
    pub ttl_ms: u64,
    pub action_nonce: Option<String>,
}

impl NerveEvent {
    /// Basic boundary validation ensuring identifiers stay bounded and TTL/progress stay valid.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.source_id.is_empty()
            && self.source_id.len() <= 64
            && self.dedup_key.len() <= 128
            && self.ttl_ms > 0
            && self.ttl_ms <= NERVE_MAX_TTL_MS
            && self.progress_pct.is_none_or(|p| p <= 100)
            && self.action_nonce.as_ref().is_none_or(|n| !n.is_empty() && n.len() <= 64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nerve_event_stub_validates_bounds_and_risk_guard() {
        let ev = NerveEvent {
            source_type: NerveSourceType::AgentCli,
            source_id: "claude-code".into(),
            dedup_key: "sha256:abc".into(),
            state: NerveState::NeedsApproval,
            urgency: NerveUrgency::High,
            risk_class: NerveRiskClass::ShellExec,
            progress_pct: None,
            ttl_ms: 30_000,
            action_nonce: Some("nonce-1".into()),
        };
        assert!(ev.is_valid());
        assert!(ev.risk_class.requires_guarded_confirm());
        assert!(!NerveRiskClass::ReadOnly.requires_guarded_confirm());
    }
}
