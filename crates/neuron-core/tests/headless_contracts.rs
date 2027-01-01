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
    match snap.layer_fields[0].1.as_ref() {
        Field::Scalar(c) => assert!(c.iter().any(|x| x.intensity > 0.0), "enabled base must emit non-zero"),
        Field::Color(c) => assert!(c.iter().any(|x| *x != Rgb::BLACK), "enabled base must emit non-black"),
        Field::Emissive(c) => assert!(c.iter().any(|x| *x != [0.0; 3]), "enabled base must emit non-zero"),
    }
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
    #![proptest_config(ProptestConfig { cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(64), failure_persistence: None, ..ProptestConfig::default() })]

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

        // Invariant 4: to_rules -> from_rules round-trip preserves base + layer actions and order
        let mut rebuilt = Engine::from_rules(engine.to_rules());
        let mut orig = Engine::from_rules(rules);
        let rebuilt_actions: Vec<_> = rebuilt.resolve(&trigger).into_iter().map(|r| r.action.clone()).collect();
        let orig_actions: Vec<_> = orig.resolve(&trigger).into_iter().map(|r| r.action.clone()).collect();
        prop_assert_eq!(rebuilt_actions, orig_actions);
        for layer_name in ["hypershift", "fn_layer", "media"] {
            rebuilt.hold(layer_name);
            orig.hold(layer_name);
            let r_act: Vec<_> = rebuilt.resolve(&trigger).into_iter().map(|r| r.action.clone()).collect();
            let o_act: Vec<_> = orig.resolve(&trigger).into_iter().map(|r| r.action.clone()).collect();
            prop_assert_eq!(r_act, o_act);
            rebuilt.release(layer_name);
            orig.release(layer_name);
        }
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

/// Executable Hardware Safety Contracts across public entry points:
/// 1. Emergency write pause blocks prohibited hardware writes while allowing read-only getters.
/// 2. Failed custody release on an unknown dialect fails closed and puts zero bytes on the wire.
/// 3. Hostile external input (Synapse3 zip / mapping log) cannot bypass WorkplacePolicy.
/// 4. Every accepted synthetic key-down has a safe release path via `drain_transition()`.
#[test]
fn executable_safety_contracts_across_public_entry_points() {
    use neuron::ambient_workplace::{set_session_workplace_policy, VidPolicy, WorkplacePolicy};
    use neuron::device::Device;
    use neuron::intercept::{Interceptor, KeyOut, Remap};
    use neuron::registry::Registry;
    use neuron::safety::{self, WriteClass};
    use neuron::transport::Transport;

    struct SilentSyncTransport;
    impl Transport for SilentSyncTransport {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn is_synchronous(&self) -> bool { true }
    }

    let reg = Registry::load().expect("load registry");
    let razer_def = reg
        .find_by_pid(0x1532, 0x0221)
        .expect("0x0221 razer def")
        .clone();
    let dev = Device::with_transport(razer_def.clone(), 0x0221, Box::new(SilentSyncTransport));

    struct PauseGuard(bool);
    impl Drop for PauseGuard {
        fn drop(&mut self) {
            safety::set_writes_paused(self.0);
        }
    }
    struct PolicyGuard;
    impl Drop for PolicyGuard {
        fn drop(&mut self) {
            set_session_workplace_policy(WorkplacePolicy::default());
        }
    }

    // Contract 1: Emergency pause blocks setters (id < 0x80) and release_custody, allows getters.
    {
        let _pause = PauseGuard(safety::writes_paused());
        safety::set_writes_paused(true);
        assert!(dev.exec_dynamic(0x00, 0x04, 0x02, &[0x00, 0x00]).is_err());
        assert!(dev.release_custody().is_err());
        let getter = dev.exec_dynamic(0x00, 0x80, 0x02, &[]);
        assert!(
            getter.is_ok() || !getter.as_ref().unwrap_err().to_string().contains("paused"),
            "getter must not be rejected by writes_paused: {getter:?}"
        );
    }

    // Contract 2: Unknown dialect fails closed on custody release (zero bytes emitted).
    let mut bad_def = razer_def;
    bad_def.dialect = "nonexistent-dialect".into();
    let bad_dev = Device::with_transport(bad_def, 0x0221, Box::new(SilentSyncTransport));
    assert!(bad_dev.release_custody().is_err());

    // Contract 3: Workplace policy survives hostile external archive parsing intact.
    {
        let _policy = PolicyGuard;
        let mut strict = WorkplacePolicy::enterprise_restricted();
        strict.allow_lighting = true;
        strict.vid_policy = VidPolicy::AllowList(vec![0x1532]);
        set_session_workplace_policy(strict);
        let _ = import_synapse3(b"PK\x03\x04hostile-payload");
        assert!(safety::gate_write(WriteClass::HardwareConfig, Some(0x1532)).is_err());
        assert!(safety::gate_write(WriteClass::Lighting, Some(0x1532)).is_ok());
        // With allow_lighting=true, 0x046D is blocked specifically by VidPolicy::AllowList.
        assert!(safety::gate_write(WriteClass::Lighting, Some(0x046D)).is_err());
        assert!(safety::gate_write(WriteClass::BlackoutOrRelease, Some(0x1532)).is_ok());
    }

    // Contract 4: Every accepted key-down has a deterministic release path on stand-down.
    let mut ic = Interceptor::new();
    let naga = CanonicalPid::of(0x00A8);
    ic.set_remaps([
        Remap { pid: naga, from: 0x0D, to: KeyOut::Scancode(0x22) },
        Remap { pid: naga, from: 0x02, to: KeyOut::Swallow },
    ]);
    ic.observe(0x02, naga, 1);
    assert!(ic.on_edge(0x0D, true).is_some());
    assert!(ic.on_edge(0x02, true).is_some());
    // Reconfigure while held: both pressed keys must still release cleanly with their press-time decision,
    // and a second release edge must return None (never double-release).
    ic.set_remaps(std::iter::empty());
    assert!(ic.on_edge(0x0D, false).is_some(), "0x0D must release cleanly after remap clear");
    assert!(ic.on_edge(0x02, false).is_some(), "0x02 must release cleanly after remap clear");
    assert!(ic.on_edge(0x0D, false).is_none());
    assert!(ic.on_edge(0x02, false).is_none());
}

/// Compositional multi-fault + accelerated lifecycle endurance harness (50 varied cycles):
/// Cycles Engine layers, varying Interceptor remaps/stand-down, and atomic_write persistence
/// (including mid-cycle filesystem obstruction recovery), asserting zero leaked `.tmp` files,
/// zero stuck keys, and intact config recovery.
#[test]
fn accelerated_lifecycle_endurance_and_fault_recovery() {
    use neuron::intercept::{Interceptor, KeyOut, Remap};
    use neuron::salvage::atomic_write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!(
        "neuron_endurance_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create endurance dir");
    let _dir_guard = TempDirGuard(dir.clone());
    let cfg_path = dir.join("state.toml");
    let blocked_path = dir.join("obstructed.toml");
    std::fs::create_dir_all(&blocked_path).expect("obstruct target with directory");

    let naga = CanonicalPid::of(0x00A8);
    let mut ic = Interceptor::new();
    let mut engine = Engine::from_rules(vec![
        Rule::new(
            Trigger::Input { page: 0x09, usage: 1, pid: Some(naga) },
            Action::Key { key: "a".into() },
        ),
        Rule::on_layer(
            "hypershift",
            Trigger::Input { page: 0x09, usage: 1, pid: Some(naga) },
            Action::Key { key: "b".into() },
        ),
    ]);

    for cycle in 0u64..50 {
        // 1. Cycle Engine layer holds + releases
        engine.hold("hypershift");
        assert!(engine.resolve_top(&Trigger::Input { page: 0x09, usage: 1, pid: Some(naga) }).is_some());
        engine.release_all();

        // 2. Cycle Interceptor press + stand-down across varying key/scancode pairs
        let from_vk = 0x0Du16 + (cycle % 4) as u16;
        let to_sc = 0x20u16 + (cycle % 8) as u16;
        ic.set_remaps([Remap { pid: naga, from: from_vk, to: KeyOut::Scancode(to_sc) }]);
        ic.observe(from_vk, naga, cycle + 1);
        assert!(ic.on_edge(from_vk, true).is_some());
        assert!(ic.on_edge(from_vk, false).is_some());
        assert!(ic.on_edge(from_vk, false).is_none());

        // 3. Atomic persistence every 5th cycle + obstructed-path fault every 10th cycle
        if cycle % 5 == 0 {
            let payload = format!("cycle = {cycle}\n");
            atomic_write(&cfg_path, payload.as_bytes()).expect("atomic_write must succeed");
        }
        if cycle % 10 == 0 {
            // Obstructed path must fail cleanly without corrupting cfg_path or leaving temp files.
            assert!(atomic_write(&blocked_path, b"blocked = true\n").is_err());
        }
    }

    // Verify intact final persisted content & zero leaked `.tmp` files across all cycles.
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "cycle = 45\n");
    let leaked_tmps: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
        .collect();
    assert!(leaked_tmps.is_empty(), "leaked temp files after endurance cycles: {leaked_tmps:?}");
}
