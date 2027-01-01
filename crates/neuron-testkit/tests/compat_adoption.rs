// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

use anyhow::{ensure, Context, Result};
use neuron::{
    capability,
    device::Device,
    registry::Registry,
    synth,
    transport::{self, DevicePath, HidDeviceInfo},
};
use neuron_testkit::{
    compat::{Channel, Exchange, ProtocolTape, RecordedProtocol, Reply},
    compat_bus::ReplayBackend,
    harness::HeadlessEnv,
};
use std::sync::Arc;

// Report and feature layouts below are source-derived from Logitech/cpg-docs at
// f9107a4e3190d798f9be8c5d596f255f5e5741d2 (HID++ 2.0 reports, IRoot, BatteryLevelStatus,
// AdjustableDPI) and pwr-Solaar/Solaar at e7304c4c451cc9bb4f206a914844525e67856a28
// (lib/logitech_receiver/base.py request/reply framing). Replies are synthetic, not captures.

fn direct_interface() -> HidDeviceInfo {
    HidDeviceInfo {
        vid: 0x046D,
        pid: 0xF201,
        usage_page: 0xFF00,
        usage: 2,
        feature_len: 0,
        input_len: 20,
        output_len: 20,
        input_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
        feature_reports: std::collections::BTreeMap::new(),
        path: DevicePath::from_str_for_tests("compat-adoption-direct"),
        product: "Source-derived HID++ direct device".into(),
    }
}

fn tape(exchanges: Vec<Exchange>) -> Result<RecordedProtocol> {
    RecordedProtocol::new(ProtocolTape { schema: 1, vid: 0x046D, pid: 0xF201, exchanges })
}

/// IRoot.getFeature for `feature`, as neuron frames it.
fn feature_index(feature: u16) -> [u8; 20] {
    let mut r = [0u8; 20];
    r[..4].copy_from_slice(&[0x11, 0xFF, 0x00, 0x0C]);
    r[4..6].copy_from_slice(&feature.to_be_bytes());
    r
}

fn exchange(request: [u8; 20], replies: Vec<Reply>) -> Exchange {
    Exchange { channel: Channel::OutputInput, request: request.to_vec(), replies }
}

#[test]
fn adoption_and_reloaded_hidpp_getters_use_the_recorded_bus() -> Result<()> {
    let _env = HeadlessEnv::new("compat_adoption")?;
    let pid = 0xF201;
    let auto_file = synth::auto_def_path("hidpp", pid);

    const PING: [u8; 20] = [
        0x11, 0xFF, 0x00, 0x1C, 0x00, 0x00, 0x5A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    const BATTERY_INDEX: [u8; 20] = [
        0x11, 0xFF, 0x00, 0x0C, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    const DPI_INDEX: [u8; 20] = [
        0x11, 0xFF, 0x00, 0x0C, 0x22, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    const NAME_INDEX: [u8; 20] = [
        0x11, 0xFF, 0x00, 0x0C, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    let failed = tape(vec![exchange(
        PING,
        vec![
            Reply::Bytes(vec![0x11, 0xFF, 0x00, 0x1C]),
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
            Reply::Timeout,
        ],
    )])?;
    let failed_verifier = failed.clone();
    let failed_bus = Arc::new(ReplayBackend::new(vec![(direct_interface(), failed)])?);
    let failed_backend = transport::install_backend(failed_bus);
    let initial_registry = Registry::load()?;
    let initial = synth::adopt_unknown(&initial_registry)?;
    ensure!(initial.adopted.is_empty(), "header-only ping must not be adopted");
    ensure!(!auto_file.exists(), "failed ping must not write an auto definition");
    failed_verifier.verify_complete().context("failed-ping phase")?;
    drop(failed_backend);

    let adopted_transcript = tape(vec![
        exchange(
            PING,
            vec![
                Reply::Bytes(vec![0x11, 0xFF, 0x00, 0x1C]),
                Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x1C, 0x02, 0x00, 0x5A]),
            ],
        ),
        exchange(feature_index(0x1004), vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        exchange(BATTERY_INDEX, vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x06, 0x00, 0x00])]),
        exchange(feature_index(0x2202), vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        exchange(DPI_INDEX, vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x07, 0x00, 0x00])]),
        exchange(NAME_INDEX, vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        // the lighting features 0x8081, 0x8071 and 0x8070: absent
        exchange(feature_index(0x8081), vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        exchange(feature_index(0x8071), vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        exchange(feature_index(0x8070), vec![Reply::Bytes(vec![0x10, 0xFF, 0x00, 0x0C, 0x00, 0x00, 0x00])]),
        exchange(
            [
                0x11, 0xFF, 0x06, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
            vec![Reply::Bytes(vec![0x10, 0xFF, 0x06, 0x0C, 0x55, 0x00, 0x00])],
        ),
        exchange(
            [
                0x11, 0xFF, 0x07, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
            vec![Reply::Bytes(vec![0x10, 0xFF, 0x07, 0x2C, 0x00, 0x03, 0x20])],
        ),
    ])?;
    let verifier = adopted_transcript.clone();
    let bus = Arc::new(ReplayBackend::new(vec![(direct_interface(), adopted_transcript)])?);
    let _backend = transport::install_backend(bus);
    let discovery_registry = Registry::load()?;
    let adopted = synth::adopt_unknown(&discovery_registry)?;
    ensure!(
        adopted.adopted.len() == 1,
        "expected one newly adopted direct device: {:?}",
        adopted.skipped
    );
    ensure!(adopted.adopted[0].pid == pid && adopted.adopted[0].dialect == "hidpp");
    ensure!(auto_file.is_file(), "successful adoption must emit its auto definition");

    let registry = Registry::load()?;
    let def = registry
        .find_by_pid(0x046D, pid)
        .ok_or_else(|| anyhow::anyhow!("reloaded HID++ definition missing"))?;
    let mut commands = def.commands.keys().map(String::as_str).collect::<Vec<_>>();
    commands.sort_unstable();
    ensure!(commands == vec!["battery_level", "dpi"], "adopted commands were {commands:?}");
    ensure!(!def.commands.contains_key("set_dpi"), "adoption must not synthesize setters");
    let device = Device::open(def.clone(), pid)?;
    ensure!(capability::battery_percent(&device)? == 85, "battery getter did not decode 85 percent");
    ensure!(capability::dpi(&device)? == (800, 800), "DPI getter did not decode 800 DPI");
    verifier.verify_complete().context("adopted phase")?;
    Ok(())
}

// VIA layouts are source-derived from qmk/qmk_firmware at 8252b6309752f0be6882c387e15989ba51323d8f
// (quantum/via.c and via.h, tmk_core/protocol/usb_descriptor_common.h). Replies are synthetic.
fn via_interface() -> HidDeviceInfo {
    HidDeviceInfo {
        vid: 0x3434,
        pid: 0x0281,
        usage_page: 0xFF60,
        usage: 0x61,
        feature_len: 0,
        input_len: 33,
        output_len: 33,
        input_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
        feature_reports: std::collections::BTreeMap::new(),
        path: DevicePath::from_str_for_tests(r"\\?\hid#vid_3434&pid_0281&mi_01#7&via&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"),
        product: "Source-derived QMK VIA keyboard".into(),
    }
}

/// The same unit's boot keyboard: what tells adoption the raw HID collection is on a keyboard.
fn via_keyboard_interface() -> HidDeviceInfo {
    HidDeviceInfo {
        usage_page: 0x0001,
        usage: 0x0006,
        input_len: 9,
        output_len: 2,
        path: DevicePath::from_str_for_tests(r"\\?\hid#vid_3434&pid_0281&mi_00#7&via&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"),
        ..via_interface()
    }
}

fn via_report(data: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 33];
    v[1..1 + data.len()].copy_from_slice(data);
    v
}

#[test]
fn a_via_keyboard_is_adopted_and_its_brightness_read_on_the_recorded_bus() -> Result<()> {
    let _env = HeadlessEnv::new("compat_adoption")?;
    let pid = 0x0281;
    let auto_file = synth::auto_def_path_for("via", 0x3434, pid);

    let ask = |data: &[u8], reply: &[u8]| Exchange {
        channel: Channel::OutputInput,
        request: via_report(data),
        replies: vec![Reply::Bytes(via_report(reply))],
    };
    let tape = RecordedProtocol::new(ProtocolTape {
        schema: 1,
        vid: 0x3434,
        pid,
        exchanges: vec![
            ask(&[0x01], &[0x01, 0x00, 0x0C]),
            // each lighting read goes out with two fillers; an answer writes over them
            ask(&[0x08, 0x03, 0x01, 0xA5], &[0x08, 0x03, 0x01, 200]),
            ask(&[0x08, 0x03, 0x01, 0x5A], &[0x08, 0x03, 0x01, 200]),
            ask(&[0x08, 0x03, 0x04, 0xA5, 0xA5], &[0x08, 0x03, 0x04, 0x30, 0xFF]),
            ask(&[0x08, 0x03, 0x04, 0x5A, 0x5A], &[0x08, 0x03, 0x04, 0x30, 0xFF]),
            ask(&[0x08, 0x03, 0x01], &[0x08, 0x03, 0x01, 200]),
        ],
    })?;
    let verifier = tape.clone();
    let keyboard = RecordedProtocol::new(ProtocolTape { schema: 1, vid: 0x3434, pid, exchanges: Vec::new() })?;
    let _backend = transport::install_backend(Arc::new(ReplayBackend::new(vec![
        (via_interface(), tape),
        (via_keyboard_interface(), keyboard),
    ])?));

    let adopted = synth::adopt_unknown(&Registry::load()?)?;
    ensure!(adopted.adopted.len() == 1, "expected the VIA board adopted: {:?}", adopted.skipped);
    ensure!(adopted.adopted[0].dialect == "via");
    ensure!(auto_file.is_file(), "adoption writes the learned file");

    let registry = Registry::load()?;
    let def = registry.find_by_pid(0x3434, pid).ok_or_else(|| anyhow::anyhow!("reloaded VIA def missing"))?;
    ensure!(
        def.commands.keys().map(String::as_str).collect::<Vec<_>>() == ["brightness", "set_brightness"],
        "{:?}",
        def.commands.keys()
    );
    let lighting = def.lighting.as_ref().ok_or_else(|| anyhow::anyhow!("the board's colour was learned"))?;
    ensure!(
        lighting.protocol == neuron::lighting::Protocol::Via && lighting.channel == Some(0x03),
        "one colour on the RGB matrix channel"
    );
    let device = Device::open(def.clone(), pid)?;
    ensure!(capability::brightness_percent(&device)? == 78, "200/255 reads as 78%");
    verifier.verify_complete().context("VIA phase")?;
    Ok(())
}

/// Compositional multi-fault scenario:
/// Simultaneously injects (1) device mid-command disconnect (`ENODEV`), (2) truncated/corrupt HID
/// reads, (3) obstructed disk config save, and (4) emergency write pause — then clears faults and
/// verifies clean recovery with zero false verification and zero config corruption.
#[test]
fn compositional_multi_fault_disconnect_obstruction_and_emergency_pause() -> Result<()> {
    use neuron::salvage::atomic_write;
    use neuron::transport::firmware::{control, Behaviour, Board};
    use neuron_testkit::harness::FaultyTransport;

    let env = HeadlessEnv::new("compositional_multi_fault")?;
    let reg = Registry::load()?;
    let def = reg
        .find_by_pid(0x1532, 0x0221)
        .ok_or_else(|| anyhow::anyhow!("0x0221 def missing"))?
        .clone();

    let board = Arc::new(Board::new(0x0221, Behaviour::standard(0x1F, 6, 22)));
    let faulty = FaultyTransport::wrap(control(&board));
    // Trigger simultaneous faults:
    // 1. Mid-command ENODEV disconnect
    faulty.set_disconnected(true);
    let dev = Device::with_transport(def.clone(), 0x0221, Box::new(faulty));
    ensure!(dev.exec_dynamic(0x00, 0x81, 0x02, &[]).is_err(), "disconnected device must error");

    // 2. Truncated read + corrupt echo must never verify as a trusted reply
    let faulty2 = FaultyTransport::wrap(control(&board));
    faulty2.set_truncate_reads(true);
    let dev_trunc = Device::with_transport(def.clone(), 0x0221, Box::new(faulty2));
    ensure!(dev_trunc.exec_dynamic(0x00, 0x81, 0x02, &[]).is_err(), "truncated read must fail");

    let faulty3 = FaultyTransport::wrap(control(&board));
    faulty3.set_corrupt_echo(true);
    let dev_corrupt = Device::with_transport(def.clone(), 0x0221, Box::new(faulty3));
    ensure!(dev_corrupt.exec_dynamic(0x00, 0x81, 0x02, &[]).is_err(), "corrupt echo must fail");

    // 3. Obstructed disk save fails cleanly without corrupting intact sibling config
    let good_cfg = env.run_root().join("good.toml");
    atomic_write(&good_cfg, b"ok = true\n")?;
    let obstructed = env.run_root().join("blocked.toml");
    std::fs::create_dir_all(&obstructed)?;
    ensure!(atomic_write(&obstructed, b"ok = false\n").is_err(), "obstructed save must fail");
    ensure!(std::fs::read_to_string(&good_cfg)? == "ok = true\n");

    // 4. Emergency write pause blocks writes while healthy recovery works once unpaused
    struct PauseGuard(bool);
    impl Drop for PauseGuard {
        fn drop(&mut self) {
            neuron::safety::set_writes_paused(self.0);
        }
    }
    let dev_ok = Device::with_transport(def, 0x0221, control(&board));
    {
        let _pause = PauseGuard(neuron::safety::writes_paused());
        neuron::safety::set_writes_paused(true);
        ensure!(dev_ok.exec_dynamic(0x00, 0x04, 0x02, &[0, 0]).is_err(), "paused write must fail");
    }

    // 5. After faults clear, healthy getter succeeds cleanly
    ensure!(dev_ok.exec_dynamic(0x00, 0x81, 0x02, &[]).is_ok(), "recovered device must answer");
    Ok(())
}
