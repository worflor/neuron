// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Property-based mathematical, algebraic, and state-machine invariant tests for the
//! Universal Capability Spine core modules (`hid_schema`, `zone_resample`, `hall_effect`,
//! `fringe_hid`, `ble_hid`, `router`, and `universal_runtime`).

use neuron::ambient_workplace::{
    expire_stale_signals, parse_workplace_policy_toml, set_session_workplace_policy,
    AccessibilityPrefs, MicMuteState, SignalFreshnessPolicy, SignalTimestampsMs, VidPolicy,
    WorkplacePolicy, WorkplaceSignals,
};
use neuron::hid_digitizer::DigitizerFieldMap;
use neuron::hid_pos_scanner::PosScanAssembler;
use neuron::midi::MidiStreamParser;
use neuron::open_desk::{
    circadian_kelvin_and_brightness, circadian_target_with_prefs, is_saturated_red_flash,
    AccessibilityLightingGuard, FlashRateLimiter,
};
use neuron::osc::{decode_osc_packet, encode_osc_message, OscArg};
use neuron::ble_hid::{extract_windows_bt_mac, PhysicalUnitResolver, TransportLink, TransportLinkKind};
use neuron::engine::Engine;
use neuron::facet::{BatteryInfo, SwitchTuning, ZoneGeometry};
use neuron::fringe_hid::{
    AmbientBand, HidSensorConfig, HidSensorEdge, HidSensorReading, HidSensorTracker,
};
use neuron::hall_effect::{AnalogKeySample, AnalogSwitchTracker};
use neuron::router::{CandidateEndpoint, UniversalDeviceRouter, UniversalSession};
use neuron::transport::hid_schema::{
    BitField, CompiledReportMap, HidEvent, HidStateTracker, ReportKind,
};
use neuron::universal_runtime::{DeskLightingSink, UniversalRuntime};
use neuron::wled::{WledBackend, WledProtocol};
use neuron::zone_resample::ResamplePlan;
use proptest::prelude::*;
use std::net::UdpSocket;
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
fn make_candidate(
    kind: TransportLinkKind,
    vid: u16,
    pid: u16,
    serial: Option<&str>,
    bt_mac: Option<&str>,
    os_unit_key: &str,
    usage_page: u16,
    usage: u16,
    feature_len: u16,
    os_battery: Option<u8>,
) -> CandidateEndpoint {
    CandidateEndpoint {
        link: TransportLink {
            kind,
            vid,
            pid,
            serial: serial.map(str::to_string),
            bt_mac: bt_mac.map(str::to_string),
            pnp_id: None,
            os_unit_key: os_unit_key.to_string(),
            os_battery: os_battery.map(|percent| BatteryInfo {
                percent,
                charging: false,
                voltage_mv: None,
                source: "os-sysfs",
            }),
        },
        name: Some(format!("dev-{os_unit_key}")),
        device_path: None,
        usage_page,
        usage,
        feature_len,
        output_len: 0,
        input_len: 64,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
        report_map: None,
        hid_meta: None,
    }
}

struct SessionPolicyResetGuard;
impl Drop for SessionPolicyResetGuard {
    fn drop(&mut self) {
        set_session_workplace_policy(WorkplacePolicy::default());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Arbitrary hostile HID descriptors never panic `CompiledReportMap::from_descriptor`, and
    /// every compiled field produces finite normalized/physical values across the full `i32` domain.
    #[test]
    fn hid_schema_arbitrary_descriptors_never_panic_and_stay_finite(
        raw_desc in prop::collection::vec(any::<u8>(), 0..=256),
        sample_val in any::<i32>(),
    ) {
        let map = CompiledReportMap::from_descriptor(&raw_desc);
        for field in map.iter_input_fields() {
            prop_assert!(field.bit_size <= 32);
            let norm = field.normalize(sample_val);
            prop_assert!(norm.is_finite());
            if field.relative {
                prop_assert_eq!(norm, sample_val as f32);
            } else {
                prop_assert!((-1.0..=1.0).contains(&norm));
            }
            if let Some(phys) = field.to_physical(sample_val) {
                prop_assert!(phys.is_finite());
            }
        }
    }

    /// `BitField::normalize` and `to_physical` handle extreme `i64::MIN..=i64::MAX` bounds
    /// without signed-subtraction overflow.
    #[test]
    fn hid_schema_bitfield_full_i64_span_is_overflow_free(
        raw in any::<i32>(),
    ) {
        let f = BitField {
            report_id: 0,
            kind: ReportKind::Input,
            usage_page: 0x01,
            usage: 0x30,
            bit_offset: 0,
            bit_size: 32,
            logical_min: i64::MIN,
            logical_max: i64::MAX,
            physical_min: i64::MIN,
            physical_max: i64::MAX,
            unit_exponent: 0,
            unit: 0,
            constant: false,
            variable: true,
            relative: false,
            null_state: false,
            signed: true,
            collection_type: 0x01,
            top_usage: (0x01, 0x05),
            parent_usage: (0x01, 0x05),
        };
        let n = f.normalize(raw);
        prop_assert!(n.is_finite());
        prop_assert!((-1.0..=1.0).contains(&n));
        if let Some(p) = f.to_physical(raw) {
            prop_assert!(p.is_finite());
        }
    }

    /// Q8 `ResamplePlan` strictly conserves constant color fields (`f(c, ..., c) == c`) with
    /// zero LSB drift across `Single`, `Linear`, `Matrix`, and `Spatial3D` geometries.
    #[test]
    fn zone_resample_conserves_constant_fields_exactly(
        src_rows in 1usize..=8,
        src_cols in 1usize..=16,
        dst_rows in 1u16..=6,
        dst_cols in 1u16..=12,
        r in any::<u8>(),
        g in any::<u8>(),
        b in any::<u8>(),
    ) {
        let color = [r, g, b];
        let src = vec![color; src_rows * src_cols];
        let mut out = Vec::new();

        for geom in [
            ZoneGeometry::Single,
            ZoneGeometry::Linear { count: dst_cols },
            ZoneGeometry::Matrix { rows: dst_rows, cols: dst_cols },
            ZoneGeometry::Spatial3D {
                bounds_um: (1_000_000, 1_000_000, 1_000),
                positions_um: vec![(0, 0, 0), (500_000, 500_000, 0), (1_000_000, 1_000_000, 0)],
            },
        ] {
            let plan = ResamplePlan::compile(src_rows, src_cols, &geom);
            plan.apply(&src, &mut out);
            prop_assert!(!out.is_empty());
            for px in &out {
                prop_assert_eq!(*px, color);
            }
        }
    }

    /// Once Rapid Trigger releases a key (`ReleasedRtArmed`), monotonically lifting the key
    /// further toward rest must NEVER emit a spurious re-press, even while `travel_um >= act_um`.
    #[test]
    fn rapid_trigger_monotonic_lift_never_spurious_represses(
        act_um in 400u16..=2800,
        rtp in 100u16..=600,
        rtr in 100u16..=600,
        steps in prop::collection::vec(1u16..=300, 3..=25),
    ) {
        let tuning = SwitchTuning {
            actuation_um: Some(act_um),
            rapid_trigger_press_um: Some(rtp),
            rapid_trigger_release_um: Some(rtr),
            socd: None,
        };
        let mut tracker = AnalogSwitchTracker::new(tuning);

        // Press all the way to bottom-out (travel = 1.0 -> 4000 um).
        let pressed = tracker.update(&[AnalogKeySample {
            scancode: 0x04,
            matrix_pos: None,
            travel: 1.0,
            firmware_actuated: None,
        }]);
        prop_assert_eq!(pressed.len(), 1);
        prop_assert!(pressed[0].pressed);

        // Lift monotonically by `steps`, tracking when RT release fires.
        let mut travel_um: u16 = 4000;
        let mut released_once = false;
        for delta in steps {
            travel_um = travel_um.saturating_sub(delta);
            let edges = tracker.update(&[AnalogKeySample {
                scancode: 0x04,
                matrix_pos: None,
                travel: f32::from(travel_um) / 4000.0,
                firmware_actuated: None,
            }]);
            if released_once {
                let any_press = edges.iter().any(|e| e.pressed);
                prop_assert!(
                    !any_press,
                    "spurious re-press at travel_um={} (act_um={}, rtp={}, rtr={})",
                    travel_um,
                    act_um,
                    rtp,
                    rtr
                );
            } else if edges.iter().any(|e| !e.pressed) {
                released_once = true;
            }
        }
    }

    /// `UniversalDeviceRouter::route` is strictly permutation-invariant over candidate order:
    /// canonical keys, active links, fallback OS batteries, hints, and sibling ordering are
    /// identical for any permutation of the input slice.
    #[test]
    fn router_is_permutation_invariant(
        seed in any::<u64>(),
    ) {
        let base = vec![
            make_candidate(
                TransportLinkKind::WiredUsb,
                0x1532,
                0x02A0,
                Some("UNIT-ALPHA"),
                None,
                "usb-if0",
                0x0001,
                0x0006,
                0,
                Some(88),
            ),
            make_candidate(
                TransportLinkKind::WiredUsb,
                0x1532,
                0x02A0,
                Some("UNIT-ALPHA"),
                None,
                "usb-if1",
                0xFF00,
                0x0001,
                91,
                None,
            ),
            make_candidate(
                TransportLinkKind::WiredUsb,
                0x1532,
                0x02A0,
                Some("UNIT-ALPHA"),
                None,
                "usb-if2",
                0xFF01,
                0x0002,
                64,
                Some(72),
            ),
            make_candidate(
                TransportLinkKind::Bluetooth,
                0x1532,
                0x02A0,
                Some("unit-alpha"),
                Some("AA:BB:CC:DD:EE:FF"),
                "bt-0",
                0xFF00,
                0x0001,
                64,
                Some(65),
            ),
            make_candidate(
                TransportLinkKind::WiredUsb,
                0x046D,
                0xC548,
                Some("UNIT-ALPHA"), // Same serial on a different vendor!
                None,
                "logi-if0",
                0xFF00,
                0x0001,
                20,
                None,
            ),
        ];

        // Deterministic Fisher-Yates shuffle driven by `seed`.
        let mut perm = base.clone();
        let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        for i in (1..perm.len()).rev() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let j = (state as usize) % (i + 1);
            perm.swap(i, j);
        }

        let r1 = UniversalDeviceRouter::route(&base, |_, _| None);
        let r2 = UniversalDeviceRouter::route(&perm, |_, _| None);

        prop_assert_eq!(r1.len(), r2.len());
        // Cross-vendor serial collision MUST stay 2 separate devices!
        prop_assert_eq!(r1.len(), 2);

        for (d1, d2) in r1.iter().zip(r2.iter()) {
            prop_assert_eq!(&d1.unit.canonical_key, &d2.unit.canonical_key);
            prop_assert_eq!(&d1.unit.active_link.os_unit_key, &d2.unit.active_link.os_unit_key);
            prop_assert_eq!(d1.unit.active_link.os_battery, d2.unit.active_link.os_battery);
            prop_assert_eq!(&d1.hints, &d2.hints);
            let s1: Vec<&str> = d1
                .sibling_endpoints
                .iter()
                .map(|c| c.link.os_unit_key.as_str())
                .collect();
            let s2: Vec<&str> = d2
                .sibling_endpoints
                .iter()
                .map(|c| c.link.os_unit_key.as_str())
                .collect();
            prop_assert_eq!(s1, s2);
        }
    }
}

#[test]
fn hid_schema_deep_collection_nesting_preserves_enclosing_metadata() {
    // Build a descriptor with 40 nested collections (exceeding MAX_COLLECTION_DEPTH = 32),
    // then pop back to the outer Application collection (Usage Page 0x01, Usage 0x06) and emit a field.
    let mut desc = vec![
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x06, // Usage (Keyboard)
        0xA1, 0x01, // Collection (Application) — depth 1
    ];
    for _ in 0..38 {
        desc.extend_from_slice(&[0x05, 0x09, 0x09, 0x01, 0xA1, 0x00]); // Nested Physical
    }
    desc.extend(std::iter::repeat_n(0xC0, 38)); // End Collection
    // Now back at depth 1 (Application: Generic Desktop / Keyboard).
    desc.extend_from_slice(&[
        0x05, 0x07, // Usage Page (Keyboard)
        0x19, 0x04, // Usage Minimum (A)
        0x29, 0x04, // Usage Maximum (A)
        0x15, 0x00, // Logical Minimum (0)
        0x25, 0x01, // Logical Maximum (1)
        0x75, 0x01, // Report Size (1)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Var, Abs)
        0xC0, // End Collection (Application)
    ]);

    let map = CompiledReportMap::from_descriptor(&desc);
    let fields = map.input_fields_for(0);
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].top_usage, (0x01, 0x06));
    assert_eq!(fields[0].parent_usage, (0x01, 0x06));
}

#[test]
fn hid_state_tracker_truncated_array_and_drain_releases_are_sound() {
    // 1 variable button + 2-slot keyboard array (3 bytes total).
    let desc: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, //
        0x05, 0x09, 0x19, 0x01, 0x29, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81,
        0x02, // 1-byte variable button (page 0x09, usage 1)
        0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x15, 0x00, 0x25, 0x65, 0x75, 0x08, 0x95, 0x02, 0x81,
        0x00, // 2-byte array (page 0x07)
        0xC0,
    ];
    let map = CompiledReportMap::from_descriptor(desc);
    let mut tracker = HidStateTracker::new();

    // Full report: button 1 pressed, keys 0x04 and 0x05 pressed.
    let ev1 = tracker.process_report(&map, &[0x01, 0x04, 0x05]);
    assert!(ev1.contains(&HidEvent::Button {
        page: 0x09,
        usage: 1,
        pressed: true
    }));
    assert!(ev1.contains(&HidEvent::Button {
        page: 0x07,
        usage: 0x04,
        pressed: true
    }));
    assert!(ev1.contains(&HidEvent::Button {
        page: 0x07,
        usage: 0x05,
        pressed: true
    }));

    // Truncated report missing the 2nd array byte: MUST NOT release key 0x05!
    let ev2 = tracker.process_report(&map, &[0x01, 0x04]);
    assert!(
        !ev2.contains(&HidEvent::Button {
            page: 0x07,
            usage: 0x05,
            pressed: false
        }),
        "truncated report spuriously released held array key: {ev2:?}"
    );

    // Disconnect drain_releases MUST release button 1 and both keys 0x04 & 0x05.
    let mut releases = Vec::new();
    tracker.drain_releases(&map, &mut releases);
    assert!(releases.contains(&HidEvent::Button {
        page: 0x09,
        usage: 1,
        pressed: false
    }));
    assert!(releases.contains(&HidEvent::Button {
        page: 0x07,
        usage: 0x04,
        pressed: false
    }));
    assert!(releases.contains(&HidEvent::Button {
        page: 0x07,
        usage: 0x05,
        pressed: false
    }));

    // Second drain_releases is idempotent (emits nothing).
    let mut second = Vec::new();
    tracker.drain_releases(&map, &mut second);
    assert!(second.is_empty());
}

#[test]
fn zone_resample_extreme_dimensions_never_overflow_or_panic() {
    for (rows, cols) in [
        (0usize, 10usize),
        (10, 0),
        (16_777_217, 1),
        (1, 16_777_217),
        (65_536, 65_537),
        (usize::MAX, 2),
    ] {
        let plan = ResamplePlan::compile(rows, cols, &ZoneGeometry::Matrix { rows: 2, cols: 2 });
        let mut out = Vec::new();
        plan.apply(&[], &mut out);
        assert!(out.is_empty());
    }
}

#[test]
fn hid_sensor_constant_zero_lux_with_zero_threshold_is_stable() {
    let mut tracker = HidSensorTracker::new(HidSensorConfig {
        dark_lux: 0.0,
        bright_lux: 100.0,
        hysteresis_lux: 0.0,
    });
    assert_eq!(
        tracker.update(HidSensorReading::IlluminanceLux(0.0)),
        Some(HidSensorEdge::AmbientBand(AmbientBand::Dark))
    );
    // Repeated 0.0 lux samples must never oscillate or emit duplicate edges.
    for _ in 0..10 {
        assert_eq!(tracker.update(HidSensorReading::IlluminanceLux(0.0)), None);
    }
}

#[test]
fn cross_vendor_serial_collision_stays_separated_in_resolver() {
    let links = vec![
        TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: 0x1532,
            pid: 0x0084,
            serial: Some("0001".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "razer-0".into(),
            os_battery: None,
        },
        TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: 0x046D,
            pid: 0xC548,
            serial: Some("0001".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "logi-0".into(),
            os_battery: None,
        },
    ];
    let units = PhysicalUnitResolver::resolve(&links);
    assert_eq!(units.len(), 2);
    let keys: Vec<&str> = units.iter().map(|u| u.canonical_key.as_str()).collect();
    assert_eq!(keys, vec!["serial:046d:0001", "serial:1532:0001"]);
}

#[test]
fn explicit_blackout_succeeds_even_when_workplace_policy_revokes_lighting() {
    let rx = UdpSocket::bind("127.0.0.1:0").expect("bind loopback receiver");
    rx.set_read_timeout(Some(Duration::from_millis(250)))
        .expect("set read timeout");
    let addr = rx.local_addr().expect("local addr");
    let tx = UdpSocket::bind("127.0.0.1:0").expect("bind loopback sender");
    let backend = WledBackend::new(
        "test-wled",
        addr,
        ZoneGeometry::Linear { count: 3 },
        WledProtocol::Drgb { timeout_secs: 2 },
    );

    let mut runtime = UniversalRuntime::new(Engine::new(Vec::new()));
    runtime.add_sink(DeskLightingSink::Wled {
        backend: Box::new(backend),
        socket: tx,
    });

    // Revoke lighting policy: normal pushes MUST fail, but explicit blackout MUST still send [0,0,0].
    let _guard = SessionPolicyResetGuard;
    let denied_policy = WorkplacePolicy {
        allow_lighting: false,
        ..WorkplacePolicy::default()
    };
    set_session_workplace_policy(denied_policy);

    let report = runtime.blackout_all_sinks_with_budget(Duration::from_secs(1), false);
    assert_eq!(report.confirmed, 1);
    assert!(report.failed.is_empty());

    let mut buf = [0u8; 64];
    let n = rx.recv(&mut buf).expect("receive DRGB blackout frame");
    // DRGB header is [0x02, timeout], followed by 3 * [0, 0, 0].
    assert_eq!(n, 2 + 9);
    assert_eq!(buf[0], 0x02);
    assert_eq!(&buf[2..11], &[0u8; 9]);
}

fn arb_vid_policy() -> impl Strategy<Value = VidPolicy> {
    prop_oneof![
        Just(VidPolicy::AllowAll),
        prop::collection::vec(0x0001u16..=0x0010u16, 0..=8).prop_map(VidPolicy::AllowList),
    ]
}

fn arb_workplace_policy() -> impl Strategy<Value = WorkplacePolicy> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        arb_vid_policy(),
    )
        .prop_map(|(m, w, l, s, vp)| WorkplacePolicy {
            allow_script_macros: m,
            allow_hardware_writes: w,
            allow_lighting: l,
            require_signed_bundles: s,
            vid_policy: vp,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// `WorkplacePolicy::intersect` satisfies the full meet-semilattice laws:
    /// commutativity, associativity, idempotence (after canonicalization), and monotonicity.
    #[test]
    fn workplace_policy_is_a_meet_semilattice(
        a in arb_workplace_policy(),
        b in arb_workplace_policy(),
        c in arb_workplace_policy(),
        probe_vid in 0x0001u16..=0x0012u16,
    ) {
        let ab = a.intersect(&b);
        let ba = b.intersect(&a);
        prop_assert_eq!(&ab, &ba, "commutativity failed");

        let ab_c = ab.intersect(&c);
        let a_bc = a.intersect(&b.intersect(&c));
        prop_assert_eq!(&ab_c, &a_bc, "associativity failed");

        let aa = a.intersect(&a);
        prop_assert_eq!(aa.intersect(&aa), aa, "idempotence failed");

        prop_assert_eq!(
            ab.permits_vid(probe_vid),
            a.permits_vid(probe_vid) && b.permits_vid(probe_vid),
            "VID monotonicity failed"
        );
    }

    /// `MidiStreamParser` is strictly chunk-boundary invariant: feeding arbitrary bytes in one
    /// slice yields the exact same event stream as feeding 1 byte at a time.
    #[test]
    fn midi_parser_is_chunk_boundary_invariant(
        bytes in prop::collection::vec(any::<u8>(), 0..=256),
    ) {
        let mut p_bulk = MidiStreamParser::new();
        let mut ev_bulk = Vec::new();
        p_bulk.push_bytes_into(&bytes, &mut ev_bulk);

        let mut p_byte = MidiStreamParser::new();
        let mut ev_byte = Vec::new();
        for &b in &bytes {
            p_byte.push_bytes_into(&[b], &mut ev_byte);
        }
        prop_assert_eq!(ev_bulk, ev_byte);
    }

    /// OSC 1.0 `encode_osc_message` -> `decode_osc_packet` is a faithful round-trip.
    #[test]
    fn osc_encode_decode_roundtrip(
        suffix in "[a-zA-Z0-9_/]{1,24}",
        i_val in any::<i32>(),
        b_val in any::<bool>(),
        s_val in "[a-zA-Z0-9 _-]{0,16}",
        blob in prop::collection::vec(any::<u8>(), 0..=16),
    ) {
        let addr = format!("/{suffix}");
        let args = vec![
            OscArg::Int(i_val),
            OscArg::Bool(b_val),
            OscArg::Str(s_val),
            OscArg::Blob(blob),
        ];
        let encoded = encode_osc_message(&addr, &args).expect("encode osc");
        let decoded = decode_osc_packet(&encoded).expect("decode osc");
        prop_assert_eq!(decoded.len(), 1);
        prop_assert_eq!(&decoded[0].address, &addr);
        prop_assert_eq!(&decoded[0].args, &args);
    }
}

#[test]
fn expire_stale_signals_fails_closed_on_future_timestamps() {
    let signals = WorkplaceSignals {
        mic: MicMuteState::Muted,
        ..WorkplaceSignals::default()
    };
    let ts = SignalTimestampsMs {
        mic_ms: 100_000,
        presence_ms: 100_000,
        agent_ms: 100_000,
        power_ms: 100_000,
    };
    let expired = expire_stale_signals(signals, ts, 50_000, SignalFreshnessPolicy::default());
    assert_eq!(expired.mic, MicMuteState::Unknown);
}

#[test]
fn parse_workplace_policy_toml_rejects_empty_and_delimited_list_items() {
    assert!(parse_workplace_policy_toml(r#"vid_allowlist = ["0x046D", ""]"#).is_err());
    assert!(parse_workplace_policy_toml(r#"vid_allowlist = ["0x046D,0x1532"]"#).is_err());
    let ok = parse_workplace_policy_toml(r#"vid_allowlist = ["0x1532", "0x046D"]"#)
        .expect("valid list");
    assert_eq!(ok.vid_policy, VidPolicy::AllowList(vec![0x046D, 0x1532]));
}

#[test]
fn wcag_red_flash_retrograde_limiter_and_ramp_guard_hold() {
    // Saturated dark-red -> bright-red transition MUST be flagged.
    assert!(is_saturated_red_flash([128, 0, 0], [255, 0, 0]));
    assert!(is_saturated_red_flash([255, 0, 0], [128, 0, 0]));

    // Retrograde timestamp during warm-up must be rejected, not corrupt ring-buffer head.
    let mut limiter = FlashRateLimiter::default();
    assert!(limiter.allow_flash(5000));
    assert!(!limiter.allow_flash(100));
    assert!(limiter.allow_flash(5100));
    assert!(limiter.allow_flash(5200));
    assert!(!limiter.allow_flash(5300));
    assert!(limiter.allow_flash(6000));

    // Sub-threshold step-wise ramping toward saturated red under reduced_motion MUST be blocked.
    let mut guard = AccessibilityLightingGuard::default();
    let prefs = AccessibilityPrefs {
        reduced_motion: true,
        max_brightness_pct: 100,
        ..Default::default()
    };
    let mut blocked_any = false;
    for step in 0u8..=8 {
        let target = [step.saturating_mul(31), 0, 0];
        let mut frame = [target];
        guard.filter_frame(&mut frame, prefs, u64::from(step) * 16);
        if frame[0] != target {
            blocked_any = true;
        }
    }
    assert!(
        blocked_any,
        "sub-threshold step-wise ramp bypassed AccessibilityLightingGuard"
    );

    // Non-finite circadian hour matches circadian_target_with_prefs fallback (midday).
    assert_eq!(
        circadian_kelvin_and_brightness(f32::NAN),
        circadian_target_with_prefs(f32::NAN, 100, 0)
    );
    assert_eq!(circadian_kelvin_and_brightness(f32::INFINITY), (6500, 100));
}

#[test]
fn osc_rejects_trailing_garbage_and_nonzero_padding() {
    // Trailing 4 bytes after valid message
    assert!(decode_osc_packet(b"/a\x00\x00,\x00\x00\x00\xDE\xAD\xBE\xEF").is_err());
    // Non-zero byte in string padding
    assert!(decode_osc_packet(b"/a\x00\xFF,\x00\x00\x00").is_err());
    // Non-zero byte in blob padding
    assert!(decode_osc_packet(b"/b\x00\x00,b\x00\x00\x00\x00\x00\x01x\xFF\xFF\xFF").is_err());
}

#[test]
fn hid_digitizer_signed_axes_sign_extend_properly() {
    // Digitizer pen descriptor with signed 16-bit X (-1000..=1000).
    let desc: &[u8] = &[
        0x05, 0x0D, // Usage Page (Digitizer)
        0x09, 0x02, // Usage (Pen)
        0xA1, 0x01, // Collection (Application)
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x30, // Usage (X)
        0x16, 0x18, 0xFC, // Logical Minimum (-1000)
        0x26, 0xE8, 0x03, // Logical Maximum (1000)
        0x75, 0x10, // Report Size (16)
        0x95, 0x01, // Report Count (1)
        0x81, 0x02, // Input (Data, Var, Abs)
        0xC0, // End Collection
    ];
    let map = CompiledReportMap::from_descriptor(desc);
    let parser = DigitizerFieldMap::from_report_map(&map).expect("discover signed digitizer");
    // X = -500 (0xFE0C LE) -> (-500 - (-1000)) / 2000 = 0.25
    let raw = (-500i16).to_le_bytes();
    let sample = parser.decode(&raw).expect("decode sample");
    assert!(
        (sample.x_norm - 0.25).abs() < 1e-4,
        "expected x_norm ~ 0.25, got {}",
        sample.x_norm
    );
}

#[test]
fn hid_pos_scanner_malformed_frames_do_not_refresh_timeout() {
    let mut asm = PosScanAssembler::default();
    let mut partial = [0u8; 54];
    partial[0..3].copy_from_slice(b"]C0");
    partial[3..7].copy_from_slice(b"PART");
    partial[53] = 0x01; // continued = true
    assert!(asm.push_report_at(&partial, 0).is_none());

    // Malformed 1-byte frame at t=1000ms must NOT refresh last_packet_ms.
    assert!(asm.push_report_at(&[0xFF], 1000).is_none());

    // Final packet at t=2000ms (> 1500ms timeout since t=0) must NOT carry stale "PART" prefix.
    let mut final_pkt = [0u8; 54];
    final_pkt[0..3].copy_from_slice(b"]C0");
    final_pkt[3..8].copy_from_slice(b"FRESH");
    final_pkt[53] = 0x00;
    let ev = asm.push_report_at(&final_pkt, 2000).expect("completed fresh scan");
    assert_eq!(ev.payload.as_str(), "FRESH");
}

#[derive(Debug, Clone)]
enum HotplugOp {
    /// Toggle link (unit_idx in 0..3, slot in 0..4: 0=USB, 1=Dongle, 2=BT, 3=USB-Sibling)
    Toggle { unit: u8, slot: u8, present: bool, battery: Option<u8> },
}

fn arb_hotplug_op() -> impl Strategy<Value = HotplugOp> {
    (0u8..3, 0u8..4, any::<bool>(), prop::option::of(1u8..=100)).prop_map(
        |(unit, slot, present, battery)| HotplugOp::Toggle {
            unit,
            slot,
            present,
            battery,
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Stateful model-based fuzzing of `UniversalSession::reconcile`:
    /// arbitrary sequences of plug, unplug, transport promotion/demotion (USB > Dongle > BT),
    /// sibling hotplug, and OS battery updates must match the reference model at every step
    /// with zero ghost entries, exact sorted diffs, and strict transport precedence.
    #[test]
    fn universal_session_stateful_hotplug_matches_reference_model(
        ops in prop::collection::vec(arb_hotplug_op(), 1..=20),
    ) {
        let mut session = UniversalSession::default();
        // Reference state: 3 physical units, each with 4 link slots [USB, Dongle, BT, USB-Sibling]
        let mut present = [[false; 4]; 3];
        let mut batteries: [[Option<u8>; 4]; 3] = [[None; 4]; 3];
        let mut prev_active: std::collections::BTreeMap<String, (TransportLinkKind, String)> =
            std::collections::BTreeMap::new();

        let unit_serials = ["UNIT-A", "UNIT-B", "UNIT-C"];
        let unit_keys = ["serial:unita", "serial:unitb", "serial:unitc"];

        for op in ops {
            match op {
                HotplugOp::Toggle { unit, slot, present: is_on, battery } => {
                    let u = usize::from(unit);
                    let s = usize::from(slot);
                    present[u][s] = is_on;
                    batteries[u][s] = if is_on { battery } else { None };
                }
            }

            let mut candidates = Vec::new();
            let mut expected_active: std::collections::BTreeMap<String, (TransportLinkKind, String)> =
                std::collections::BTreeMap::new();

            for u in 0..3 {
                let ser = unit_serials[u];
                let key = unit_keys[u].to_string();
                let mut best: Option<(u8, TransportLinkKind, String)> = None;

                if present[u][0] {
                    let os_key = format!("u{u}-usb-main");
                    candidates.push(make_candidate(
                        TransportLinkKind::WiredUsb,
                        0x1532,
                        0x02A0 + u as u16,
                        Some(ser),
                        None,
                        &os_key,
                        0xFF00,
                        0x0001,
                        91,
                        batteries[u][0],
                    ));
                    best = Some((3, TransportLinkKind::WiredUsb, os_key));
                }
                if present[u][3] {
                    // Vendor sibling on WiredUsb with lower feature_len (64 < 91)
                    let os_key = format!("u{u}-usb-sib");
                    candidates.push(make_candidate(
                        TransportLinkKind::WiredUsb,
                        0x1532,
                        0x02A0 + u as u16,
                        Some(ser),
                        None,
                        &os_key,
                        0xFF01,
                        0x0002,
                        64,
                        batteries[u][3],
                    ));
                    if best.is_none() {
                        best = Some((3, TransportLinkKind::WiredUsb, os_key));
                    }
                }
                if present[u][1] {
                    let os_key = format!("u{u}-dongle");
                    candidates.push(make_candidate(
                        TransportLinkKind::ProprietaryDongle,
                        0x1532,
                        0x02A0 + u as u16,
                        Some(ser),
                        None,
                        &os_key,
                        0xFF00,
                        0x0001,
                        64,
                        batteries[u][1],
                    ));
                    if best.as_ref().is_none_or(|b| b.0 < 2) {
                        best = Some((2, TransportLinkKind::ProprietaryDongle, os_key));
                    }
                }
                if present[u][2] {
                    let os_key = format!("u{u}-bt");
                    candidates.push(make_candidate(
                        TransportLinkKind::Bluetooth,
                        0x1532,
                        0x02A0 + u as u16,
                        Some(ser),
                        Some(&format!("AA:BB:CC:DD:EE:{:02X}", 0x10 + u)),
                        &os_key,
                        0xFF00,
                        0x0001,
                        64,
                        batteries[u][2],
                    ));
                    if best.as_ref().is_none_or(|b| b.0 < 1) {
                        best = Some((1, TransportLinkKind::Bluetooth, os_key));
                    }
                }

                if let Some((_, kind, os_key)) = best {
                    expected_active.insert(key, (kind, os_key));
                }
            }

            let diff = session.reconcile(&candidates, |_, _| None);

            // 1. Exact added / removed / promoted transitions match reference model
            let exp_added: Vec<String> = expected_active
                .keys()
                .filter(|k| !prev_active.contains_key(*k))
                .cloned()
                .collect();
            let exp_removed: Vec<String> = prev_active
                .keys()
                .filter(|k| !expected_active.contains_key(*k))
                .cloned()
                .collect();
            let exp_promoted: Vec<String> = expected_active
                .iter()
                .filter_map(|(k, v)| {
                    prev_active
                        .get(k)
                        .filter(|prev| *prev != v)
                        .map(|_| k.clone())
                })
                .collect();

            prop_assert_eq!(&diff.added, &exp_added);
            prop_assert_eq!(&diff.removed, &exp_removed);
            let got_promoted: Vec<String> = diff
                .promoted
                .iter()
                .map(|p| p.canonical_key.clone())
                .collect();
            prop_assert_eq!(got_promoted, exp_promoted);

            // 2. Active session device count equals reference model (zero ghost entries)
            prop_assert_eq!(session.len(), expected_active.len());

            prev_active = expected_active;
        }
    }
}

#[test]
fn windows_bt_mac_extractor_handles_hogp_classic_and_ignores_base_uuid() {
    // HOGP with 12-hex MAC before &col01
    let hogp = r"\\?\hid#{00001812-0000-1000-8000-00805f9b34fb}_dev_vid&02046d_pid&b034_rev&0f01_e7a6d6b9f4a2&col01#a&2c4d0d6&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
    assert_eq!(
        extract_windows_bt_mac(hogp).as_deref(),
        Some("e7:a6:d6:b9:f4:a2")
    );

    // HOGP WITHOUT MAC: MUST return None (never misparse base UUID suffix `00805f9b34fb`!)
    let hogp_no_mac = r"\\?\hid#{00001812-0000-1000-8000-00805f9b34fb}_dev_vid&02046d_pid&b034&col01#9&1234";
    assert_eq!(extract_windows_bt_mac(hogp_no_mac), None);

    // Classic BTHENUM without MAC: MUST return None
    let classic_no_mac = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002046d_pid&b00d&col01#8&1b0e1f3&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
    assert_eq!(extract_windows_bt_mac(classic_no_mac), None);

    // Classic BTHENUM with 12-hex MAC
    let classic_mac = r"BTHENUM\{00001124-0000-1000-8000-00805f9b34fb}_VID&0002046d_PID&b00d\8&1b0e1f3&0&A1B2C3D4E5F6_C00000000";
    assert_eq!(
        extract_windows_bt_mac(classic_mac).as_deref(),
        Some("a1:b2:c3:d4:e5:f6")
    );

    // Non-BT USB path: MUST return None even if a 12-hex token appears
    let usb = r"\\?\hid#vid_1532&pid_0084&mi_00#7&a1b2c3d4e5f6&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
    assert_eq!(extract_windows_bt_mac(usb), None);
}


#[test]
fn blackout_succeeds_under_revoked_allow_lighting_across_lan_and_beacon_sinks() {
    use std::net::UdpSocket;
    use neuron::ambient_workplace::{VidPolicy, WorkplacePolicy};
    use neuron::artnet::ArtNetBackend;
    use neuron::facet::ZoneGeometry;
    use neuron::lan_lights::{GoveeLanBackend, LifxBackend};
    use neuron::universal_runtime::{DeskLightingSink, UniversalRuntime};
    use neuron::wled::{WledBackend, WledProtocol};

    let rx = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
    let dst = rx.local_addr().expect("local_addr");

    let revoked = WorkplacePolicy {
        allow_lighting: false,
        allow_hardware_writes: false,
        vid_policy: VidPolicy::AllowAll,
        ..WorkplacePolicy::default()
    };

    // Direct non-blackout writes must be denied when allow_lighting == false.
    let lifx = LifxBackend::new("LIFX", dst, [0; 6]);
    let govee = GoveeLanBackend::new("Govee", dst);
    let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
    assert!(lifx.send_rgb_with_policy(&tx, [255, 0, 0], 0, &revoked).is_err());
    assert!(govee.send_rgb_with_policy(&tx, [255, 0, 0], &revoked).is_err());

    // Explicit blackout via blackout_with_policy must succeed even when allow_lighting == false.
    assert!(lifx.blackout_with_policy(&tx, &revoked).is_ok());
    assert!(govee.blackout_with_policy(&tx, &revoked).is_ok());

    // UniversalRuntime::blackout_all_sinks_with_budget across ArtNet, WLED, LIFX, and Govee.
    let mut rt = UniversalRuntime::new(neuron::engine::Engine::new(Vec::new()));
    rt.add_sink(DeskLightingSink::ArtNet {
        backend: Box::new(ArtNetBackend::try_new("ArtNet0", dst, 0, ZoneGeometry::Single).expect("u0")),
        socket: UdpSocket::bind("127.0.0.1:0").expect("s1"),
    });
    rt.add_sink(DeskLightingSink::Wled {
        backend: Box::new(WledBackend::new("WLED", dst, ZoneGeometry::Single, WledProtocol::Ddp)),
        socket: UdpSocket::bind("127.0.0.1:0").expect("s2"),
    });
    rt.add_sink(DeskLightingSink::Lifx {
        backend: Box::new(LifxBackend::new("LIFX", dst, [0; 6])),
        socket: UdpSocket::bind("127.0.0.1:0").expect("s3"),
    });
    rt.add_sink(DeskLightingSink::Govee {
        backend: Box::new(GoveeLanBackend::new("Govee", dst)),
        socket: UdpSocket::bind("127.0.0.1:0").expect("s4"),
    });
    let report = rt.blackout_all_sinks_with_budget(std::time::Duration::from_secs(2), false);
    assert_eq!(report.confirmed, 4, "all 4 LAN sinks must confirm blackout: {:?}", report.failed);
    assert!(report.failed.is_empty());
}

#[test]
fn lan_addr_validator_and_toml_vid_wildcard_invariants() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
    use neuron::ambient_workplace::{parse_workplace_policy_toml, validate_lan_socket_addr};

    // Allowed: loopback, RFC 1918, IPv6 loopback, ULA, scoped link-local
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)).is_ok());
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 9123)).is_ok());
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 1883)).is_ok());
    assert!(validate_lan_socket_addr(SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        9123,
        0,
        2,
    ))).is_ok());

    // Rejected: port 0, public IP, AWS metadata, broadcast, multicast, unscoped fe80::
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).is_err());
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 80)).is_err());
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 80)).is_err());
    assert!(validate_lan_socket_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), 6454)).is_err());
    assert!(validate_lan_socket_addr(SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        9123,
        0,
        0,
    ))).is_err());

    // vid_allowlist = ["*"] must be rejected rather than silently becoming deny-all.
    assert!(parse_workplace_policy_toml("vid_allowlist = [\"*\"]\n").is_err());
    assert!(parse_workplace_policy_toml("vid_allowlist = \"*\"\n").is_ok());
}

#[test]
fn dualsense_input_and_protocol_hardening_regressions() {
    use neuron::dualsense::{parse_bt_input_report, parse_usb_input_report};
    use neuron::hid_pos_scanner::PosScanAssembler;
    use neuron::mcu_surface::{encode_channel_led_checked, McuChannelButton, McuLedState};
    use neuron::osc::decode_osc_packet;
    use neuron::pos_rhythm_scales::{parse_usb_scale_report, ScaleUnit};
    use neuron::sim_telemetry::decode_forza_packet;
    use neuron::universal_bridge::{project_to_triggers, UniversalInputEvent, PAGE_DUALSENSE};
    use neuron::uvc_camera::{CameraControl, CameraPreset};

    // DualSense USB (0x01) & BT (0x31) input decoding + bridge projection
    let mut usb = [0u8; 64];
    usb[0] = 0x01;
    usb[1] = 128; // lx
    usb[2] = 127; // ly
    usb[8] = 0x28; // Cross (bit 1 of face nibble -> 0x20) + dpad released (8)
    usb[53] = 0x17; // charging (1), level 7 -> 75%
    let ds = parse_usb_input_report(&usb).expect("usb input");
    assert_eq!(ds.lx, 128);
    assert_eq!(ds.dpad, 8);
    assert_eq!(ds.buttons & 0x02, 0x02);
    assert!(ds.charging);
    assert_eq!(ds.battery_percent, 75);
    let mut bt = [0u8; 78];
    bt[0] = 0x31;
    bt[2..65].copy_from_slice(&usb[1..64]);
    assert_eq!(parse_bt_input_report(&bt), Some(ds));
    let trigs = project_to_triggers(&UniversalInputEvent::DualSenseButtons { button_mask: ds.buttons }, None);
    assert_eq!(trigs.len(), 1);
    assert!(matches!(trigs[0], neuron::engine::Trigger::Input { page: PAGE_DUALSENSE, usage: 1, .. }));

    // HID POS scanner AIM-header inclusive length (n = 8 = 3 AIM + 5 barcode, zero-padded)
    let mut asm = PosScanAssembler::default();
    let mut rpt = [0u8; 65];
    rpt[0] = 0x02;
    rpt[1] = 8; // includes 3B "]C1" + "12345"
    rpt[2..10].copy_from_slice(b"]C112345");
    let scan = asm.push_report(&rpt).expect("barcode");
    assert_eq!(scan.payload.as_str(), "12345");

    // Forza telemetry rejects NaN/Inf
    let mut forza = [0u8; 323];
    forza[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(decode_forza_packet(&forza).is_none());

    // OSC rejects NaN float
    let mut osc_nan = Vec::new();
    osc_nan.extend_from_slice(b"/x\0\0,f\0\0");
    osc_nan.extend_from_slice(&f32::NAN.to_be_bytes());
    assert!(decode_osc_packet(&osc_nan).is_err());

    // UVC preset rejects contradictory ExposureAuto=3 + ExposureAbsolute
    let bad_preset = CameraPreset::new(
        "bad",
        vec![
            (CameraControl::ExposureAuto, 3),
            (CameraControl::ExposureAbsolute, 166),
        ],
    );
    assert!(bad_preset.ordered_writes_checked().is_err());

    // ScaleUnit::TroyOunce converts to grams
    let scale_rpt = [0x03, 0x04, 0x0A, 0x00, 0x01, 0x00]; // 1 troy oz
    let reading = parse_usb_scale_report(&scale_rpt).expect("troy oz");
    assert_eq!(reading.unit, ScaleUnit::TroyOunce);
    assert!((reading.grams.expect("grams") - 31.103_476_8).abs() < 1e-6);

    // MCU channel LED checked rejects master channel 8
    assert!(encode_channel_led_checked(8, McuChannelButton::Mute, McuLedState::Solid).is_none());
    assert!(encode_channel_led_checked(7, McuChannelButton::Mute, McuLedState::Solid).is_some());
}


#[test]
fn amazon_keyboard_rgb_protocols_and_redteam_regressions() {
    use neuron::ambient_workplace::AccessibilityPrefs;
    use neuron::ble_hid::{is_known_wireless_dongle, PhysicalUnitResolver, TransportLink, TransportLinkKind};
    use neuron::budget_peripherals::{
        build_bragi_rgb_packets, build_bragi_set_mode, build_steelseries_apex_per_key_packet,
        build_steelseries_zone_rgb_packet,
    };
    use neuron::facet::ZoneGeometry;
    use neuron::hall_effect::{
        encode_wooting_direct_matrix_packets, encode_wooting_reset_all_rgb,
        encode_wooting_single_key_rgb, rgb888_to_rgb565,
    };
    use neuron::oem_rgb::{
        classify_oem_rgb, encode_asus_aura_apply, encode_asus_aura_direct_rgb,
        encode_evision_per_key_frames, encode_hyperx_alloy_direct_frames,
        encode_legion7_per_key_frame, encode_legion7_restore_firmware,
        encode_rk_per_key_rgb_packets, OemRgbFamily, VID_EVISION, VID_KINGSTON_HYPERX,
        VID_SINOWEALTH_RK,
    };
    use neuron::open_desk::AccessibilityLightingGuard;
    use neuron::zone_resample::{resample_canvas_to_zone, ResamplePlan};

    // 1. Wooting RGB565 + single-key + 4x65B direct matrix + reset-all
    assert_eq!(rgb888_to_rgb565(255, 0, 0), 0xF800);
    assert_eq!(rgb888_to_rgb565(0, 255, 0), 0x07E0);
    assert_eq!(rgb888_to_rgb565(0, 0, 255), 0x001F);
    let w_single = encode_wooting_single_key_rgb(1, 2, [255, 0, 0]);
    assert_eq!(&w_single[..6], &[0x00, 0xD0, 0xDA, 0x1E, 1, 2]);
    assert_eq!(encode_wooting_reset_all_rgb()[3], 0x1F);
    let w_mat = encode_wooting_direct_matrix_packets(&[[255, 0, 0]; 126]);
    assert_eq!(&w_mat[0][1..4], &[0xD0, 0xDA, 0x0B]);

    // 2. Corsair Bragi & SteelSeries Apex/Prism direct RGB
    assert_eq!(build_bragi_set_mode(true)[4], 0x02);
    assert_eq!(build_bragi_set_mode(false)[4], 0x01);
    let bragi_pkts = build_bragi_rgb_packets(&[[10, 20, 30]; 30]);
    assert_eq!(bragi_pkts.len(), 2); // 90B -> 56B in p0 + 34B in p1
    assert_eq!(bragi_pkts[0][1], 0x06);
    assert_eq!(bragi_pkts[1][1], 0x07);
    let ss_pk = build_steelseries_apex_per_key_packet(&[(4, [255, 128, 0])]);
    assert_eq!(&ss_pk[1..7], &[0x21, 1, 4, 255, 128, 0]);
    let ss_z = build_steelseries_zone_rgb_packet(2, [0, 255, 64]);
    assert_eq!(&ss_z[1..6], &[0x22, 2, 0, 255, 64]);

    // 3. EVision/Redragon, HyperX Alloy, ASUS Aura, Legion 7, Royal Kludge
    assert_eq!(classify_oem_rgb(VID_EVISION, 0x5004), Some(OemRgbFamily::EvisionPerKey));
    assert_eq!(classify_oem_rgb(VID_KINGSTON_HYPERX, 0x16E5), Some(OemRgbFamily::HyperXAlloy));
    assert_eq!(classify_oem_rgb(VID_SINOWEALTH_RK, 0x0049), Some(OemRgbFamily::RoyalKludge));
    let ev = encode_evision_per_key_frames(&[[1, 2, 3]; 20]);
    assert_eq!(ev.len(), 2);
    assert_eq!(ev[0][0], 0x04);
    assert_eq!(ev[0][3], 0x11);
    let hx = encode_hyperx_alloy_direct_frames(&[[255, 0, 0]; 84]);
    assert_eq!(&hx[0][1..3], &[0x04, 0xF2]);
    assert_eq!(&hx[1][1..4], &[255, 0, 0]);
    assert_eq!(&encode_asus_aura_direct_rgb(0, [10, 20, 30])[..7], &[0x5D, 0xB3, 0, 0, 10, 20, 30]);
    assert_eq!(&encode_asus_aura_apply()[..2], &[0x5D, 0xB5]);
    let l7 = encode_legion7_per_key_frame(&[(7, [1, 2, 3])]);
    assert_eq!(&l7[..3], &[0x07, 0xB2, 1]);
    assert_eq!(&encode_legion7_restore_firmware()[..2], &[0x07, 0xB1]);
    let rk = encode_rk_per_key_rgb_packets(&[[9, 8, 7]; 25]);
    assert_eq!(rk.len(), 2);
    assert_eq!(&rk[0][..4], &[0x0A, 2, 1, 0x01]);

    // 4. Spatial3D vertical bar (bounds_um.0 == 0) no longer drops to empty
    let geom = ZoneGeometry::Spatial3D {
        positions_um: vec![(0, 0, 0), (0, 50_000, 0), (0, 100_000, 0)],
        bounds_um: (0, 100_000, 0),
    };
    let canvas = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
    let out = resample_canvas_to_zone(&canvas, 2, 2, &geom);
    assert_eq!(out.len(), 3);
    let plan = ResamplePlan::compile(2, 2, &geom);
    let mut plan_out = Vec::new();
    plan.apply(&canvas, &mut plan_out);
    assert_eq!(plan_out.len(), 3);

    // 5. Spatial checkerboard strobe with constant global mean is caught by AccessibilityLightingGuard
    let mut guard = AccessibilityLightingGuard::default();
    let prefs = AccessibilityPrefs::default();
    let mut blocked_count = 0usize;
    for step in 0..10u64 {
        let mut frame = if step % 2 == 0 {
            vec![[255, 255, 255], [0, 0, 0], [255, 255, 255], [0, 0, 0]]
        } else {
            vec![[0, 0, 0], [255, 255, 255], [0, 0, 0], [255, 255, 255]]
        };
        guard.filter_frame(&mut frame, prefs, step * 50);
        if step > 0 && frame[0] == frame[1] {
            blocked_count += 1;
        }
    }
    assert!(blocked_count >= 3, "spatial checkerboard strobe must be throttled, blocked={blocked_count}");

    // 6. Placeholder serial denylist & non-Logitech 2.4 GHz dongle classification
    for placeholder in ["SN0001", "Keychron", "20240101"] {
        let links = vec![
            TransportLink {
                kind: TransportLinkKind::WiredUsb,
                os_unit_key: "usb:1-1".into(),
                vid: 0x3434,
                pid: 0x0101,
                serial: Some(placeholder.into()),
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
            TransportLink {
                kind: TransportLinkKind::WiredUsb,
                os_unit_key: "usb:1-2".into(),
                vid: 0x3434,
                pid: 0x0101,
                serial: Some(placeholder.into()),
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
        ];
        assert_eq!(
            PhysicalUnitResolver::resolve(&links).len(),
            2,
            "placeholder serial '{placeholder}' must not merge two distinct keyboards"
        );
    }
    assert!(is_known_wireless_dongle(0x1532, 0x00B3));
    assert!(is_known_wireless_dongle(0x1B1C, 0x1B7A));
    assert!(is_known_wireless_dongle(0x3434, 0xD030));
    assert!(!is_known_wireless_dongle(0x1532, 0x0266));
}


#[test]
fn uvc_xu_descriptor_discovery_and_vendor_payloads() {
    use neuron::desk_hardware::crc16_usb;
    use neuron::uvc_camera::{
        encode_dell_wb7022_fov, encode_elgato_facecam_noise_reduction,
        encode_elgato_facecam_shutter, encode_insta360_ai_tracking, encode_kiyo_pro_hdr,
        encode_logitech_brio_fov, encode_logitech_brio_show_mode, encode_obsbot_ch1_frame,
        encode_obsbot_ch2_ai_mode, find_xu_unit_id, LogitechBrioFov, XU_GUID_LOGITECH_BRIO,
    };

    // Synthetic USB config descriptor:
    // 1. Audio/vendor decoy interface (class 0x01, subclass 0x01) with identical GUID (bUnitID 0x77) MUST be ignored.
    // 2. Real VideoControl interface (class 0x0E, subclass 0x01) with bUnitID 0x09 MUST match.
    let mut desc = vec![0x09, 0x02, 0x50, 0x00, 0x02, 0x01, 0x00, 0x80, 0xFA];
    // Decoy Audio interface
    desc.extend_from_slice(&[0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00]);
    desc.extend_from_slice(&[24, 0x24, 0x06, 0x77]);
    desc.extend_from_slice(&XU_GUID_LOGITECH_BRIO);
    desc.extend_from_slice(&[0x0D, 0x01, 0x01, 0x00]);
    assert_eq!(find_xu_unit_id(&desc, &XU_GUID_LOGITECH_BRIO), None, "must ignore non-VideoControl interface");
    // Real VideoControl interface
    desc.extend_from_slice(&[0x09, 0x04, 0x01, 0x00, 0x01, 0x0E, 0x01, 0x00, 0x00]);
    desc.extend_from_slice(&[24, 0x24, 0x06, 0x09]);
    desc.extend_from_slice(&XU_GUID_LOGITECH_BRIO);
    desc.extend_from_slice(&[0x0D, 0x01, 0x01, 0x00]);
    assert_eq!(find_xu_unit_id(&desc, &XU_GUID_LOGITECH_BRIO), Some(0x09));

    assert_eq!(encode_logitech_brio_fov(LogitechBrioFov::Narrow65), (0x05, [0x02]));
    assert_eq!(encode_logitech_brio_show_mode(true), (0x0D, [0x01]));
    assert_eq!(encode_elgato_facecam_shutter(60), (20, 333u32.to_le_bytes()));
    assert_eq!(encode_elgato_facecam_noise_reduction(true), (18, [0x01]));
    assert_eq!(encode_insta360_ai_tracking(true), (0x02, [0x01]));
    assert_eq!(encode_kiyo_pro_hdr(true), [0xFF, 0x02, 0x01, 0, 0, 0, 0, 0]);
    assert_eq!(encode_dell_wb7022_fov(78), [0xFF, 0x10, 0x01, 78, 0, 0, 0, 0]);

    // OBSBOT Channel 1 frame: verify exact header & body CRC-16/USB
    let frame = encode_obsbot_ch1_frame(7, 0x02, 0xC2A0, &1u32.to_le_bytes());
    assert_eq!(frame[0], 0xAA);
    assert_eq!(frame[1], 0x25);
    let mut hdr_zero = [0u8; 12];
    hdr_zero.copy_from_slice(&frame[0..12]);
    hdr_zero[6] = 0;
    hdr_zero[7] = 0;
    assert_eq!(u16::from_le_bytes([frame[6], frame[7]]), crc16_usb(&hdr_zero));
    assert_eq!(encode_obsbot_ch2_ai_mode(2)[..4], [0x16, 0x02, 0x02, 0x00]);
}
