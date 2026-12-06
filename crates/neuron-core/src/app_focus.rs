// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Shared foreground-app edge detector.
//!
//! The app and CLI live loops both need the same shape: periodically sample the platform foreground
//! application and emit only focus-change edges. The platform lookup stays in [`crate::app`]; this
//! module owns the cadence and last-seen state so clients do not drift.

use std::time::{Duration, Instant};

pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(1200);

/// What one foreground probe actually saw — three answers, because "our own window" and
/// "no answer at all" must not be conflated into one `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusProbe {
    /// A real (non-neuron) app is focused.
    App(String),
    /// NEURON's own window is focused.
    SelfWindow,
    /// No provider answered (lock screen, dead provider).
    Absent,
}

/// One poll's verdict for the foreground app (see [`AppFocusSwitch::poll_edge`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusEdge {
    /// Still the same app (or not due for a probe).
    Unchanged,
    /// A (new) app is focused.
    Focused(String),
    /// Focus became unknown (lock screen, provider gone): the last known app is stale.
    Unknown,
}

pub struct AppFocusSwitch {
    last: Option<String>,
    last_check: Instant,
    interval: Duration,
}

impl AppFocusSwitch {
    #[must_use]
    pub fn new() -> Self {
        Self::with_interval(DEFAULT_POLL_INTERVAL)
    }

    #[must_use]
    pub fn with_interval(interval: Duration) -> Self {
        AppFocusSwitch {
            last: None,
            last_check: Instant::now(),
            interval,
        }
    }

    /// Focus edges of the foreground app. neuron's own windows are not an edge: tuning a profile in
    /// the GUI must not read as leaving the game and switch to the fallback underneath you.
    pub fn poll(&mut self) -> Option<String> {
        match self.poll_edge() {
            FocusEdge::Focused(app) => Some(app),
            FocusEdge::Unchanged | FocusEdge::Unknown => None,
        }
    }

    /// Like [`poll`](Self::poll) but reports the became-unknown edge too: focus lost to a
    /// lock screen / dead provider is an event the UI must reflect (clear the stale app,
    /// show why), not silence. `poll` alone cannot tell "no edge" from "unknown now".
    pub fn poll_edge(&mut self) -> FocusEdge {
        self.poll_edge_with(|| match crate::app::foreground_app() {
            Some(app) if crate::app::is_neuron(&app) => FocusProbe::SelfWindow,
            Some(app) => FocusProbe::App(app),
            None => FocusProbe::Absent,
        })
    }

    pub fn poll_edge_with(&mut self, mut foreground: impl FnMut() -> FocusProbe) -> FocusEdge {
        if self.last_check.elapsed() < self.interval {
            return FocusEdge::Unchanged;
        }
        self.last_check = Instant::now();
        match foreground() {
            FocusProbe::App(app) if self.last.as_deref() != Some(app.as_str()) => {
                self.last = Some(app.clone());
                FocusEdge::Focused(app)
            }
            // Same app, or neuron's own window: not an edge, and NOT "unknown" — tuning a
            // profile in the GUI must not read as leaving the game (the documented intent).
            // `last` survives a visit to our own window, so returning to the same app is
            // no edge either.
            FocusProbe::App(_) | FocusProbe::SelfWindow => FocusEdge::Unchanged,
            FocusProbe::Absent if self.last.is_some() => {
                self.last = None;
                FocusEdge::Unknown
            }
            FocusProbe::Absent => FocusEdge::Unchanged,
        }
    }

    /// Legacy probe (test callers): `None` preserves `last` (no unknown edge) — deliberately
    /// unlike [`poll_edge_with`](Self::poll_edge_with), where Absent clears it. The live
    /// dispatch path uses `poll_edge`; this remains only for the older test surface.
    pub fn poll_with(&mut self, mut foreground: impl FnMut() -> Option<String>) -> Option<String> {
        if self.last_check.elapsed() < self.interval {
            return None;
        }
        self.last_check = Instant::now();
        let app = foreground()?;
        if self.last.as_deref() == Some(app.as_str()) {
            return None;
        }
        self.last = Some(app.clone());
        Some(app)
    }

    #[cfg(test)]
    fn force_due(&mut self) {
        self.last_check = crate::timing::ago(self.interval);
    }
}

impl Default for AppFocusSwitch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_own_window_is_not_unknown_nor_an_edge() {
        let mut switch = AppFocusSwitch::with_interval(Duration::ZERO);
        assert_eq!(
            switch.poll_edge_with(|| FocusProbe::App("game.exe".into())),
            FocusEdge::Focused("game.exe".into())
        );
        // Tuning a profile in neuron's own GUI: not an edge, and the game stays "last".
        switch.force_due();
        assert_eq!(switch.poll_edge_with(|| FocusProbe::SelfWindow), FocusEdge::Unchanged);
        switch.force_due();
        assert_eq!(
            switch.poll_edge_with(|| FocusProbe::App("game.exe".into())),
            FocusEdge::Unchanged,
            "returning to the same app after our own window is no edge"
        );
        // Genuine absence IS unknown, exactly once.
        switch.force_due();
        assert_eq!(switch.poll_edge_with(|| FocusProbe::Absent), FocusEdge::Unknown);
        switch.force_due();
        assert_eq!(switch.poll_edge_with(|| FocusProbe::Absent), FocusEdge::Unchanged);
    }

    #[test]
    fn emits_only_focus_change_edges() {
        let mut switch = AppFocusSwitch::with_interval(Duration::ZERO);
        assert_eq!(
            switch.poll_with(|| Some("a.exe".into())),
            Some("a.exe".into())
        );
        assert_eq!(switch.poll_with(|| Some("a.exe".into())), None);
        assert_eq!(
            switch.poll_with(|| Some("b.exe".into())),
            Some("b.exe".into())
        );
    }

    #[test]
    fn cadence_suppresses_early_samples() {
        let mut switch = AppFocusSwitch::with_interval(Duration::from_mins(1));
        assert_eq!(switch.poll_with(|| Some("a.exe".into())), None);
        switch.force_due();
        assert_eq!(
            switch.poll_with(|| Some("a.exe".into())),
            Some("a.exe".into())
        );
    }
}
