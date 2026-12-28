// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Stress-test and golden-fixture harness for the Razer Laptop Cooling Pad (1532:0F43,
//! RC21-0230) and the deeper non-mouse matrix auto-synthesis & native-effect-only guard paths
//! surfaced by Issue #53.
//!
//! All tests run deterministically against in-memory mock transports and verbatim HID report
//! descriptors — no physical USB hardware is opened.

use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use proptest::prelude::*;

use neuron::capability::{self, Store};
use neuron::device::Device;
use neuron::lighting::{Canvas, Effect, Lights, Rgb};
use neuron::protocol::{self, Report, BUF_LEN};
use neuron::registry::{Capability, Registry};
use neuron::synth::{self, SynthCtx};
use neuron::transport::hid_schema::{CompiledReportMap, ReportKind};
use neuron::transport::Transport;
use neuron::writes::{
    build_cooling_pad_fan_rpm_payload, COOLING_PAD_RPM_MAX, COOLING_PAD_RPM_MIN,
    COOLING_PAD_RPM_STEP,
};

const RAZER_VID: u16 = 0x1532;
const COOLING_PAD_PID: u16 = 0x0F43;

/// Verbatim 22-byte IF0 HID Report Descriptor captured from a Razer Laptop Cooling Pad
/// (1532:0F43, openrazer#2382): Consumer Control (0x000C/0x0001) with a 90-byte vendor-defined
/// Feature report (Usage Page 0xFF00, Report ID 0, 90 bytes + 1 report ID byte = 91 on wire).
const COOLING_PAD_IF0_DESCRIPTOR: &[u8] = &[
    0x05, 0x0C, // Usage Page (Consumer)
    0x09, 0x01, // Usage (Consumer Control)
    0xA1, 0x01, // Collection (Application)
    0x06, 0x00, 0xFF, // Usage Page (Vendor Defined 0xFF00)
    0x09, 0x02, // Usage (0x02)
    0x15, 0x00, // Logical Minimum (0)
    0x25, 0x01, // Logical Maximum (1)
    0x75, 0x08, // Report Size (8)
    0x95, 0x5A, // Report Count (90)
    0xB1, 0x01, // Feature (Const, Array, Abs)
    0xC0, // End Collection
];

fn decode_buf(raw: &[u8]) -> Result<Report> {
    if raw.len() != BUF_LEN {
        bail!("expected {BUF_LEN}-byte Razer report, got {}", raw.len());
    }
    let mut arr = [0u8; BUF_LEN];
    arr.copy_from_slice(raw);
    if arr[89] != protocol::crc(&arr) {
        bail!("Razer report CRC mismatch");
    }
    Ok(Report::from_buf(&arr))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultMode {
    None,
    Silence,
    Yank,
}

#[derive(Debug)]
struct MockState {
    sent: Vec<Vec<u8>>,
    last_reply: [u8; BUF_LEN],
    brightness_raw: u8,
    mode: u8,
    fault: FaultMode,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            sent: Vec::new(),
            last_reply: [0u8; BUF_LEN],
            brightness_raw: 0xCC,
            mode: 0x00,
            fault: FaultMode::None,
        }
    }
}

/// Stateful mock Razer Laptop Cooling Pad (1532:0F43) transport at `tx = 0x02`.
#[derive(Clone, Default)]
struct CoolingPadMock {
    state: Arc<Mutex<MockState>>,
}

impl CoolingPadMock {
    fn with_fault(fault: FaultMode) -> Self {
        let m = Self::default();
        if let Ok(mut st) = m.state.lock() {
            st.fault = fault;
        }
        m
    }

    fn sent_reports(&self) -> Vec<Report> {
        let guard = self.state.lock().expect("lock mock state");
        guard
            .sent
            .iter()
            .filter_map(|raw| decode_buf(raw).ok())
            .collect()
    }

    fn raw_sent_count(&self) -> usize {
        self.state.lock().expect("lock mock state").sent.len()
    }
}

impl Transport for CoolingPadMock {
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        let mut st = self.state.lock().expect("lock mock state");
        if st.fault == FaultMode::Yank {
            bail!("simulated USB yank on set_feature");
        }
        st.sent.push(buf.to_vec());
        if st.fault == FaultMode::Silence {
            // Leave status = 0x01 (BUSY) so the polling loop exhausts cleanly.
            let mut reply = [0u8; BUF_LEN];
            if buf.len() >= BUF_LEN {
                reply.copy_from_slice(&buf[..BUF_LEN]);
            }
            reply[1] = 0x01;
            st.last_reply = reply;
            return Ok(());
        }
        let req = decode_buf(buf)?;
        let mut args = req.args;
        let mut status = 0x02;

        match (req.class, req.id) {
            // Firmware version
            (0x00, 0x81) => {
                args[0] = 0x01;
                args[1] = 0x02;
            }
            // Device mode get/set
            (0x00, 0x84) => {
                args[0] = st.mode;
                args[1] = 0x00;
            }
            (0x00, 0x04) => {
                st.mode = req.args[0];
            }
            // Brightness get/set on LED 0x00 (whole device) at tx=0x02, size=0x03
            (0x0F, 0x84)
                if req.transaction_id == 0x02
                    && req.data_size == 0x03
                    && req.args[1] == 0x00 =>
            {
                args[0] = req.args[0];
                args[1] = 0x00;
                args[2] = st.brightness_raw;
            }
            (0x0F, 0x04)
                if req.transaction_id == 0x02
                    && req.data_size == 0x03
                    && req.args[0] == 0x01
                    && req.args[1] == 0x00 =>
            {
                st.brightness_raw = req.args[2];
            }
            // Matrix native effects on LED 0x00
            (0x0F, 0x02) if req.args[1] == 0x00 => {}
            // Lighting state get
            (0x0F, 0x82) => {
                args[0] = req.args[0];
                args[1] = req.args[1];
                args[2] = 0x01;
            }
            // Cooling pad fan commands (0x0D/0x01 and 0x0D/0x10)
            (0x0D, 0x01) | (0x0D, 0x10) => {}
            // Anything else (e.g. logo LED 0x04, custom frame 0x0F/0x03, DPI, LOD) is unsupported
            _ => {
                status = 0x05;
            }
        }

        let resp = Report {
            status,
            transaction_id: req.transaction_id,
            data_size: req.data_size,
            class: req.class,
            id: req.id,
            args,
        };
        st.last_reply = resp.to_buf();
        Ok(())
    }

    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        let st = self.state.lock().expect("lock mock state");
        if st.fault == FaultMode::Yank {
            bail!("simulated USB yank on get_feature");
        }
        let n = buf.len().min(st.last_reply.len());
        buf[..n].copy_from_slice(&st.last_reply[..n]);
        Ok(n)
    }

    fn write_output(&self, _buf: &[u8]) -> Result<()> {
        Ok(())
    }

    fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
        Ok(0)
    }
}

/// Configurable mock for `synth::synthesize` replaying Issue #53's exact probe signature
/// (`logo` refused, `zero` and/or `bl` answered, no DPI, no keyboard).
#[derive(Clone)]
struct SynthReplayMock {
    answer_zero: bool,
    answer_bl: bool,
    last_reply: Arc<Mutex<[u8; BUF_LEN]>>,
}

impl SynthReplayMock {
    fn new(answer_zero: bool, answer_bl: bool) -> Self {
        Self {
            answer_zero,
            answer_bl,
            last_reply: Arc::new(Mutex::new([0u8; BUF_LEN])),
        }
    }
}

impl Transport for SynthReplayMock {
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        let req = decode_buf(buf)?;
        let mut args = req.args;
        let mut status = 0x05;

        match (req.class, req.id) {
            // Firmware version
            (0x00, 0x81) => {
                status = 0x02;
                args[0] = 0x01;
                args[1] = 0x00;
            }
            // Device mode
            (0x00, 0x84) => {
                status = 0x02;
                args[0] = 0x00;
                args[1] = 0x00;
            }
            // Matrix lighting state (0x0F/0x82) — proves matrix dialect
            (0x0F, 0x82) => {
                status = 0x02;
                args[0] = req.args[0];
                args[1] = req.args[1];
                args[2] = 0x01;
            }
            // Matrix brightness probe (0x0F/0x84):
            // - [0x00, 0x04] (logo) is REFUSED (matches Issue #53 `logo:-`)
            // - [0x00, 0x00] (zero) answers if `answer_zero` (matches Issue #53 `zero:1F3F9FFF`)
            // - [0x00, 0x05] (bl) answers if `answer_bl` (matches Issue #53 `bl:1F3F9FFF`)
            (0x0F, 0x84) if req.args[0] == 0x00 && req.args[1] == 0x00 && self.answer_zero => {
                status = 0x02;
                args[0] = 0x00;
                args[1] = 0x00;
                args[2] = 0xFF;
            }
            (0x0F, 0x84) if req.args[0] == 0x00 && req.args[1] == 0x05 && self.answer_bl => {
                status = 0x02;
                args[0] = 0x00;
                args[1] = 0x05;
                args[2] = 0xFF;
            }
            _ => {}
        }

        let resp = Report {
            status,
            transaction_id: req.transaction_id,
            data_size: req.data_size,
            class: req.class,
            id: req.id,
            args,
        };
        *self.last_reply.lock().expect("lock reply") = resp.to_buf();
        Ok(())
    }

    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        let reply = self.last_reply.lock().expect("lock reply");
        let n = buf.len().min(reply.len());
        buf[..n].copy_from_slice(&reply[..n]);
        Ok(n)
    }

    fn write_output(&self, _buf: &[u8]) -> Result<()> {
        Ok(())
    }

    fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
        Ok(0)
    }
}

fn cooling_pad_device(mock: CoolingPadMock) -> Device {
    let reg = Registry::load().expect("load builtin registry");
    let def = reg
        .find_by_pid(RAZER_VID, COOLING_PAD_PID)
        .expect("builtin registry must include 1532:0F43")
        .clone();
    Device::with_transport(def, COOLING_PAD_PID, Box::new(mock))
}

#[test]
fn openrazer_2382_if0_descriptor_parses_90_byte_vendor_feature_pipe() {
    let map = CompiledReportMap::from_descriptor(COOLING_PAD_IF0_DESCRIPTOR);
    assert_eq!(
        map.report_bytes.get(&(ReportKind::Feature, 0)),
        Some(&90),
        "IF0 descriptor must declare a 90-byte Feature report (91 bytes with report ID 0)"
    );
    assert!(
        map.vendor_pipes
            .iter()
            .any(|p| p.usage_page == 0xFF00 && p.report_id == 0 && p.feature_bytes == 90),
        "IF0 descriptor must expose vendor pipe 0xFF00 / report_id=0 / 90 feature bytes; got {:?}",
        map.vendor_pipes
    );
}

#[test]
fn issue_53_auto_synthesis_replay_discovers_led_0x00_and_brightness_block() {
    // Replay NYCDrifter's exact Issue #53 probe pattern on an unknown PID (0x0F99)
    // so auto-synthesis cannot rely on any builtin definition or atlas entry.
    let mock = SynthReplayMock::new(true, true);
    let ctx = SynthCtx {
        vid: RAZER_VID,
        pid: 0x0F99,
        usage_page: 0x000C,
        usage: 0x0001,
        feature_len: 91,
        product: "Razer Laptop Cooling Pad".to_string(),
        keyboard: false,
    };

    let synth_out = synth::synthesize(&mock, &ctx).expect("Issue #53 probe must synthesize");
    let lighting = synth_out
        .def
        .lighting
        .as_ref()
        .expect("synthesized cooling pad must have lighting");

    assert_eq!(
        lighting.led_id, 0x00,
        "when logo 0x04 is refused and zero 0x00 answers, synth must adopt LED 0x00"
    );
    assert!(
        lighting.brightness.is_some(),
        "when zero 0x00 answers 0x0F/0x84, synth must emit [lighting.brightness]"
    );
    assert_eq!(
        synth_out
            .def
            .commands
            .get("brightness")
            .map(|c| c.args.as_slice()),
        Some(&[0x00, 0x00][..]),
        "brightness getter must target the proven LED 0x00"
    );
    assert!(
        !synth_out.def.commands.contains_key("set_brightness"),
        "top-level set_brightness (hardcoded to logo 0x04) must NOT be emitted for LED 0x00"
    );
    assert!(synth_out.def.supports(Capability::Brightness));
    assert!(synth_out.def.supports(Capability::SetBrightness));
    assert!(!synth_out.def.supports(Capability::Dpi));
}

#[test]
fn non_mouse_matrix_synth_falls_back_to_0x05_or_0x04_cleanly() {
    // Variant A: 0x04 and 0x00 refused, 0x05 answered -> adopts LED 0x05 with brightness.
    let mock_bl = SynthReplayMock::new(false, true);
    let ctx = SynthCtx {
        vid: RAZER_VID,
        pid: 0x0F98,
        usage_page: 0x000C,
        usage: 0x0001,
        feature_len: 91,
        product: "Razer Stand".to_string(),
        keyboard: false,
    };
    let s_bl = synth::synthesize(&mock_bl, &ctx).expect("0x05-only peripheral must synthesize");
    let l_bl = s_bl.def.lighting.as_ref().expect("lighting present");
    assert_eq!(l_bl.led_id, 0x05);
    assert!(l_bl.brightness.is_some());
    assert!(!s_bl.def.commands.contains_key("set_brightness"));

    // Variant B: 0x04, 0x00, and 0x05 all refused -> keeps 0x04 default with brightness = None.
    let mock_none = SynthReplayMock::new(false, false);
    let s_none = synth::synthesize(&mock_none, &ctx)
        .expect("matrix peripheral without brightness still synthesizes");
    let l_none = s_none.def.lighting.as_ref().expect("lighting present");
    assert_eq!(l_none.led_id, 0x04);
    assert!(l_none.brightness.is_none());
}

#[test]
fn cooling_pad_native_effects_brightness_and_zero_custom_frame_writes() {
    let mock = CoolingPadMock::default();
    let dev = cooling_pad_device(mock.clone());
    let ldef = dev.def.lighting.clone().expect("cooling pad has lighting");
    let lights = Lights::new(&dev, ldef);

    // 1. Paint and animate_frames MUST be complete no-ops (zero packets, zero driver-mode writes).
    let mut canvas = Canvas::new(1, 18);
    canvas.fill(Rgb::new(0x11, 0x22, 0x33));
    lights
        .paint(&canvas)
        .expect("paint returns Ok(()) on native-only device");
    lights
        .animate_frames(
            || 30,
            |_dt, _fps| Ok(Arc::from(canvas.px.as_slice())),
            1,
            || true,
        )
        .expect("animate_frames returns Ok(()) on native-only device");
    assert_eq!(
        mock.raw_sent_count(),
        0,
        "native-effect-only cooling pad must emit ZERO packets for paint/animate_frames"
    );

    // 2. All 5 native effects emit tx=0x02, class=0x0F, id=0x02, varstore=0x01, led=0x00,
    //    and NEVER emit 0x00/0x04 driver-mode writes (custody = firmware).
    let effects: [(Effect, Option<Rgb>); 5] = [
        (Effect::Static, Some(Rgb::new(0x00, 0xFF, 0x80))),
        (Effect::Breathing, Some(Rgb::new(0x10, 0x20, 0x30))),
        (Effect::Spectrum, None),
        (Effect::Wave, None),
        (Effect::Off, None),
    ];
    for (eff, color) in effects {
        lights
            .set_effect(eff, color, true)
            .expect("native effect must succeed");
    }
    let reports = mock.sent_reports();
    let effect_reports: Vec<_> = reports
        .iter()
        .filter(|r| (r.class, r.id) == (0x0F, 0x02))
        .collect();
    assert_eq!(effect_reports.len(), 5, "expected exactly 5 effect packets");
    for r in &reports {
        assert_eq!(r.transaction_id, 0x02);
        assert!(
            matches!((r.class, r.id), (0x0F, 0x02) | (0x00, 0x84)),
            "unexpected command on cooling pad: ({:#04x}, {:#04x})",
            r.class,
            r.id
        );
    }
    // Verify exact per-effect wire IDs and data sizes under Framing::Fixed:
    // Static (0x01, size 9), Breathing (0x02, size 9), Spectrum (0x03, size 6),
    // Wave (0x04, size 6), Off (0x00, size 6).
    let expected_effects: [(u8, u8); 5] = [
        (0x01, 9),
        (0x02, 9),
        (0x03, 6),
        (0x04, 6),
        (0x00, 6),
    ];
    for (r, (exp_id, exp_size)) in effect_reports.iter().zip(expected_effects) {
        assert_eq!(r.args[0], 0x01, "varstore must be 0x01 (PERSIST)");
        assert_eq!(r.args[1], 0x00, "led_id must be 0x00 (whole device)");
        assert_eq!(r.args[2], exp_id, "effect_id mismatch");
        assert_eq!(r.data_size, exp_size, "data_size mismatch for effect 0x{exp_id:02X}");
    }
    assert!(
        !reports.iter().any(|r| (r.class, r.id) == (0x00, 0x04)),
        "firmware-custody cooling pad must never emit 0x00/0x04 mode writes"
    );

    // 3. Brightness round-trip via lighting block on LED 0x00 at tx=0x02.
    capability::set_brightness(&dev, 50, Store::Persist).expect("set_brightness 50%");
    let pct = capability::brightness_percent(&dev).expect("read brightness");
    assert!(pct.abs_diff(50) <= 1, "expected ~50%, got {pct}%");
}

#[test]
fn cooling_pad_fault_injection_silence_and_yank_fail_cleanly() {
    for fault in [FaultMode::Silence, FaultMode::Yank] {
        let mock = CoolingPadMock::with_fault(fault);
        let dev = cooling_pad_device(mock);
        let ldef = dev.def.lighting.clone().expect("lighting present");
        let lights = Lights::new(&dev, ldef);

        assert!(
            lights.set_effect(Effect::Spectrum, None, true).is_err(),
            "{fault:?} must return Err on native effect write"
        );
        assert!(
            capability::brightness_percent(&dev).is_err(),
            "{fault:?} must return Err on brightness read"
        );
        assert!(
            capability::set_brightness(&dev, 50, Store::Persist).is_err(),
            "{fault:?} must return Err on brightness write"
        );
    }
}

#[test]
fn cooling_pad_coexists_cleanly_with_mouse_and_keyboard_capabilities() {
    let reg = Registry::load().expect("load builtin registry");
    let pad = reg
        .find_by_pid(RAZER_VID, COOLING_PAD_PID)
        .expect("cooling pad registered");

    assert!(pad.supports(Capability::Lighting));
    assert!(pad.supports(Capability::Brightness));
    assert!(pad.supports(Capability::SetBrightness));
    assert!(pad.commands.contains_key("set_fan_rpm"));
    assert!(pad.commands.contains_key("fan_off"));

    // Must NOT advertise mouse or keyboard capabilities (guards perf sweep & CLI targeting).
    for unsupported in [
        Capability::Dpi,
        Capability::SetDpi,
        Capability::DpiStages,
        Capability::SetDpiStages,
        Capability::Polling,
        Capability::SetPolling,
        Capability::Battery,
        Capability::GameMode,
        Capability::SetGameMode,
        Capability::Storage,
    ] {
        assert!(
            !pad.supports(unsupported),
            "cooling pad must not advertise {unsupported:?}"
        );
    }
}

proptest! {
    #[test]
    fn proptest_cooling_pad_fan_rpm_all_u16_values(rpm in any::<u16>()) {
        let res = build_cooling_pad_fan_rpm_payload(rpm);
        if (COOLING_PAD_RPM_MIN..=COOLING_PAD_RPM_MAX).contains(&rpm) {
            let (payload, applied) = res.expect("in-range RPM must succeed");
            prop_assert!((COOLING_PAD_RPM_MIN..=COOLING_PAD_RPM_MAX).contains(&applied));
            prop_assert_eq!(applied % COOLING_PAD_RPM_STEP, 0);
            prop_assert!(applied.abs_diff(rpm) <= COOLING_PAD_RPM_STEP / 2);
            prop_assert_eq!(payload[0], 0x01);
            prop_assert_eq!(payload[1], 0x05);
            let raw = u16::from_le_bytes([payload[2], payload[3]]);
            prop_assert_eq!(raw * COOLING_PAD_RPM_STEP, applied);
        } else {
            prop_assert!(res.is_err(), "out-of-range RPM {rpm} must be rejected");
        }
    }

    #[test]
    fn proptest_cooling_pad_brightness_roundtrip(pct in 0u8..=100u8) {
        let mock = CoolingPadMock::default();
        let dev = cooling_pad_device(mock.clone());
        capability::set_brightness(&dev, pct, Store::Persist).expect("set brightness");
        let got = capability::brightness_percent(&dev).expect("read brightness");
        prop_assert!(got.abs_diff(pct) <= 1, "wrote {pct}%, read {got}%");
        let reports = mock.sent_reports();
        prop_assert!(reports.iter().all(|r| r.transaction_id == 0x02));
        prop_assert!(!reports.iter().any(|r| (r.class, r.id) == (0x00, 0x04)));
    }

    #[test]
    fn proptest_cooling_pad_native_effects_all_rgb(r in any::<u8>(), g in any::<u8>(), b in any::<u8>()) {
        let mock = CoolingPadMock::default();
        let dev = cooling_pad_device(mock.clone());
        let ldef = dev.def.lighting.clone().expect("lighting present");
        let lights = Lights::new(&dev, ldef);

        lights.set_effect(Effect::Static, Some(Rgb::new(r, g, b)), true).expect("static");
        lights.set_effect(Effect::Breathing, Some(Rgb::new(r, g, b)), true).expect("breathing");
        lights.set_effect(Effect::Wave, None, true).expect("wave");

        let reports = mock.sent_reports();
        let effect_reports: Vec<_> = reports
            .iter()
            .filter(|rep| (rep.class, rep.id) == (0x0F, 0x02))
            .collect();
        prop_assert_eq!(effect_reports.len(), 3);
        for rep in &reports {
            prop_assert_eq!(rep.transaction_id, 0x02);
            prop_assert!(matches!((rep.class, rep.id), (0x0F, 0x02) | (0x00, 0x84)));
        }
        for rep in &effect_reports {
            prop_assert_eq!(rep.args[0], 0x01);
            prop_assert_eq!(rep.args[1], 0x00);
        }
        // Static: args[5] = color count (1), RGB bytes land at args[6..9].
        prop_assert_eq!(effect_reports[0].args[5], 1);
        prop_assert_eq!(&effect_reports[0].args[6..9], &[r, g, b]);
    }
}
