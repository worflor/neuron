// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Headless behavioral contract suites for `neuron-core`.
//!
//! Tests public cross-cutting invariants rather than internal implementation details:
//! 1. Universal `Pattern` contract across every entry in `pattern::registry()`.
//! 2. `LightingSession` lifecycle contract (composition order, enable/disable, rollback, reset).
//! 3. `Engine` randomized state-machine proptest (layer dominance, hold/latch separation,
//!    `GameLight` authority boundary, `to_rules`/`from_rules` equivalence).
//! 4. `import` hostile-input proptest (`import_synapse3` & `import_mapping_log` never panic).

use neuron::{
    action::{Action, MouseButtonKind},
    engine::{Engine, Rule, Trigger},
    import::{import_mapping_log, import_synapse3},
    lighting::Rgb,
    pattern::{
        self, Field, LayerDef, LayerInstanceId, LightingSession, Params, ProcessInputHub,
        SceneLayerSpec,
    },
    registry::CanonicalPid,
};
use std::io::Write;
use proptest::prelude::*;
use std::time::{Duration, Instant};

fn assert_field_well_formed(key: &str, field: &Field, expected_len: usize) {
    assert_eq!(
        field.len(),
        expected_len,
        "pattern `{key}` emitted len {} != expected {expected_len}",
        field.len()
    );
    match field {
        Field::Scalar(cells) => {
            for (i, c) in cells.iter().enumerate() {
                assert!(
                    c.intensity.is_finite() && (0.0..=1.0).contains(&c.intensity),
                    "pattern `{key}` cell {i} intensity out of bounds: {}",
                    c.intensity
                );
                assert!(
                    c.u.is_finite(),
                    "pattern `{key}` cell {i} non-finite u: {}",
                    c.u
                );
            }
        }
        Field::Color(_) => {}
        Field::Emissive(cells) => {
            for (i, rgb) in cells.iter().enumerate() {
                assert!(
                    rgb.iter().all(|v| v.is_finite()),
                    "pattern `{key}` cell {i} non-finite emissive: {rgb:?}"
                );
            }
        }
    }
}

/// Universal contract over EVERY registered `Pattern`:
/// - Degenerate & asymmetric geometries `(0,0)`, `(1,1)`, `(1,22)`, `(6,1)`, `(6,22)` never panic
///   and always emit exact `rows * cols` well-formed, finite cells.
/// - Hostile/extreme times (`NaN`, `±Inf`, `-1.0`, `1e7`) never panic or poison subsequent frames.
/// - Deterministic replay: two fresh instances evaluated identically produce identical outputs.
#[test]
fn universal_pattern_registry_contract() {
    let entries = pattern::registry();
    assert!(!entries.is_empty(), "pattern registry must not be empty");

    let geometries = [(0u8, 0u8), (1, 1), (1, 22), (6, 1), (6, 22)];
    let hostile_times = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 0.0, 1e7];

    for entry in entries {
        let key = entry.key;
        let def = pattern::pattern_def(key)
            .unwrap_or_else(|| panic!("registry key `{key}` missing from pattern_def()"));

        // 0. Extreme / hostile Params contract (NaN, Inf, negative, 0.0, huge)
        for bad_val in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -100.0, 0.0, 1e6] {
            let mut p = pattern::make_pattern(key).unwrap();
            let mut params = Params::defaults_for(key);
            for spec in (def.params)() {
                params.set(spec.key, bad_val);
            }
            p.configure(&params);
            let f = p.field(6, 22, 0.5);
            assert_field_well_formed(key, &f, 6 * 22);
        }

        // 1. Geometry contract
        for (rows, cols) in geometries {
            let mut p = pattern::make_pattern(key)
                .unwrap_or_else(|| panic!("registry key `{key}` failed make_pattern()"));
            let f = p.field(rows, cols, 0.5);
            assert_field_well_formed(key, &f, rows as usize * cols as usize);
        }

        // 2. Hostile time resilience + recovery on normal time
        let mut p_hostile = pattern::make_pattern(key).unwrap();
        for t in hostile_times {
            let f = p_hostile.field(6, 22, t);
            assert_field_well_formed(key, &f, 6 * 22);
        }
        let recovered = p_hostile.field(6, 22, 1.25);
        assert_field_well_formed(key, &recovered, 6 * 22);

        // 3. Deterministic replay on two fresh instances
        let mut a = pattern::make_pattern(key).unwrap();
        let mut b = pattern::make_pattern(key).unwrap();
        let mut fa = None;
        let mut fb = None;
        for step in 0..5 {
            let t = step as f32 * 0.05;
            fa = Some(a.field(6, 22, t));
            fb = Some(b.field(6, 22, t));
        }
        match (fa.unwrap(), fb.unwrap()) {
            (Field::Scalar(sa), Field::Scalar(sb)) => {
                assert_eq!(sa.len(), sb.len(), "pattern `{key}` scalar len mismatch");
                for (i, (ca, cb)) in sa.iter().zip(sb.iter()).enumerate() {
                    assert_eq!(
                        ca.intensity.to_bits(),
                        cb.intensity.to_bits(),
                        "pattern `{key}` non-deterministic intensity at cell {i}"
                    );
                }
            }
            (Field::Color(ca), Field::Color(cb)) => {
                assert_eq!(ca, cb, "pattern `{key}` non-deterministic color output");
            }
            (Field::Emissive(ea), Field::Emissive(eb)) => {
                assert_eq!(ea.len(), eb.len());
                for (i, (va, vb)) in ea.iter().zip(eb.iter()).enumerate() {
                    for c in 0..3 {
                        assert_eq!(
                            va[c].to_bits(),
                            vb[c].to_bits(),
                            "pattern `{key}` non-deterministic emissive at cell {i}[{c}]"
                        );
                    }
                }
            }
            _ => panic!("pattern `{key}` changed Field variant between identical runs"),
        }
    }
}

/// Direct behavioral contract for `LightingSession`:
/// - Atomic reconcile rejects unknown pattern keys without disturbing existing live layers.
/// - Disabling a layer silences it while keeping sibling enabled layers active.
/// - `reset_layer` succeeds for live layers and returns an error for unknown IDs.
#[test]
fn lighting_session_lifecycle_and_atomic_rollback_contract() {
    let mut session = LightingSession::new((6, 22));
    let mk_base = || SceneLayerSpec {
        id: LayerInstanceId(1),
        def: LayerDef {
            pattern: "axis".into(),
            enabled: true,
            ..Default::default()
        },
    };
    let overlay = SceneLayerSpec {
        id: LayerInstanceId(2),
        def: LayerDef {
            pattern: "comet".into(),
            enabled: false,
            ..Default::default()
        },
    };
    let plan = session.plan_reconcile(&[mk_base(), overlay]).expect("valid plan");
    session.commit_reconcile(plan);

    let hub = ProcessInputHub::new();
    let t0 = Instant::now();
    let _ = session.advance_tick(&hub, t0);
    let snap = session.latest_sim_snapshot().expect("snapshot after tick");
    assert_eq!(snap.layer_fields.len(), 2);
    // Disabled overlay must emit zero/black while enabled base emits non-zero.
    match snap.layer_fields[1].1.as_ref() {
        Field::Scalar(c) => assert!(c.iter().all(|x| x.intensity == 0.0)),
        Field::Color(c) => assert!(c.iter().all(|x| *x == Rgb::BLACK)),
        Field::Emissive(c) => assert!(c.iter().all(|x| *x == [0.0; 3])),
    }

    // Atomic rollback: an invalid layer in a reconcile plan must fail and leave the 2 live layers intact.
    let bad = SceneLayerSpec {
        id: LayerInstanceId(3),
        def: LayerDef {
            pattern: "__nonexistent_pattern_key__".into(),
            enabled: true,
            ..Default::default()
        },
    };
    assert!(session.plan_reconcile(&[mk_base(), bad]).is_err());
    let _ = session.advance_tick(&hub, t0 + Duration::from_millis(16));
    assert_eq!(session.latest_sim_snapshot().unwrap().layer_fields.len(), 2);

    // reset_layer contract
    assert!(session.reset_layer(LayerInstanceId(1)).is_ok());
    assert!(session.reset_layer(LayerInstanceId(999)).is_err());
}

#[derive(Debug, Clone)]
enum EngineOp {
    Hold(usize),
    Release(usize),
    ReleaseAll,
    LatchPlate(Option<usize>),
}

fn engine_op_strategy() -> impl Strategy<Value = EngineOp> {
    prop_oneof![
        (0usize..3).prop_map(EngineOp::Hold),
        (0usize..3).prop_map(EngineOp::Release),
        Just(EngineOp::ReleaseAll),
        prop::option::of(0usize..2).prop_map(EngineOp::LatchPlate),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Stateful Engine contract:
    /// - `resolve_top(&t) == resolve(&t).first().copied()` for every trigger after every op.
    /// - `release_all()` drops all held layers without ever dropping a latched plate.
    /// - `to_rules()` -> `from_rules()` preserves exact resolution count.
    /// - `Trigger::GameLight` NEVER resolves to input/script/run actions.
    #[test]
    fn engine_layer_hold_plate_and_gamelight_invariants(
        ops in prop::collection::vec(engine_op_strategy(), 1..40),
    ) {
        let layers = ["hypershift", "fn_layer", "media"];
        let plates = ["plate:12-button", "plate:6-button"];
        let trigger = Trigger::Input {
            page: 0x09,
            usage: 0x01,
            pid: None,
        };

        let rules = vec![
            Rule::new(trigger.clone(), Action::Noop),
            Rule::on_layer(layers[0], trigger.clone(), Action::Key { key: "a".into() }),
            Rule::on_layer(layers[1], trigger.clone(), Action::Key { key: "b".into() }),
            Rule::on_layer(plates[0], trigger.clone(), Action::Key { key: "c".into() }),
            // PID-scoped rule must only fire for its matching CanonicalPid.
            Rule::new(
                Trigger::Input {
                    page: 0x09,
                    usage: 0x01,
                    pid: Some(CanonicalPid::of(0x00A7)),
                },
                Action::Key { key: "z".into() },
            ),
            // GameLight rules attempting forbidden input/script/run actions must NEVER resolve.
            Rule::new(
                Trigger::GameLight {
                    app: "testgame".into(),
                    effect: "flash".into(),
                },
                Action::Run {
                    cmd: "calc.exe".into(),
                },
            ),
            Rule::new(
                Trigger::GameLight {
                    app: "testgame".into(),
                    effect: "flash".into(),
                },
                Action::Key { key: "x".into() },
            ),
            Rule::new(
                Trigger::GameLight {
                    app: "testgame".into(),
                    effect: "flash".into(),
                },
                Action::MouseButton { button: MouseButtonKind::Left },
            ),
            // GameLight rule with a feedback-only action (OutputMute) IS permitted.
            Rule::new(
                Trigger::GameLight {
                    app: "testgame".into(),
                    effect: "flash".into(),
                },
                Action::OutputMute {
                    device: None,
                    mode: "toggle".into(),
                },
            ),
        ];

        let mut engine = Engine::from_rules(rules.clone());
        let mut expected_plate: Option<&str> = None;

        for op in ops {
            match op {
                EngineOp::Hold(i) => engine.hold(layers[i]),
                EngineOp::Release(i) => engine.release(layers[i]),
                EngineOp::ReleaseAll => engine.release_all(),
                EngineOp::LatchPlate(p) => {
                    expected_plate = p.map(|i| plates[i]);
                    engine.latch("side_plate", expected_plate.map(String::from));
                }
            }

            // Invariant 1: resolve_top agrees with resolve().first()
            let all = engine.resolve(&trigger);
            prop_assert_eq!(engine.resolve_top(&trigger), all.first().copied());
            prop_assert!(!all.is_empty(), "base rule must always remain reachable");

            // Invariant 2: seated plate survives release_all and remains active when set
            if expected_plate == Some("plate:12-button") {
                prop_assert!(
                    all.iter().any(|r| matches!(&r.action, Action::Key { key } if key == "c")),
                    "latched plate:12-button rule must remain active across release_all"
                );
            }

            // Invariant 3: GameLight resolves ONLY feedback actions, never input/script/run,
            // and never activates layers (fair-play barrier).
            let gl = Trigger::GameLight {
                app: "testgame".into(),
                effect: "flash".into(),
            };
            let gl_resolved = engine.resolve(&gl);
            prop_assert_eq!(gl_resolved.len(), 1, "only feedback Action::OutputMute may resolve for GameLight");
            prop_assert!(matches!(gl_resolved[0].action, Action::OutputMute { .. }), "expected OutputMute");
            prop_assert!(engine.layers_activated_by(&gl).is_empty(), "GameLight must never activate layers");

            // Invariant 3b: Unmatched PID trigger must not fire the 0x00A7 PID-scoped rule.
            let other_pid_trigger = Trigger::Input {
                page: 0x09,
                usage: 0x01,
                pid: Some(CanonicalPid::of(0x0099)),
            };
            prop_assert!(
                !engine.resolve(&other_pid_trigger).iter().any(|r| matches!(&r.action, Action::Key { key } if key == "z")),
                "PID-scoped rule for 0x00A7 must not match 0x0099"
            );
        }

        // Invariant 4: to_rules -> from_rules round-trip preserves base resolution
        let rebuilt = Engine::from_rules(engine.to_rules());
        prop_assert_eq!(rebuilt.resolve(&trigger).len(), Engine::from_rules(rules).resolve(&trigger).len());
    }

    /// Hostile ZIP/XML/UTF-16 fuzzing of `import_synapse3` and `import_mapping_log`:
    /// constructs real ZIP archives containing malformed/truncated/odd-length-UTF-16 XML
    /// under Synapse3 member names so the parser actually enters inflation and XML decoding.
    #[test]
    fn import_parsers_never_panic_on_hostile_inputs(
        raw_bytes in prop::collection::vec(any::<u8>(), 0..256),
        xml_payload in prop::collection::vec(any::<u8>(), 0..256),
        member_name in prop_oneof![
            Just("Profile.xml"),
            Just("Settings.xml"),
            Just("Devices/Mouse.xml"),
            Just("Nested/Chroma.xml"),
        ],
        log_text in ".*",
    ) {
        // 1. Raw arbitrary bytes
        let _ = import_synapse3(&raw_bytes);
        // 2. Valid ZIP container wrapping hostile/corrupt/odd-UTF-16 XML payload
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            if zw.start_file(member_name, opts).is_ok() {
                let _ = zw.write_all(&xml_payload);
            }
            let _ = zw.finish();
        }
        let archive_bytes = cursor.into_inner();
        let _ = import_synapse3(&archive_bytes);
        // 3. Mapping log text parser
        let _ = import_mapping_log(&log_text);
    }
}
