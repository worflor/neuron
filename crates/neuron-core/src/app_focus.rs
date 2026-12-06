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
        self.poll_edge_with(|| crate::app::foreground_app().filter(|a| !crate::app::is_neuron(a)))
    }

    pub fn poll_edge_with(&mut self, mut foreground: impl FnMut() -> Option<String>) -> FocusEdge {
        if self.last_check.elapsed() < self.interval {
            return FocusEdge::Unchanged;
        }
        self.last_check = Instant::now();
        match foreground() {
            Some(app) if self.last.as_deref() != Some(app.as_str()) => {
                self.last = Some(app.clone());
                FocusEdge::Focused(app)
            }
            Some(_) => FocusEdge::Unchanged,
            None if self.last.is_some() => {
                self.last = None;
                FocusEdge::Unknown
            }
            None => FocusEdge::Unchanged,
        }
    }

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
