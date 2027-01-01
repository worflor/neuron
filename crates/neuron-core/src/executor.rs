// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Shared live dispatch execution.
//!
//! The engine owns matching (`Trigger -> Action`). This executor owns the repeatable runtime
//! algorithm around it: resolve, capture context only when needed, remember the last non-echo
//! action, run host actions, and delegate device/app/profile intents to the embedding runtime.

use crate::action::{Action, Intent};
use crate::engine::{Engine, Trigger};
use crate::macros::context::Context;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Host bridge for Undo and lighting intents invoked from macro workers only.
///
/// Direct and Turbo actions run on the live executor thread and must use [`IntentRunner::run_intent`].
pub type WorkerIntent = Arc<dyn Fn(&Intent) -> String + Send + Sync>;

pub trait IntentRunner {
    fn run_intent(&mut self, intent: &Intent) -> String;

    fn worker_callback(&self) -> Option<WorkerIntent> { None }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DispatchOutcome {
    pub trigger: String,
    pub action: String,
    pub matched: usize,
    pub turbo: Vec<TurboStart>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurboStart {
    pub trigger: Trigger,
    pub action: Action,
    pub cps: u16,
}

struct HeldTurbo {
    action: Action,
    interval: Duration,
    next: Instant,
}

#[derive(Default)]
pub struct TurboRuntime {
    held: HashMap<Trigger, HeldTurbo>,
}

impl TurboRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(&mut self, starts: Vec<TurboStart>) {
        let now = Instant::now();
        for start in starts {
            // Clamp to a sane band: `.max(1)` floors it, and a ceiling stops a fat-fingered config
            // (`cps` is a u16 — up to 65535) from asking the tick loop to fire hundreds of inputs.
            let cps = start.cps.clamp(1, 100);
            let interval = Duration::from_secs_f64(1.0 / f64::from(cps));
            self.held.insert(
                start.trigger,
                HeldTurbo {
                    action: start.action,
                    interval,
                    next: now + interval,
                },
            );
        }
    }

    pub fn release(&mut self, trigger: &Trigger) {
        self.held.remove(trigger);
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }

    /// Is ANY turbo currently held? Cheap (a length check) — the pump-cadence seam (see
    /// `neuron-app::dispatch::live_tick`) calls this every tick to decide whether it needs a short
    /// wake interval, so it must stay O(1).
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.held.is_empty()
    }

    /// The shortest repeat interval among currently-held turbos, if any are held — so the pump-
    /// cadence seam can use the turbo's OWN rate instead of a guessed constant. `None` when no
    /// turbo is held (mirrors [`is_active`](Self::is_active)).
    #[must_use]
    pub fn min_interval(&self) -> Option<Duration> {
        self.held.values().map(|t| t.interval).min()
    }

    pub fn tick(&mut self, exec: &mut DispatchExecutor, intents: &mut impl IntentRunner) {
        let now = Instant::now();
        for turbo in self.held.values_mut() {
            // Cap the catch-up burst: after a long stall (a blocked tick), don't dump the whole
            // backlog of missed intervals as one storm of inputs — fire a few, then resync the clock.
            let mut fired = 0u32;
            while now >= turbo.next {
                let _ = exec.run_repeated_action(&turbo.action, intents);
                turbo.next += turbo.interval;
                fired += 1;
                if fired >= 8 {
                    turbo.next = now + turbo.interval;
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
pub struct DispatchExecutor {
    last_action: Option<Action>,
}

impl DispatchExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn last_action(&self) -> Option<&Action> {
        self.last_action.as_ref()
    }

    pub fn last_action_desc(&self) -> Option<String> {
        self.last_action.as_ref().map(Action::describe)
    }

    pub fn clear(&mut self) {
        self.last_action = None;
    }

    pub fn fire(
        &mut self,
        engine: &Engine,
        trigger: &Trigger,
        intents: &mut impl IntentRunner,
    ) -> Option<DispatchOutcome> {
        self.fire_with_capture(engine, trigger, intents, Context::capture)
    }

    fn fire_with_capture(
        &mut self,
        engine: &Engine,
        trigger: &Trigger,
        intents: &mut impl IntentRunner,
        capture: impl FnOnce() -> Context,
    ) -> Option<DispatchOutcome> {
        let matched = {
            let _t = crate::latency::start(&crate::latency::RESOLVE);
            engine.resolve_for_dispatch(trigger)
        };
        let first = matched.first()?;
        // A leading Echo replays history. Later echoes replay an action already in this batch.
        let echo_needs_context = matches!(first.action, Action::Echo)
            && self.last_action.as_ref().is_some_and(Action::needs_context);
        let ctx = if echo_needs_context || matched.iter().any(|r| r.action.needs_context()) {
            let _t = crate::latency::start(&crate::latency::CTX_CAPTURE);
            capture()
        } else {
            Context::default()
        };
        let mut last = String::new();
        let mut turbo = Vec::new();
        let n = matched.len();
        for rule in matched {
            if let Some((cps, inner)) = rule.action.turbo() {
                turbo.push(TurboStart {
                    trigger: trigger.clone(),
                    action: inner.clone(),
                    cps,
                });
            }
            last = self.run_action(&rule.action, &ctx, intents);
        }
        Some(DispatchOutcome {
            trigger: trigger.describe(),
            action: last,
            matched: n,
            turbo,
        })
    }

    pub fn run_repeated_action(
        &mut self,
        action: &Action,
        intents: &mut impl IntentRunner,
    ) -> String {
        let ctx = if action.needs_context() {
            Context::capture()
        } else {
            Context::default()
        };
        if let Some(intent) = action.intent() {
            intents.run_intent(&intent)
        } else if let Some((_cps, inner)) = action.turbo() {
            run_live_action(inner, &ctx, intents)
        } else {
            action.run_ctx_with_worker(&ctx, intents.worker_callback().as_ref())
        }
    }

    fn run_action(
        &mut self,
        action: &Action,
        ctx: &Context,
        intents: &mut impl IntentRunner,
    ) -> String {
        if matches!(action, Action::Echo) {
            return self.echo(ctx, intents);
        }

        // The dispatch thread is BLOCKED for this whole call, so nothing else — no other key, no
        // other device edge — is serviced while it runs. That makes it the stage whose p99 is felt
        // as "the app stuttered", separately from how long the action's own effects take.
        let _t = crate::latency::start(&crate::latency::ACTION_RUN);
        self.last_action = Some(action.clone());
        if let Some(intent) = action.intent() {
            intents.run_intent(&intent)
        } else if let Some((cps, inner)) = action.turbo() {
            let r = run_live_action(inner, ctx, intents);
            format!("turbo {cps}cps (single press): {r}")
        } else {
            action.run_ctx_with_worker(ctx, intents.worker_callback().as_ref())
        }
    }

    fn echo(&mut self, ctx: &Context, intents: &mut impl IntentRunner) -> String {
        let Some(action) = self.last_action.clone() else {
            return "nothing to echo yet".into();
        };
        let result = self.run_action(&action, ctx, intents);
        format!("echo -> {result}")
    }
}

fn run_live_action(action: &Action, ctx: &Context, intents: &mut impl IntentRunner) -> String {
    if let Some(intent) = action.intent() {
        return intents.run_intent(&intent);
    }
    if let Some((_, inner)) = action.turbo() {
        return run_live_action(inner, ctx, intents);
    }
    action.run_ctx_with_worker(ctx, intents.worker_callback().as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::Action;
    use crate::engine::Rule;

    #[derive(Default)]
    struct NullIntents;

    impl IntentRunner for NullIntents {
        fn run_intent(&mut self, intent: &Intent) -> String {
            format!("intent: {intent:?}")
        }
    }

    #[derive(Default)]
    struct CountingIntents {
        count: usize,
    }

    impl IntentRunner for CountingIntents {
        fn run_intent(&mut self, _intent: &Intent) -> String {
            self.count += 1;
            format!("intent {}", self.count)
        }
    }

    struct DirectIntents {
        calls: Vec<Intent>,
    }

    impl IntentRunner for DirectIntents {
        fn run_intent(&mut self, intent: &Intent) -> String {
            self.calls.push(intent.clone());
            "direct host intent".into()
        }

        fn worker_callback(&self) -> Option<WorkerIntent> {
            Some(Arc::new(|_| panic!("a top-level Turbo must not queue to its own live thread")))
        }
    }

    #[test]
    fn top_level_turbo_host_intents_use_the_live_runner_without_worker_queueing() {
        let mut exec = DispatchExecutor::new();
        let mut intents = DirectIntents { calls: Vec::new() };
        let undo = Action::Turbo { action: Box::new(Action::Undo), cps: 5 };
        assert!(exec.run_action(&undo, &Context::default(), &mut intents).contains("direct host intent"));
        let lighting = Action::Turbo {
            action: Box::new(Action::LightingLayer { edit: crate::action::LightingLayerOp::Pop }),
            cps: 5,
        };
        assert!(exec.run_repeated_action(&lighting, &mut intents).contains("direct host intent"));
        assert_eq!(intents.calls, [Intent::Undo, Intent::LightingLayer(crate::action::LightingLayerOp::Pop)]);
    }

    #[test]
    fn echo_replays_turbo_through_the_same_executor_path() {
        let trigger = Trigger::AppFocus {
            app: "game.exe".into(),
        };
        let echo = Trigger::MicTap;
        let engine = Engine::from_rules(vec![
            Rule::new(
                trigger.clone(),
                Action::Turbo {
                    action: Box::new(Action::Noop),
                    cps: 12,
                },
            ),
            Rule::new(echo.clone(), Action::Echo),
        ]);
        let mut exec = DispatchExecutor::new();
        let mut intents = NullIntents;

        let first = exec
            .fire(&engine, &trigger, &mut intents)
            .expect("turbo fires");
        assert!(first.action.contains("turbo 12cps"));
        let echoed = exec.fire(&engine, &echo, &mut intents).expect("echo fires");
        assert!(echoed.action.contains("echo -> turbo 12cps"), "{echoed:?}");
    }

    #[test]
    fn echo_without_history_is_honest() {
        let engine = Engine::from_rules(vec![Rule::new(Trigger::MicTap, Action::Echo)]);
        let mut exec = DispatchExecutor::new();
        let mut intents = NullIntents;
        let echoed = exec
            .fire(&engine, &Trigger::MicTap, &mut intents)
            .expect("echo fires");
        assert_eq!(echoed.action, "nothing to echo yet");
    }

    #[test]
    fn echo_captures_fresh_context_for_a_window_screenshot() {
        let original = Trigger::AppFocus { app: "test".into() };
        let echo = Trigger::MicTap;
        let engine = Engine::from_rules(vec![
            Rule::new(original.clone(), Action::Screenshot {
                target: crate::screenshot::CaptureTarget::Window, path: None, clipboard: false,
            }),
            Rule::new(echo.clone(), Action::Echo),
        ]);
        let mut exec = DispatchExecutor::new();
        let mut captures = 0;
        let mut capture = || {
            captures += 1;
            Context::default()
        };
        exec.fire_with_capture(&engine, &original, &mut NullIntents, &mut capture).unwrap();
        let replay = exec.fire_with_capture(&engine, &echo, &mut NullIntents, &mut capture).unwrap();
        assert!(replay.action.starts_with("echo -> screenshot"));
        assert_eq!(captures, 2);
    }

    #[test]
    fn turbo_runtime_ticks_until_release() {
        let trigger = Trigger::MicTap;
        let mut turbo = TurboRuntime::new();
        turbo.start(vec![TurboStart {
            trigger: trigger.clone(),
            action: Action::ProfileSwitch { name: "p".into() },
            cps: 100, // within the clamped band → 10ms interval
        }]);

        let mut exec = DispatchExecutor::new();
        let mut intents = CountingIntents::default();
        std::thread::sleep(Duration::from_millis(25)); // > one interval, so a tick fires at least once
        turbo.tick(&mut exec, &mut intents);
        assert!(intents.count >= 1);

        turbo.release(&trigger);
        let before = intents.count;
        std::thread::sleep(Duration::from_millis(25));
        turbo.tick(&mut exec, &mut intents);
        assert_eq!(intents.count, before);
    }
}
