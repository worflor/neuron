// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! End-to-end integration and proptest fuzz harness for fringe & niche peripherals on Neuron's
//! universal hardware spine (`fringe_hid`, `wled`, `opentrack`, `status_beacon`, `dualsense`,
//! `streamdeck`, `router`, and `hidraw` quirk wiring).

use std::sync::{Arc, Mutex};

use anyhow::Result;
use proptest::prelude::*;

use neuron::ble_hid::{TransportLink, TransportLinkKind};
use neuron::dualsense::{
    build_bt_output_report, dualsense_bt_crc32, DualSenseOutputState, TriggerEffect,
    PID_DUALSENSE, VID_SONY,
};
use neuron::fringe_hid::{
    apply_descriptor_quirks, PloverStenoTracker, SpaceMouseConfig, SpaceMouseState,
    USAGE_MULTI_AXIS_CONTROLLER, USAGE_PAGE_GENERIC_DESKTOP, USAGE_PAGE_PLOVER_STENO,
    USAGE_PAGE_SENSORS, USAGE_PLOVER_STENO, USAGE_RADIAL_CONTROLLER, USAGE_SENSOR_AMBIENT_LIGHT,
    VID_ELECOM, VID_LOGITECH_3DCONNEXION,
};
use neuron::opentrack::{OpenTrackTracker, OpenTrackTriggerConfig};
use neuron::router::{
    classify_candidate, CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter,
};
use neuron::status_beacon::{
    kuando_solid_rgb, PID_BLINK1, PID_KUANDO_OMEGA_A, PID_LUXAFOR_FLAG, VID_BLINK1, VID_KUANDO,
    VID_LUXAFOR,
};
use neuron::streamdeck::{
    decode_input_report, StreamDeckGen, StreamDeckInput, StreamDeckModel, VID_ELGATO,
};
use neuron::transport::hid_schema::CompiledReportMap;
use neuron::transport::Transport;
use neuron::wled::{build_ddp_packets, build_drgb_packet, WLED_DRGB_MAX_LEDS};

#[derive(Clone, Default)]
struct RecordingTransport {
    outputs: Arc<Mutex<Vec<Vec<u8>>>>,
    features: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Transport for RecordingTransport {
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        if let Ok(mut guard) = self.features.lock() {
            guard.push(buf.to_vec());
        }
        Ok(())
    }
    fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> {
        Ok(0)
    }
    fn write_output(&self, buf: &[u8]) -> Result<()> {
        if let Ok(mut guard) = self.outputs.lock() {
            guard.push(buf.to_vec());
        }
        Ok(())
    }
    fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
        Ok(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn make_candidate(
    kind: TransportLinkKind,
    key: &str,
    vid: u16,
    pid: u16,
    usage_page: u16,
    usage: u16,
    input_len: u16,
    output_len: u16,
    feature_len: u16,
    report_map: Option<CompiledReportMap>,
) -> CandidateEndpoint {
    CandidateEndpoint {
        link: TransportLink {
            kind,
            os_unit_key: key.to_string(),
            vid,
            pid,
            serial: None,
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        },
        name: Some(key.to_string()),
        device_path: None,
        report_map: report_map.map(std::sync::Arc::new),
        hid_meta: None,
        usage_page,
        usage,
        input_len,
        output_len,
        feature_len,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    }
}

#[test]
fn router_gates_composite_sibling_interfaces_and_attaches_backends() {
    // DualSense Gamepad interface (control) vs DualSense Audio/Consumer sibling interface
    let ds_gamepad = make_candidate(
        TransportLinkKind::WiredUsb,
        "ds-gamepad",
        VID_SONY,
        PID_DUALSENSE,
        USAGE_PAGE_GENERIC_DESKTOP,
        0x05,
        64,
        63,
        0,
        None,
    );
    let ds_audio_sibling = make_candidate(
        TransportLinkKind::WiredUsb,
        "ds-audio",
        VID_SONY,
        PID_DUALSENSE,
        0x000C, // Consumer Control (audio mute/vol), NOT gamepad control
        0x01,
        4,
        0,
        0,
        None,
    );
    assert!(classify_candidate(&ds_gamepad).contains(&DescriptorProbeHint::DualSense));
    assert!(!classify_candidate(&ds_audio_sibling).contains(&DescriptorProbeHint::DualSense));

    // Stream Deck Plus XL + blink(1) + Plover HID + SpaceMouse + Radial + Sensor
    let sd_plus_xl = make_candidate(
        TransportLinkKind::WiredUsb,
        "sd-plus-xl",
        VID_ELGATO,
        0x00C6,
        0x000C,
        0x01,
        512,
        1024,
        32,
        None,
    );
    let blink1 = make_candidate(
        TransportLinkKind::WiredUsb,
        "blink1",
        VID_BLINK1,
        PID_BLINK1,
        0xFF00,
        0x01,
        0,
        0,
        9,
        None,
    );
    let plover = make_candidate(
        TransportLinkKind::Bluetooth,
        "plover-ble",
        0x1234,
        0x5678,
        USAGE_PAGE_PLOVER_STENO,
        USAGE_PLOVER_STENO,
        9,
        0,
        0,
        None,
    );
    let spacemouse = make_candidate(
        TransportLinkKind::WiredUsb,
        "spacemouse",
        VID_LOGITECH_3DCONNEXION,
        0xC626,
        USAGE_PAGE_GENERIC_DESKTOP,
        USAGE_MULTI_AXIS_CONTROLLER,
        7,
        2,
        0,
        None,
    );
    let dial = make_candidate(
        TransportLinkKind::Bluetooth,
        "surface-dial",
        0x045E,
        0x091B,
        USAGE_PAGE_GENERIC_DESKTOP,
        USAGE_RADIAL_CONTROLLER,
        4,
        0,
        0,
        None,
    );
    let als = make_candidate(
        TransportLinkKind::WiredUsb,
        "laptop-als",
        0x8087,
        0x0001,
        USAGE_PAGE_SENSORS,
        USAGE_SENSOR_AMBIENT_LIGHT,
        8,
        0,
        0,
        None,
    );

    let candidates = vec![
        ds_gamepad,
        ds_audio_sibling,
        sd_plus_xl,
        blink1,
        plover,
        spacemouse,
        dial,
        als,
    ];
    let probed = UniversalDeviceRouter::route(&candidates, |c, hints| {
        UniversalDeviceRouter::open_live_backend(c, hints, |_| {
            Some(Box::new(RecordingTransport::default()))
        })
    });

    let find = |key: &str| probed.iter().find(|p| p.unit.active_link.os_unit_key == key);
    assert_eq!(find("ds-gamepad").map(|p| p.backend.describe().dialect), Some("dualsense"));
    assert_eq!(find("ds-audio").map(|p| p.backend.describe().dialect), Some("hid-generic"));
    assert_eq!(find("sd-plus-xl").map(|p| p.backend.describe().dialect), Some("streamdeck"));
    assert_eq!(find("blink1").map(|p| p.backend.describe().dialect), Some("beacon-blink1"));
    assert!(find("plover-ble").is_some_and(|p| p.hints.contains(&DescriptorProbeHint::PloverSteno)));
    assert!(find("spacemouse").is_some_and(|p| p.hints.contains(&DescriptorProbeHint::MultiAxis)));
    assert!(find("surface-dial").is_some_and(|p| p.hints.contains(&DescriptorProbeHint::RadialController)));
    assert!(find("laptop-als").is_some_and(|p| p.hints.contains(&DescriptorProbeHint::HidSensor)));
}

#[test]
fn router_attaches_luxafor_and_kuando_beacons() {
    let lux = make_candidate(
        TransportLinkKind::WiredUsb,
        "luxafor",
        VID_LUXAFOR,
        PID_LUXAFOR_FLAG,
        0xFF00,
        0x01,
        0,
        9,
        0,
        None,
    );
    let kuando = make_candidate(
        TransportLinkKind::WiredUsb,
        "kuando",
        VID_KUANDO,
        PID_KUANDO_OMEGA_A,
        0xFF00,
        0x01,
        0,
        65,
        0,
        None,
    );
    let probed = UniversalDeviceRouter::route(&[lux, kuando], |c, hints| {
        UniversalDeviceRouter::open_live_backend(c, hints, |_| {
            Some(Box::new(RecordingTransport::default()))
        })
    });
    assert_eq!(probed.len(), 2);
    assert!(probed.iter().any(|p| p.backend.describe().dialect == "beacon-luxafor"));
    assert!(probed.iter().any(|p| p.backend.describe().dialect == "beacon-kuando"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn fuzz_descriptor_quirks_never_panics(
        vid in prop_oneof![Just(VID_LOGITECH_3DCONNEXION), Just(VID_ELECOM), any::<u16>()],
        pid in prop_oneof![Just(0xC626u16), Just(0x010Cu16), any::<u16>()],
        raw in proptest::collection::vec(any::<u8>(), 0..128),
    ) {
        let patched = apply_descriptor_quirks(vid, pid, &raw);
        prop_assert_eq!(patched.len(), raw.len());
    }

    #[test]
    fn fuzz_spacemouse_and_plover_never_panic(
        report in proptest::collection::vec(any::<u8>(), 0..32),
        deadzone in any::<i16>(),
    ) {
        let mut sm = SpaceMouseState::default();
        let _ = sm.apply_report(&report, SpaceMouseConfig { deadzone, axis_scale: 350.0 });
        for axis in [sm.tx, sm.ty, sm.tz, sm.rx, sm.ry, sm.rz] {
            prop_assert!(axis.is_finite());
            prop_assert!((-1.0..=1.0).contains(&axis));
        }

        let mut plover = PloverStenoTracker::new();
        let _ = plover.apply_report(&report);
    }

    #[test]
    fn fuzz_opentrack_never_poisons_state(
        p1 in proptest::collection::vec(any::<u8>(), 48..=48),
        p2 in proptest::collection::vec(any::<u8>(), 48..=48),
    ) {
        let mut tracker = OpenTrackTracker::try_new(OpenTrackTriggerConfig::default())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let _ = tracker.apply_packet(&p1);
        let _ = tracker.apply_packet(&p2);
        if let Some(cur) = tracker.current_pose() {
            prop_assert!(cur.x_cm.is_finite() && cur.y_cm.is_finite() && cur.z_cm.is_finite());
            prop_assert!(cur.yaw_deg.is_finite() && cur.pitch_deg.is_finite() && cur.roll_deg.is_finite());
        }
    }

    #[test]
    fn fuzz_wled_never_emits_255_timeout_and_sets_push(
        n in 0usize..600,
        timeout in any::<u8>(),
        seq in any::<u8>(),
    ) {
        let pixels = vec![[1u8, 2, 3]; n];
        let ddp = build_ddp_packets(&pixels, seq);
        prop_assert!(!ddp.is_empty());
        if let Some(last) = ddp.last() {
            prop_assert_eq!(last[0] & 0x01, 0x01); // PUSH set on last chunk
        }
        let drgb = build_drgb_packet(&pixels, timeout);
        if n == 0 {
            prop_assert!(drgb.is_empty());
        } else {
            prop_assert!(drgb[1] >= 1 && drgb[1] <= 254);
            prop_assert!(drgb.len() <= 2 + WLED_DRGB_MAX_LEDS * 3);
        }
    }

    #[test]
    fn fuzz_dualsense_bt_crc_and_kuando_checksum_always_valid(
        r in any::<u8>(),
        g in any::<u8>(),
        b in any::<u8>(),
        seq in any::<u8>(),
        pos in any::<u8>(),
        strength in any::<u8>(),
    ) {
        let st = DualSenseOutputState {
            rumble: Some((r, g)),
            right_trigger: Some(TriggerEffect::Feedback { position: pos, strength }),
            lightbar_rgb: Some([r, g, b]),
            ..DualSenseOutputState::default()
        };
        let bt = build_bt_output_report(st, seq);
        let expected_crc = dualsense_bt_crc32(&bt[..74]);
        prop_assert_eq!(&bt[74..78], &expected_crc.to_le_bytes());

        let ku = kuando_solid_rgb(r, g, b);
        let sum: u16 = ku[1..63].iter().fold(0u16, |a, &x| a.wrapping_add(u16::from(x)));
        prop_assert_eq!(u16::from_be_bytes([ku[63], ku[64]]), sum);
        prop_assert!(ku[3] <= 100 && ku[4] <= 100 && ku[5] <= 100);
    }

    #[test]
    fn fuzz_streamdeck_decode_rejects_non_0x01_and_never_panics(
        report in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        for (model, gen) in [
            (StreamDeckModel::Original, StreamDeckGen::Gen1Original),
            (StreamDeckModel::Mini, StreamDeckGen::Gen1Mini),
            (StreamDeckModel::Mk2, StreamDeckGen::Gen2),
            (StreamDeckModel::Plus, StreamDeckGen::Gen2),
            (StreamDeckModel::PlusXl, StreamDeckGen::Gen2),
            (StreamDeckModel::Neo, StreamDeckGen::Gen2),
            (StreamDeckModel::Pedal, StreamDeckGen::Pedal),
        ] {
            let res = decode_input_report(model, gen, &report);
            if report.first().copied() != Some(0x01) {
                prop_assert_eq!(&res, &None);
            }
            if let Some(StreamDeckInput::DialTurn(d)) = res {
                prop_assert_eq!(d.len(), model.dial_count());
            }
        }
    }
}

#[test]
fn universal_bridge_dispatches_all_fringe_peripherals_through_single_engine_spine() {
    use neuron::action::Action;
    use neuron::engine::{Engine, Rule};
    use neuron::hall_effect::{AnalogEdgeEvent, AnalogKeySample, AnalogSwitchTracker};
    use neuron::facet::SwitchTuning;
    use neuron::tourbox::{decode_event_byte, TourBoxButton, TourBoxEvent};
    use neuron::universal_bridge::{
        project_to_triggers, UniversalInputEvent, PAGE_HALL_EFFECT, PAGE_OPENTRACK,
        PAGE_STREAMDECK, PAGE_TOURBOX,
    };

    let rules = vec![
        Rule::new(
            neuron::engine::Trigger::Input { page: PAGE_TOURBOX, usage: TourBoxButton::Tall as u16, pid: None },
            Action::Noop,
        ),
        Rule::new(
            neuron::engine::Trigger::Input { page: PAGE_STREAMDECK, usage: 0x0205, pid: None }, // Plus XL dial 6 CW!
            Action::Noop,
        ),
        Rule::new(
            neuron::engine::Trigger::Input { page: PAGE_HALL_EFFECT, usage: 0x001A, pid: None },
            Action::Noop,
        ),
        Rule::new(
            neuron::engine::Trigger::Input { page: PAGE_OPENTRACK, usage: 0x0003, pid: None },
            Action::Noop,
        ),
    ];
    let engine = Engine::from_rules(rules);

    // 1. TourBox Tall button byte 0x00 -> Engine match
    let tb_ev = decode_event_byte(0x00).unwrap_or(TourBoxEvent::Button { button: TourBoxButton::C1, pressed: false });
    let tb_triggers = project_to_triggers(&UniversalInputEvent::TourBox(tb_ev), None);
    assert_eq!(tb_triggers.len(), 1);
    assert_eq!(engine.resolve(&tb_triggers[0]).len(), 1);

    // 2. Stream Deck Plus XL dial 6 CW -> Engine match
    let sd_triggers = project_to_triggers(
        &UniversalInputEvent::StreamDeck(Box::new(StreamDeckInput::DialTurn(vec![0, 0, 0, 0, 0, 1]))),
        None,
    );
    assert_eq!(sd_triggers.len(), 1);
    assert_eq!(engine.resolve(&sd_triggers[0]).len(), 1);

    // 3. Wooting/Keychron HE Rapid-Trigger press -> Engine match
    let mut rt = AnalogSwitchTracker::new(SwitchTuning {
        actuation_um: Some(1200),
        rapid_trigger_press_um: Some(400),
        rapid_trigger_release_um: Some(400),
        socd: None,
    });
    let edges = rt.update(&[AnalogKeySample {
        scancode: 0x001A,
        matrix_pos: Some((1, 2)),
        travel: 0.45,
        firmware_actuated: Some(true),
    }]);
    assert_eq!(edges, vec![AnalogEdgeEvent { scancode: 0x001A, pressed: true }]);
    let he_triggers = project_to_triggers(&UniversalInputEvent::HallEffect(edges[0]), None);
    assert_eq!(engine.resolve(&he_triggers[0]).len(), 1);
}

#[test]
fn hall_effect_and_tourbox_fuzz_invariants() {
    use neuron::hall_effect::{decode_wooting_analog_v1, decode_wooting_analog_v2};
    use neuron::tourbox::{decode_packet, is_valid_unlock_reply, TOURBOX_UNLOCK_CMD};
    assert_eq!(TOURBOX_UNLOCK_CMD.len(), 8);
    let mut reply = [0u8; 26];
    reply[0] = 0x07;
    assert!(is_valid_unlock_reply(&reply));
    assert!(decode_packet(&reply).is_empty());
    assert!(decode_wooting_analog_v1(&[0x00, 0x00, 0xFF]).is_empty());
    assert_eq!(decode_wooting_analog_v2(&[0xFF, 0x00, 0xFF, 0xFF]).first().map(|s| s.scancode), Some(0x0F00));
    assert!(decode_wooting_analog_v2(&[0x00, 0x00, 0x00, 0x00]).is_empty());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn fuzz_zone_resample_constant_field_corners_and_oom_cap(
        r in 1usize..12,
        c in 1usize..12,
        color in any::<[u8; 3]>(),
        u in prop_oneof![any::<f32>(), Just(f32::NAN), Just(f32::INFINITY), Just(f32::NEG_INFINITY)],
        v in prop_oneof![any::<f32>(), Just(f32::NAN), Just(f32::INFINITY), Just(f32::NEG_INFINITY)],
    ) {
        use neuron::facet::ZoneGeometry;
        use neuron::zone_resample::{resample_canvas_to_zone, sample_bilinear};

        let solid = vec![color; r * c];
        prop_assert_eq!(sample_bilinear(&solid, r, c, u, v), color);
        prop_assert_eq!(sample_bilinear(&solid, r, c, 0.0, 0.0), color);
        prop_assert_eq!(sample_bilinear(&solid, r, c, 1.0, 1.0), color);

        // OOM bomb Matrix(65535 x 65535) must safely return empty without aborting
        let oom = resample_canvas_to_zone(&solid, r, c, &ZoneGeometry::Matrix { rows: u16::MAX, cols: u16::MAX });
        prop_assert!(oom.is_empty());

        // Spatial3D with non-positive bounds must return empty
        let bad_3d = resample_canvas_to_zone(
            &solid,
            r,
            c,
            &ZoneGeometry::Spatial3D { positions_um: vec![(10, 10, 0)], bounds_um: (0, -5, 10) },
        );
        prop_assert!(bad_3d.is_empty());
    }

    #[test]
    fn fuzz_midi_parser_chunk_invariance_and_sysex_framing(
        bytes in proptest::collection::vec(any::<u8>(), 0..256),
        split_at in 0usize..256,
    ) {
        use neuron::midi::{launchpad_x_grid_to_pad, launchpad_x_pad_to_grid, MidiMessage, MidiStreamParser, MAX_SYSEX_LEN};

        let mut p_bulk = MidiStreamParser::new();
        let bulk = p_bulk.push_bytes(&bytes);

        let cut = split_at.min(bytes.len());
        let mut p_split = MidiStreamParser::new();
        let mut split = p_split.push_bytes(&bytes[..cut]);
        split.extend(p_split.push_bytes(&bytes[cut..]));
        prop_assert_eq!(&bulk, &split);

        for msg in &bulk {
            if let MidiMessage::SysEx(v) = msg {
                prop_assert!(v.len() >= 2 && v.len() <= MAX_SYSEX_LEN);
                prop_assert_eq!(v[0], 0xF0);
                prop_assert_eq!(v[v.len() - 1], 0xF7);
                prop_assert!(v[1..v.len() - 1].iter().all(|&b| b < 0x80));
            }
        }

        // Launchpad X grid <-> pad bijection
        for row in 0..8u8 {
            for col in 0..8u8 {
                if let Some(pad) = launchpad_x_grid_to_pad(row, col) {
                    prop_assert_eq!(launchpad_x_pad_to_grid(pad), Some((row, col)));
                }
            }
        }
    }

    #[test]
    fn fuzz_artnet_header_even_length_and_universe_bounds(
        port_address in any::<u16>(),
        seq in any::<u8>(),
        dmx_len in 1usize..=512,
    ) {
        use neuron::artnet::build_artdmx_packet;
        let data = vec![0x5Au8; dmx_len];
        let res = build_artdmx_packet(port_address, seq, 0, &data);
        if port_address == 0 || port_address > 0x7FFF {
            prop_assert!(res.is_err());
        } else {
            let pkt = res.map_err(|e| TestCaseError::fail(e.to_string()))?;
            let wire_len = u16::from_be_bytes([pkt[16], pkt[17]]) as usize;
            prop_assert_eq!(wire_len % 2, 0);
            prop_assert!((2..=512).contains(&wire_len));
            prop_assert_eq!(pkt.len(), 18 + wire_len);
        }
    }

    #[test]
    fn fuzz_hall_effect_v1_v2_units_and_dos_cap(
        raw in proptest::collection::vec(any::<u8>(), 0..96),
        um in 100u16..=4000,
    ) {
        use neuron::hall_effect::{
            decode_wooting_analog_v1, decode_wooting_analog_v2, wooting_raw_to_um, wooting_um_to_raw,
        };
        for s in decode_wooting_analog_v1(&raw) {
            prop_assert!(s.scancode != 0);
            prop_assert!((0.0..=1.0).contains(&s.travel));
        }
        for s in decode_wooting_analog_v2(&raw) {
            prop_assert!(s.scancode != 0);
            prop_assert!((0.0..=1.0).contains(&s.travel));
        }
        let encoded = wooting_um_to_raw(um);
        let decoded = wooting_raw_to_um(encoded);
        prop_assert!(decoded.is_some_and(|d| d.abs_diff(um) <= 1));
    }

    #[test]
    fn fuzz_tourbox_packet_decoder_never_panics(
        buf in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        use neuron::tourbox::decode_packet;
        let events = decode_packet(&buf);
        if buf.starts_with(b"<!") || (buf.len() >= 20 && buf[0] == 0x07) {
            prop_assert!(events.is_empty());
        }
    }

    #[test]
    fn fuzz_streamdeck_key_image_bounds_prevent_wraparound(
        key_index in any::<u8>(),
    ) {
        use neuron::streamdeck::build_key_image_packets;
        let img = [0xAAu8; 32];
        let g1o = build_key_image_packets(StreamDeckGen::Gen1Original, key_index, &img);
        prop_assert_eq!(g1o.is_ok(), usize::from(key_index) < 15);
        let g1m = build_key_image_packets(StreamDeckGen::Gen1Mini, key_index, &img);
        prop_assert_eq!(g1m.is_ok(), usize::from(key_index) < 6);
    }

    #[test]
    fn fuzz_hid_sensor_tracker_hysteresis_and_nan_safety(
        samples in proptest::collection::vec(any::<f64>(), 0..64),
        presence in proptest::collection::vec(any::<bool>(), 0..32),
    ) {
        use neuron::fringe_hid::{HidSensorConfig, HidSensorEdge, HidSensorReading, HidSensorTracker};
        let mut tracker = HidSensorTracker::new(HidSensorConfig::default());
        let mut last_band = None;
        for lux in samples {
            if let Some(HidSensorEdge::AmbientBand(b)) = tracker.update(HidSensorReading::IlluminanceLux(lux)) {
                prop_assert!(lux.is_finite() && lux >= 0.0);
                prop_assert_ne!(last_band, Some(b));
                last_band = Some(b);
            }
        }
        let mut last_p = None;
        for p_val in presence {
            if let Some(HidSensorEdge::HumanPresence(cur)) = tracker.update(HidSensorReading::HumanPresence(p_val)) {
                prop_assert_ne!(last_p, Some(cur));
                last_p = Some(cur);
            }
        }
    }
}

#[test]
fn router_wooting_multi_collection_preserves_siblings_and_opens_hall_effect() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::hall_effect::{
        USAGE_PAGE_WOOTING_ANALOG_V1, USAGE_PAGE_WOOTING_ANALOG_V2, USAGE_PAGE_WOOTING_ARM_CFG,
        VID_WOOTING,
    };
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};

    let make_ep = |usage_page: u16| CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: VID_WOOTING,
            pid: 0x1310, // Wooting 60HE
            serial: Some("WOOT-60HE-01".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "usb-wooting-1".into(),
            os_battery: None,
        },
        name: Some("Wooting 60HE".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page,
        usage: 0x01,
        input_len: 64,
        output_len: 64,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };

    // Pass ARM config first, then V1, then V2 — router must deterministically pick V2 as primary
    // and preserve ARM config (0xFF55) and V1 (0xFF54) in sibling_endpoints.
    let candidates = vec![
        make_ep(USAGE_PAGE_WOOTING_ARM_CFG),
        make_ep(USAGE_PAGE_WOOTING_ANALOG_V1),
        make_ep(USAGE_PAGE_WOOTING_ANALOG_V2),
    ];

    struct NoopTransport;
    impl neuron::transport::Transport for NoopTransport {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> { Ok(0) }
    }
    let routed = UniversalDeviceRouter::route(&candidates, |c, hints| {
        UniversalDeviceRouter::open_live_backend(c, hints, |_| {
            Some(Box::new(NoopTransport))
        })
    });
    assert_eq!(routed.len(), 1);
    let dev = &routed[0];
    assert!(dev.hints.contains(&DescriptorProbeHint::HallEffect));
    let desc = dev.backend.describe();
    assert_eq!(desc.dialect, "hall-effect");
    assert!(desc.capabilities.contains(&"analog-travel"));
    assert!(dev.find_sibling_by_usage_page(USAGE_PAGE_WOOTING_ARM_CFG).is_some());
    assert!(dev.find_sibling_by_usage_page(USAGE_PAGE_WOOTING_ANALOG_V1).is_some());
}

#[test]
fn router_keychron_he_beats_via_when_probe_succeeds_and_falls_back_to_via_otherwise() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::hall_effect::{KEYCHRON_AMC_GET_VERSION, KEYCHRON_HE_PREFIX, VID_KEYCHRON};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::Transport;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct ScriptedRawHid {
        replies: RefCell<VecDeque<Vec<u8>>>,
    }
    impl Transport for ScriptedRawHid {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> {
            let Some(next) = self.replies.borrow_mut().pop_front() else {
                anyhow::bail!("timeout");
            };
            let n = next.len().min(buf.len());
            buf[..n].copy_from_slice(&next[..n]);
            Ok(n)
        }
    }

    let candidate = CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: VID_KEYCHRON,
            pid: 0x0B10, // Keychron Q1 HE
            serial: Some("KCH-Q1HE-1".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "usb-keychron-he".into(),
            os_battery: None,
        },
        name: Some("Keychron Q1 HE".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0xFF60,
        usage: 0x61,
        input_len: 33,
        output_len: 33,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };

    // Case 1: Board responds to Keychron HE AMC_GET_VERSION (0xA9 0x01) -> HallEffectBackend wins.
    let mut he_reply = vec![0u8; 32];
    he_reply[0] = KEYCHRON_HE_PREFIX;
    he_reply[1] = KEYCHRON_AMC_GET_VERSION;
    he_reply[2] = 4; // am_version = 4
    he_reply[31] = 0x45; // supports_bulk_travel = true

    let routed_he = UniversalDeviceRouter::route(std::slice::from_ref(&candidate), |c, hints| {
        assert!(hints.contains(&DescriptorProbeHint::HallEffect));
        assert!(hints.contains(&DescriptorProbeHint::ViaVial));
        let mut q = VecDeque::new();
        q.push_back(he_reply.clone());
        UniversalDeviceRouter::open_live_backend(c, hints, |_| {
            Some(Box::new(ScriptedRawHid { replies: RefCell::new(q) }))
        })
    });
    assert_eq!(routed_he.len(), 1);
    let desc_he = routed_he[0].backend.describe();
    assert_eq!(desc_he.dialect, "hall-effect");
    assert!(desc_he.capabilities.contains(&"switch-tuning"));
    assert!(desc_he.capabilities.contains(&"bulk-travel"));

    // Case 2: Non-HE QMK firmware returns 0xFF unhandled to 0xA9 0x01, then replies to VIA 0x01 -> ViaBackend wins.
    let mut unhandled = vec![0u8; 32];
    unhandled[0] = 0xFF;
    let mut via_ver = vec![0u8; 32];
    via_ver[0] = 0x01; // CMD_GET_PROTOCOL_VERSION
    via_ver[1] = 0x00;
    via_ver[2] = 0x0C; // VIA v12

    let routed_via = UniversalDeviceRouter::route(std::slice::from_ref(&candidate), |c, hints| {
        let mut q = VecDeque::new();
        q.push_back(unhandled.clone());
        q.push_back(via_ver.clone());
        UniversalDeviceRouter::open_live_backend(c, hints, |_| {
            Some(Box::new(ScriptedRawHid { replies: RefCell::new(q) }))
        })
    });
    assert_eq!(routed_via.len(), 1);
    assert_eq!(routed_via[0].backend.describe().dialect, "via");
}

#[test]
fn hid_sensor_tracker_suppresses_boundary_chatter_and_projects_onto_spine() {
    use neuron::engine::Trigger;
    use neuron::fringe_hid::{AmbientBand, HidSensorConfig, HidSensorEdge, HidSensorReading, HidSensorTracker};
    use neuron::universal_bridge::{project_to_triggers, UniversalInputEvent, PAGE_HID_SENSOR};

    let mut tracker = HidSensorTracker::new(HidSensorConfig::default()); // dark=20, bright=150, hyst=5
    assert_eq!(
        tracker.update(HidSensorReading::IlluminanceLux(10.0)),
        Some(HidSensorEdge::AmbientBand(AmbientBand::Dark))
    );
    // Jitter across 20.0 within hysteresis band (< 25.0) must not chatter
    assert_eq!(tracker.update(HidSensorReading::IlluminanceLux(19.5)), None);
    assert_eq!(tracker.update(HidSensorReading::IlluminanceLux(22.0)), None);
    assert_eq!(tracker.update(HidSensorReading::IlluminanceLux(24.9)), None);
    // Crossing >= 25.0 transitions cleanly to Dim
    let dim_edge = tracker.update(HidSensorReading::IlluminanceLux(25.0));
    assert_eq!(dim_edge, Some(HidSensorEdge::AmbientBand(AmbientBand::Dim)));
    assert_eq!(
        project_to_triggers(&UniversalInputEvent::HidSensorEdge(dim_edge.unwrap_or(HidSensorEdge::AmbientBand(AmbientBand::Dark))), None),
        vec![Trigger::Input { page: PAGE_HID_SENSOR, usage: 0x0011, pid: None }]
    );
    // Dropping back to 16.0 (> 15.0) stays Dim; dropping below 15.0 transitions to Dark
    assert_eq!(tracker.update(HidSensorReading::IlluminanceLux(16.0)), None);
    assert_eq!(
        tracker.update(HidSensorReading::IlluminanceLux(14.9)),
        Some(HidSensorEdge::AmbientBand(AmbientBand::Dark))
    );
}

#[test]
fn universal_session_tracks_sibling_hotplug_and_keeps_dual_bt_mice_distinct() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::hall_effect::{USAGE_PAGE_WOOTING_ANALOG_V2, USAGE_PAGE_WOOTING_ARM_CFG, VID_WOOTING};
    use neuron::router::{CandidateEndpoint, UniversalDeviceRouter, UniversalSession};

    let make_wooting = |usage_page: u16| CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: VID_WOOTING,
            pid: 0x1310,
            serial: Some("WOOT-SESS-1".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "usb-wooting-sess".into(),
            os_battery: None,
        },
        name: Some("Wooting 60HE".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page,
        usage: 0x01,
        input_len: 64,
        output_len: 64,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };

    let mut session = UniversalSession::default();
    let v2 = make_wooting(USAGE_PAGE_WOOTING_ANALOG_V2);
    let arm = make_wooting(USAGE_PAGE_WOOTING_ARM_CFG);

    // 1. Initial attach with only V2 analog
    let d1 = session.reconcile(std::slice::from_ref(&v2), |_, _| None);
    assert_eq!(d1.added.len(), 1);
    let key = &d1.added[0];
    assert!(session.sibling_endpoints(key).is_empty());

    // 2. Sibling 0xFF55 ARM config appears while active link stays unchanged -> refreshed!
    let d2 = session.reconcile(&[v2.clone(), arm], |_, _| None);
    assert!(d2.added.is_empty() && d2.promoted.is_empty());
    assert!(session.find_sibling_by_usage_page(key, USAGE_PAGE_WOOTING_ARM_CFG).is_some());

    // 3. Two distinct Bluetooth mice sharing os_unit_key with different bt_mac stay distinct
    let bt_mouse = |mac: &str| CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::Bluetooth,
            vid: 0x1532,
            pid: 0x00A7,
            serial: None,
            bt_mac: Some(mac.into()),
            pnp_id: None,
            os_unit_key: "uhid/0005:1532:00a7".into(),
            os_battery: None,
        },
        name: Some("BT Mouse".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x01,
        usage: 0x02,
        input_len: 8,
        output_len: 0,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let mice = [
        bt_mouse("AA:BB:CC:DD:EE:01"),
        bt_mouse("AA:BB:CC:DD:EE:02"),
    ];
    let routed = UniversalDeviceRouter::route(&mice, |_, _| None);
    assert_eq!(routed.len(), 2);
}

proptest! {
    #[test]
    fn fuzz_razer_universal_and_analog_report_07_never_panic(
        raw in proptest::collection::vec(any::<u8>(), 0..96),
        um in 100u16..=4000,
        seq in any::<u8>(),
    ) {
        use neuron::hall_effect::decode_razer_analog_report_07;
        use neuron::razer_universal::{
            decode_razer_push_event, duallink_tx_master, duallink_tx_secondary,
            parse_duallink_primary_reply, parse_duallink_status_v2_reply,
            parse_hyperpolling_v2_reply, razer_v3_raw_to_um, razer_v3_um_to_raw,
        };

        prop_assert!((0x80..=0x9E).contains(&duallink_tx_master(seq)));
        prop_assert!((0x01..=0x1F).contains(&duallink_tx_secondary(seq)));

        let slots = parse_duallink_status_v2_reply(&raw);
        for s in slots {
            prop_assert!(s.pid != 0);
        }
        if let Some(pri) = parse_duallink_primary_reply(&raw) {
            prop_assert!(pri.pid != 0);
        }
        let _ = parse_hyperpolling_v2_reply(&raw);
        let _ = decode_razer_push_event(&raw);

        for sample in decode_razer_analog_report_07(&raw) {
            prop_assert!((0.0..=1.0).contains(&sample.travel));
        }

        let encoded = razer_v3_um_to_raw(um);
        let decoded = razer_v3_raw_to_um(encoded);
        prop_assert!(decoded.is_some_and(|d| d.abs_diff(um) <= 1));
    }
}

#[test]
fn razer_analog_report_07_and_push_events_project_onto_single_spine() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::engine::Trigger;
    use neuron::facet::SwitchTuning;
    use neuron::hall_effect::{decode_razer_analog_report_07, AnalogSwitchTracker, VID_RAZER};
    use neuron::razer_universal::{decode_razer_push_event, DualLinkDeviceType, NagaSidePlate, RazerPushEvent};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::universal_bridge::{project_to_triggers, UniversalInputEvent, PAGE_HALL_EFFECT, PAGE_RAZER_PUSH};

    // 1. Huntsman V2 Analog (1532:0266) routes to HallEffectBackend on IF1 0x01:0x00
    struct NoopTransport;
    impl neuron::transport::Transport for NoopTransport {
        fn set_feature(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _buf: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> { Ok(0) }
    }
    let analog_ep = CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: VID_RAZER,
            pid: 0x0266,
            serial: Some("RZ-HV2A-1".into()),
            bt_mac: None,
            pnp_id: None,
            os_unit_key: "usb-hv2a".into(),
            os_battery: None,
        },
        name: Some("Razer Huntsman V2 Analog".into()),
        device_path: None,
        report_map: None,
        hid_meta: None,
        usage_page: 0x0001,
        usage: 0x0000,
        input_len: 32,
        output_len: 0,
        feature_len: 0,
        feature_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
    };
    let routed = UniversalDeviceRouter::route(std::slice::from_ref(&analog_ep), |c, hints| {
        assert!(hints.contains(&DescriptorProbeHint::HallEffect));
        UniversalDeviceRouter::open_live_backend(c, hints, |_| Some(Box::new(NoopTransport)))
    });
    assert_eq!(routed.len(), 1);
    assert_eq!(routed[0].backend.describe().dialect, "hall-effect");

    // 2. Decode Report ID 0x07: W (AT-101=18 -> HID 0x1A) @ 255, A (AT-101=31 -> HID 0x04) @ 128
    let samples = decode_razer_analog_report_07(&[0x07, 18, 255, 31, 128, 0, 0]);
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0].scancode, 0x1A);
    assert_eq!(samples[1].scancode, 0x04);
    assert_eq!(neuron::hall_effect::razer_at101_to_hid_usage(30), Some(0x39)); // CapsLock
    assert!(neuron::razer_universal::parse_duallink_status_v2_reply(&[2, 0, 0xFF, 0xFF, 1, 0x00, 0xB7]).len() == 1);
    assert_ne!(
        project_to_triggers(&UniversalInputEvent::RazerPush(RazerPushEvent::NagaSidePlate(NagaSidePlate::Unknown(0x00))), None),
        project_to_triggers(&UniversalInputEvent::RazerPush(RazerPushEvent::NagaSidePlate(NagaSidePlate::Unknown(0x10))), None),
    );

    let mut tracker = AnalogSwitchTracker::new(SwitchTuning {
        actuation_um: Some(1500),
        ..SwitchTuning::default()
    });
    let edges = tracker.update(&samples);
    assert_eq!(edges.len(), 2);
    assert_eq!(
        project_to_triggers(&UniversalInputEvent::HallEffect(edges[0]), None),
        vec![Trigger::Input { page: PAGE_HALL_EFFECT, usage: 0x04, pid: None }]
    );

    // 3. Razer push events (Naga 12-btn plate, Dock seated, DualLink wake, BW V4 Pro dial)
    let naga = decode_razer_push_event(&[0x05, 0x0E, 0x03]);
    assert_eq!(naga, Some(RazerPushEvent::NagaSidePlate(NagaSidePlate::TwelveButton)));
    assert_eq!(
        project_to_triggers(&UniversalInputEvent::RazerPush(naga.unwrap_or(RazerPushEvent::CommandDialPress)), None),
        vec![Trigger::Input { page: PAGE_RAZER_PUSH, usage: 0x0003, pid: None }]
    );
    let dl = decode_razer_push_event(&[0x09, 0x35, 0x03, 0x01, 0x00, 0xB7]);
    assert_eq!(dl, Some(RazerPushEvent::DualLinkConnected { device_type: DualLinkDeviceType::Mouse, pid: 0x00B7 }));
}
