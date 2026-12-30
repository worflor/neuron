// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Universal Peripheral Virtual Hardware & Differential Bit-Level Fuzz Harness.
//!
//! Proves Neuron's protocol-agnostic hardware spine (`facet::CapabilityBackend`,
//! `transport::hid_schema::CompiledReportMap`, `hidpp`, `via`, `lamparray`) end-to-end without
//! physical peripherals:
//! 1. Stateful Virtual Logitech HID++ 2.0 Mouse + 6-Slot Lightspeed Receiver (with async `swId==0`
//!    notification injection, `BUSY` error injection, and read-back mismatch rejection).
//! 2. Stateful Virtual Vial/QMK 75% Keyboard (`0xFF60/0x61`) serving chunked `flate2`-compressed
//!    layout definitions (`0xFE/0x01`, `0xFE/0x02`), rotary encoders (`0xFE/0x03`), UID, layers,
//!    and unlock status.
//! 3. Stateful Virtual HUTRR 84 HID LampArray 3D Lightbar (`0x59`) parsed from a real USB HID
//!    Report Descriptor and projected into `ZoneGeometry::Spatial3D` (µm precision).
//! 4. 512-case `proptest` Differential USB HID 1.11 Bit-Level Descriptor Fuzzer packing random
//!    1..=32-bit signed/unsigned/relative/padded/PUSH-POP fields and verifying 100% bit-exact
//!    round-trip recovery.
//! 5. 6-Archetype Raw-Byte Protocol Fingerprint Classifier (zero VID/PID metadata).

use anyhow::{bail, Result};
use neuron::facet::{CapabilityBackend, ZoneGeometry};
use neuron::hidpp::{
    self, HidppBackend, FEATURE_DEVICE_NAME, FEATURE_EXTENDED_DPI, FEATURE_REPORT_RATE,
    FEATURE_SET, FEATURE_UNIFIED_BATTERY,
};
use neuron::lamparray::{self, LampArrayBackend};
use neuron::transport::hid_schema::{CompiledReportMap, ReportKind};
use neuron::transport::{FeatureLayout, Transport, WireLock};
use neuron::via::{self, ViaBackend};
use proptest::prelude::*;
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex, RwLock};

/// Serializes tests that temporarily override process-global `WorkplacePolicy` against every
/// routing test in this binary so parallel test threads never observe a transient allowlist.
static TEST_POLICY_LOCK: RwLock<()> = RwLock::new(());

// ── 1. Stateful Virtual Logitech HID++ 2.0 Mouse & 6-Slot Lightspeed Receiver ────────────────

#[derive(Default)]
struct HidppFaults {
    prepend_notifications: Vec<[u8; 20]>,
    busy_next: bool,
    readback_override_dpi: Option<(u16, u16)>,
    readback_override_rate_ms: Option<u8>,
}

struct VirtualHidppDevice {
    protocol: (u8, u8),
    name: String,
    battery_pct: u8,
    battery_charging: bool,
    dpi_x: u16,
    dpi_y: u16,
    default_dpi: (u16, u16),
    report_rate_ms: u8,
    features: Vec<(u16, u8, u8)>, // (id, flags, version) at 1-based slots
    faults: HidppFaults,
}

impl VirtualHidppDevice {
    fn superlight(name: &str) -> Self {
        Self {
            protocol: (4, 5),
            name: name.to_string(),
            battery_pct: 84,
            battery_charging: true,
            dpi_x: 800,
            dpi_y: 800,
            default_dpi: (800, 800),
            report_rate_ms: 1, // 1000 Hz
            features: vec![
                (FEATURE_SET, 0, 1),
                (FEATURE_DEVICE_NAME, 0, 0),
                (FEATURE_UNIFIED_BATTERY, 0, 1),
                (FEATURE_EXTENDED_DPI, 0, 0),
                (FEATURE_REPORT_RATE, 0, 0),
            ],
            faults: HidppFaults::default(),
        }
    }

    fn feature_index(&self, id: u16) -> u8 {
        self.features
            .iter()
            .position(|&(fid, _, _)| fid == id)
            .map_or(0, |i| (i + 1) as u8)
    }

    fn handle(&mut self, dev_idx: u8, feat_idx: u8, fn_id: u8, sw_id: u8, params: &[u8]) -> [u8; 20] {
        let mut rep = [0u8; 20];
        rep[0] = 0x11;
        rep[1] = dev_idx;
        if self.faults.busy_next {
            self.faults.busy_next = false;
            rep[2] = 0xFF; // ERR_HIDPP20
            rep[3] = feat_idx;
            rep[4] = (fn_id << 4) | sw_id;
            rep[5] = 0x08; // BUSY
            return rep;
        }
        rep[2] = feat_idx;
        rep[3] = (fn_id << 4) | sw_id;

        if feat_idx == 0 {
            match fn_id {
                0x00 => {
                    let want = u16::from_be_bytes([params[0], params[1]]);
                    rep[4] = self.feature_index(want);
                }
                0x01 => {
                    rep[4] = self.protocol.0;
                    rep[5] = self.protocol.1;
                    rep[6] = params[2];
                }
                _ => {}
            }
            return rep;
        }

        let Some(&(fid, _, _)) = self.features.get((feat_idx - 1) as usize) else {
            rep[2] = 0xFF;
            rep[3] = feat_idx;
            rep[4] = (fn_id << 4) | sw_id;
            rep[5] = 0x02;
            return rep;
        };

        match (fid, fn_id) {
            (FEATURE_SET, 0x00) => {
                rep[4] = self.features.len() as u8;
            }
            (FEATURE_SET, 0x01) => {
                let slot = params[0];
                if let Some(&(id, flags, ver)) = slot.checked_sub(1).and_then(|i| self.features.get(i as usize)) {
                    let [hi, lo] = id.to_be_bytes();
                    rep[4] = hi;
                    rep[5] = lo;
                    rep[6] = flags;
                    rep[7] = ver;
                }
            }
            (FEATURE_DEVICE_NAME, 0x00) => {
                rep[4] = self.name.len() as u8;
            }
            (FEATURE_DEVICE_NAME, 0x01) => {
                let off = params[0] as usize;
                let bytes = self.name.as_bytes();
                if off < bytes.len() {
                    let chunk = &bytes[off..(off + 16).min(bytes.len())];
                    rep[4..4 + chunk.len()].copy_from_slice(chunk);
                }
            }
            (FEATURE_UNIFIED_BATTERY, 0x01) => {
                rep[4] = self.battery_pct;
                rep[5] = 4;
                rep[6] = u8::from(self.battery_charging);
            }
            (FEATURE_EXTENDED_DPI, 0x05) => {
                rep[4] = params[0];
                let [xh, xl] = self.dpi_x.to_be_bytes();
                let [dxh, dxl] = self.default_dpi.0.to_be_bytes();
                let [yh, yl] = self.dpi_y.to_be_bytes();
                let [dyh, dyl] = self.default_dpi.1.to_be_bytes();
                rep[5..13].copy_from_slice(&[xh, xl, dxh, dxl, yh, yl, dyh, dyl]);
            }
            (FEATURE_EXTENDED_DPI, 0x06) => {
                let req_x = u16::from_be_bytes([params[1], params[2]]);
                let req_y = u16::from_be_bytes([params[3], params[4]]);
                let (nx, ny) = self.faults.readback_override_dpi.unwrap_or((req_x, req_y));
                self.dpi_x = nx;
                self.dpi_y = ny;
                rep[4..9].copy_from_slice(&params[0..5]);
            }
            (FEATURE_REPORT_RATE, 0x01) => {
                rep[4] = self.report_rate_ms;
            }
            (FEATURE_REPORT_RATE, 0x02) => {
                self.report_rate_ms = self.faults.readback_override_rate_ms.unwrap_or(params[0]);
                rep[4] = self.report_rate_ms;
            }
            _ => {
                rep[2] = 0xFF;
                rep[3] = feat_idx;
                rep[4] = (fn_id << 4) | sw_id;
                rep[5] = 0x05;
            }
        }
        rep
    }
}

struct ReceiverInner {
    direct: Option<VirtualHidppDevice>,
    slots: [Option<VirtualHidppDevice>; 6],
    rx: VecDeque<Vec<u8>>,
}

struct VirtualLightspeedReceiver {
    inner: Mutex<ReceiverInner>,
    wire: Arc<WireLock>,
}

impl VirtualLightspeedReceiver {
    fn direct(dev: VirtualHidppDevice) -> Self {
        Self {
            inner: Mutex::new(ReceiverInner {
                direct: Some(dev),
                slots: Default::default(),
                rx: VecDeque::new(),
            }),
            wire: Arc::new(WireLock::new_local()),
        }
    }

    fn receiver(slots: [Option<VirtualHidppDevice>; 6]) -> Self {
        Self {
            inner: Mutex::new(ReceiverInner {
                direct: None,
                slots,
                rx: VecDeque::new(),
            }),
            wire: Arc::new(WireLock::new_local()),
        }
    }
}

impl Transport for VirtualLightspeedReceiver {
    fn set_feature(&self, _buf: &[u8]) -> Result<()> {
        bail!("HID++ uses output/input reports")
    }
    fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> {
        bail!("HID++ uses output/input reports")
    }
    fn write_output(&self, buf: &[u8]) -> Result<()> {
        if buf.len() != 20 || buf[0] != 0x11 {
            bail!("expected 20-byte HID++ LONG report");
        }
        let dev_idx = buf[1];
        let feat_idx = buf[2];
        let fn_id = buf[3] >> 4;
        let sw_id = buf[3] & 0x0F;
        let params = &buf[4..20];
        let mut st = self.inner.lock().unwrap();
        let target = if dev_idx == 0xFF {
            st.direct.as_mut()
        } else if (1..=6).contains(&dev_idx) {
            st.slots[(dev_idx - 1) as usize].as_mut()
        } else {
            None
        };
        if let Some(dev) = target {
            let notes: Vec<[u8; 20]> = dev.faults.prepend_notifications.drain(..).collect();
            let rep = dev.handle(dev_idx, feat_idx, fn_id, sw_id, params);
            for n in notes {
                st.rx.push_back(n.to_vec());
            }
            st.rx.push_back(rep.to_vec());
        } else {
            let mut err = [0u8; 20];
            err[0] = 0x11;
            err[1] = dev_idx;
            err[2] = 0x8F;
            err[3] = feat_idx;
            err[4] = buf[3];
            err[5] = 0x08;
            st.rx.push_back(err.to_vec());
        }
        Ok(())
    }
    fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
        let mut st = self.inner.lock().unwrap();
        let Some(frame) = st.rx.pop_front() else {
            bail!("timeout");
        };
        let n = frame.len().min(buf.len());
        buf[..n].copy_from_slice(&frame[..n]);
        Ok(n)
    }
    fn input_report_max_len(&self) -> usize {
        20
    }
    fn wire_lock(&self) -> Option<Arc<WireLock>> {
        Some(self.wire.clone())
    }
}

#[test]
fn virtual_hidpp_direct_mouse_fault_injection_and_readback_verification() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut dev = VirtualHidppDevice::superlight("Logitech G PRO X SUPERLIGHT 2");
    for seq in 0..4u8 {
        let mut note = [0u8; 20];
        note[0] = 0x11;
        note[1] = 0xFF;
        note[2] = 0x03;
        note[3] = 0x10; // fn=1, swId=0 (async notification)
        note[4] = seq;
        dev.faults.prepend_notifications.push(note);
    }
    let hw = VirtualLightspeedReceiver::direct(dev);

    let table = hidpp::enumerate_features(&hw, 0xFF).expect("feature table");
    assert_eq!(table.entries.len(), 6);
    let backend = HidppBackend {
        transport: &hw,
        index: 0xFF,
        name: Some("Logitech G PRO X SUPERLIGHT 2".into()),
        features: table,
        sensor: 0,
    };
    let dev_dyn: &dyn CapabilityBackend = &backend;
    assert_eq!(dev_dyn.read_battery().unwrap().percent, 84);
    assert!(dev_dyn.read_battery().unwrap().charging);
    assert_eq!(dev_dyn.write_dpi_verified(1600, 1200).unwrap().x, 1600);
    assert_eq!(dev_dyn.write_polling_verified(500).unwrap(), 500);

    hw.inner.lock().unwrap().direct.as_mut().unwrap().faults.readback_override_dpi = Some((800, 800));
    let err = dev_dyn.write_dpi_verified(3200, 3200).unwrap_err();
    assert!(err.to_string().contains("DPI read-back mismatch"), "{err}");

    hw.inner.lock().unwrap().direct.as_mut().unwrap().faults.readback_override_dpi = None;
    hw.inner.lock().unwrap().direct.as_mut().unwrap().faults.busy_next = true;
    assert!(dev_dyn.write_polling_verified(1000).is_err());
}

#[test]
fn virtual_lightspeed_receiver_enumerates_multiple_slots_skipping_empty() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut slots: [Option<VirtualHidppDevice>; 6] = Default::default();
    slots[1] = Some(VirtualHidppDevice::superlight("G502 X PLUS"));
    slots[4] = Some(VirtualHidppDevice::superlight("G915 X TKL"));
    let rx = VirtualLightspeedReceiver::receiver(slots);

    let paired = hidpp::enumerate_receiver_slots(&rx);
    assert_eq!(paired.len(), 2);
    assert_eq!(paired[0].slot, 2);
    assert_eq!(paired[0].name.as_deref(), Some("G502 X PLUS"));
    assert!(paired[0].features.as_ref().unwrap().supports(FEATURE_EXTENDED_DPI));
    assert_eq!(paired[1].slot, 5);
    assert_eq!(paired[1].name.as_deref(), Some("G915 X TKL"));
}

// ── 2. Stateful Virtual Vial QMK Keyboard (`0xFF60/0x61`) ────────────────────────────────────

struct VialInner {
    via_protocol: u16,
    vial_protocol: u32,
    uid: [u8; 8],
    has_vialrgb: bool,
    definition: Vec<u8>,
    layers: u8,
    encoders: BTreeMap<(u8, u8), (u16, u16)>,
    unlocked: bool,
    rx: VecDeque<[u8; 33]>,
}

struct VirtualVialKeyboard {
    inner: Mutex<VialInner>,
    wire: Arc<WireLock>,
}

impl VirtualVialKeyboard {
    fn keychron_q1_vial(def_bytes: Vec<u8>) -> Self {
        let mut encoders = BTreeMap::new();
        encoders.insert((0, 0), (0x0080, 0x0081));
        Self {
            inner: Mutex::new(VialInner {
                via_protocol: 0x0009,
                vial_protocol: 6,
                uid: [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x23, 0x45, 0x67],
                has_vialrgb: true,
                definition: def_bytes,
                layers: 4,
                encoders,
                unlocked: false,
                rx: VecDeque::new(),
            }),
            wire: Arc::new(WireLock::new_local()),
        }
    }
}

impl Transport for VirtualVialKeyboard {
    fn set_feature(&self, _buf: &[u8]) -> Result<()> {
        bail!("VIA/Vial uses Raw HID output/input")
    }
    fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> {
        bail!("VIA/Vial uses Raw HID output/input")
    }
    fn write_output(&self, buf: &[u8]) -> Result<()> {
        let data = if buf.len() == 33 && buf[0] == 0 {
            &buf[1..33]
        } else if buf.len() == 32 {
            buf
        } else {
            bail!("unexpected VIA frame length {}", buf.len());
        };
        let mut st = self.inner.lock().unwrap();
        let mut rep = [0u8; 33];
        let out = &mut rep[1..33];
        match data[0] {
            0x01 => {
                out[0] = 0x01;
                let [hi, lo] = st.via_protocol.to_be_bytes();
                out[1] = hi;
                out[2] = lo;
            }
            0x11 => {
                out[0] = 0x11;
                out[1] = st.layers;
            }
            0xFE => match data[1] {
                0x00 => {
                    out[0..4].copy_from_slice(&st.vial_protocol.to_le_bytes());
                    out[4..12].copy_from_slice(&st.uid);
                    out[12] = u8::from(st.has_vialrgb);
                }
                0x01 => {
                    out[0..4].copy_from_slice(&(st.definition.len() as u32).to_le_bytes());
                }
                0x02 => {
                    let page = u16::from_le_bytes([data[2], data[3]]) as usize;
                    let start = page * 32;
                    if start < st.definition.len() {
                        let end = (start + 32).min(st.definition.len());
                        out[..end - start].copy_from_slice(&st.definition[start..end]);
                    }
                }
                0x03 => {
                    let (cw, ccw) = st.encoders.get(&(data[2], data[3])).copied().unwrap_or((0, 0));
                    out[0..2].copy_from_slice(&cw.to_be_bytes());
                    out[2..4].copy_from_slice(&ccw.to_be_bytes());
                }
                0x05 => {
                    out.fill(0xFF);
                    out[0] = u8::from(st.unlocked);
                    out[1] = 0;
                }
                _ => {
                    out[0] = 0xFF;
                    out[1] = data[1];
                }
            },
            _ => {
                out[0] = 0xFF;
            }
        }
        st.rx.push_back(rep);
        Ok(())
    }
    fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
        let mut st = self.inner.lock().unwrap();
        let Some(frame) = st.rx.pop_front() else {
            bail!("timeout");
        };
        let n = frame.len().min(buf.len());
        buf[..n].copy_from_slice(&frame[..n]);
        Ok(n)
    }
    fn input_report_max_len(&self) -> usize {
        33
    }
    fn wire_lock(&self) -> Option<Arc<WireLock>> {
        Some(self.wire.clone())
    }
}

#[test]
fn virtual_vial_keyboard_probe_chunked_definition_encoders_and_backend() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(br#"{"name":"Keychron Q1 Pro","matrix":{"rows":6,"cols":16},"encoders":1}"#)
        .unwrap();
    let payload = enc.finish().unwrap();
    assert!(payload.len() > 64, "ensure multi-page chunked transfer");

    let kb = VirtualVialKeyboard::keychron_q1_vial(payload.clone());
    let backend = ViaBackend::from_transport(&kb, Some("Keychron Q1 Pro".into())).expect("via backend");
    let dyn_dev: &dyn CapabilityBackend = &backend;
    let desc = dyn_dev.describe();
    assert_eq!(desc.dialect, "via");
    assert!(desc.capabilities.contains(&"vial"));
    assert!(desc.capabilities.contains(&"vialrgb"));
    assert!(desc.capabilities.contains(&"vial-definition"));
    assert!(desc.capabilities.contains(&"dynamic-keymap"));

    let vial = backend.vial.as_ref().unwrap();
    assert_eq!(vial.protocol, 6);
    assert_eq!(vial.layer_count, Some(4));
    assert_eq!(vial.unlocked, Some(false));

    let downloaded = via::vial_get_definition_raw(&kb, vial.def_size).expect("download def");
    assert_eq!(downloaded, payload);
    assert_eq!(via::vial_get_encoder(&kb, 0, 0), Some((0x0080, 0x0081)));
}

// ── 3. Stateful Virtual HUTRR 84 HID LampArray 3D Lightbar (`0x59`) ──────────────────────────

const LAMPARRAY_LIGHTBAR_DESC: &[u8] = &[
    0x05, 0x59, // Usage Page (Lighting And Illumination)
    0x09, 0x01, // Usage (LampArray)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x01, 0x09, 0x02, 0xA1, 0x02,
    0x09, 0x03, 0x15, 0x00, 0x27, 0xFF, 0xFF, 0x00, 0x00, 0x75, 0x10, 0x95, 0x01, 0xB1, 0x03,
    0x09, 0x04, 0x09, 0x05, 0x09, 0x06, 0x09, 0x07, 0x09, 0x08,
    0x15, 0x00, 0x27, 0xFF, 0xFF, 0xFF, 0x7F, 0x75, 0x20, 0x95, 0x05, 0xB1, 0x03,
    0xC0,
    0x85, 0x02, 0x09, 0x20, 0xA1, 0x02,
    0x09, 0x21, 0x75, 0x10, 0x95, 0x01, 0xB1, 0x02,
    0xC0,
    0x85, 0x03, 0x09, 0x22, 0xA1, 0x02,
    0x09, 0x21, 0x75, 0x10, 0x95, 0x01, 0xB1, 0x02,
    0x09, 0x23, 0x09, 0x24, 0x09, 0x25, 0x09, 0x27, 0x09, 0x26,
    0x75, 0x20, 0x95, 0x05, 0xB1, 0x02,
    0x09, 0x28, 0x09, 0x29, 0x09, 0x2A, 0x09, 0x2B, 0x09, 0x2C, 0x09, 0x2D,
    0x75, 0x08, 0x95, 0x06, 0xB1, 0x02,
    0xC0,
    0x85, 0x04, 0x09, 0x50, 0xA1, 0x02,
    0x09, 0x03, 0x09, 0x55, 0x75, 0x08, 0x95, 0x02, 0xB1, 0x02,
    0x09, 0x21, 0x75, 0x10, 0x95, 0x04, 0xB1, 0x02,
    0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54,
    0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54,
    0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54,
    0x09, 0x51, 0x09, 0x52, 0x09, 0x53, 0x09, 0x54,
    0x75, 0x08, 0x95, 0x10, 0xB1, 0x02,
    0xC0,
    0x85, 0x05, 0x09, 0x70, 0xA1, 0x02,
    0x09, 0x71, 0x75, 0x08, 0x95, 0x01, 0xB1, 0x02,
    0xC0,
    0xC0,
];

struct VirtualLampArrayLightbar {
    selected_lamp: Mutex<u16>,
    autonomous: Mutex<u8>,
}

impl VirtualLampArrayLightbar {
    fn new() -> Self {
        Self {
            selected_lamp: Mutex::new(0),
            autonomous: Mutex::new(1),
        }
    }
}

impl Transport for VirtualLampArrayLightbar {
    fn feature_layout(&self) -> Result<FeatureLayout> {
        Ok(FeatureLayout::from_descriptor(LAMPARRAY_LIGHTBAR_DESC, 0))
    }
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        match buf.first().copied() {
            Some(2) if buf.len() >= 3 => {
                *self.selected_lamp.lock().unwrap() = u16::from_le_bytes([buf[1], buf[2]]);
            }
            Some(5) if buf.len() >= 2 => {
                *self.autonomous.lock().unwrap() = buf[1];
            }
            _ => {}
        }
        Ok(())
    }
    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        match buf.first().copied() {
            Some(1) => {
                let mut r = vec![1u8];
                r.extend_from_slice(&8u16.to_le_bytes());
                r.extend_from_slice(&400_000i32.to_le_bytes());
                r.extend_from_slice(&20_000i32.to_le_bytes());
                r.extend_from_slice(&30_000i32.to_le_bytes());
                r.extend_from_slice(&7u32.to_le_bytes());
                r.extend_from_slice(&16_000u32.to_le_bytes());
                let n = r.len().min(buf.len());
                buf[..n].copy_from_slice(&r[..n]);
                Ok(n)
            }
            Some(3) => {
                let id = *self.selected_lamp.lock().unwrap();
                let x_um = i32::from(id) * 50_000 + 25_000;
                let mut r = vec![3u8];
                r.extend_from_slice(&id.to_le_bytes());
                r.extend_from_slice(&x_um.to_le_bytes());
                r.extend_from_slice(&10_000i32.to_le_bytes());
                r.extend_from_slice(&15_000i32.to_le_bytes());
                r.extend_from_slice(&4_000u32.to_le_bytes());
                r.extend_from_slice(&0x02u32.to_le_bytes());
                r.extend_from_slice(&[255, 255, 255, 255, 1, 0]);
                let n = r.len().min(buf.len());
                buf[..n].copy_from_slice(&r[..n]);
                Ok(n)
            }
            _ => bail!("unsupported feature report id"),
        }
    }
}

#[test]
fn virtual_lamparray_3d_lightbar_surveys_and_projects_spatial3d_zone() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bar = VirtualLampArrayLightbar::new();
    let backend = LampArrayBackend::from_transport(&bar, Some("Chassis RGB Bar".into())).expect("survey");
    let dyn_dev: &dyn CapabilityBackend = &backend;
    let desc = dyn_dev.describe();
    assert_eq!(desc.dialect, "lamparray");
    assert!(desc.capabilities.contains(&"spatial-3d"));
    assert!(desc.capabilities.contains(&"autonomous-control"));
    assert_eq!(desc.zones.len(), 1);
    match &desc.zones[0] {
        ZoneGeometry::Spatial3D { positions_um, bounds_um } => {
            assert_eq!(*bounds_um, (400_000, 20_000, 30_000));
            assert_eq!(positions_um.len(), 8);
            assert_eq!(positions_um[0], (25_000, 10_000, 15_000));
            assert_eq!(positions_um[7], (375_000, 10_000, 15_000));
        }
        other => panic!("expected Spatial3D, got {other:?}"),
    }
    let placed = lamparray::place(&backend.survey.array, &backend.survey.lamps).expect("placed");
    assert_eq!((placed.0, placed.1, placed.2.len()), (1, 8, 8));
}

// ── 4. 512-Case Proptest Differential USB HID 1.11 Bit-Level Fuzzer ──────────────────────────

#[derive(Debug, Clone)]
struct FuzzField {
    page: u16,
    usage: u16,
    bits: u8,
    signed: bool,
    relative: bool,
    pad_bits: u8,
    push_pop: bool,
    value: i32,
}

fn push_short_item(out: &mut Vec<u8>, tag_type: u8, val: u32, signed: bool) {
    if signed {
        let s = val as i32;
        if let Ok(b) = i8::try_from(s) {
            out.push(tag_type | 1);
            out.push(b as u8);
        } else if let Ok(h) = i16::try_from(s) {
            out.push(tag_type | 2);
            out.extend_from_slice(&h.to_le_bytes());
        } else {
            out.push(tag_type | 3);
            out.extend_from_slice(&s.to_le_bytes());
        }
    } else if val <= 0xFF {
        out.push(tag_type | 1);
        out.push(val as u8);
    } else if val <= 0xFFFF {
        out.push(tag_type | 2);
        out.extend_from_slice(&(val as u16).to_le_bytes());
    } else {
        out.push(tag_type | 3);
        out.extend_from_slice(&val.to_le_bytes());
    }
}

fn pack_bits_le(buf: &mut [u8], bit_offset: usize, bits: u8, value: i32) {
    let raw = value as u32;
    for i in 0..usize::from(bits) {
        let b = bit_offset + i;
        if ((raw >> i) & 1) != 0 {
            buf[b / 8] |= 1 << (b % 8);
        }
    }
}

fn arb_field() -> impl Strategy<Value = FuzzField> {
    (
        prop_oneof![Just(0x0001u16), Just(0x0009u16), Just(0x000Cu16), Just(0xFF00u16)],
        1u16..=0x0080,
        1u8..=32,
        any::<bool>(),
        any::<bool>(),
        0u8..=13,
        any::<bool>(),
    )
        .prop_flat_map(|(page, usage, bits, signed, relative, pad_bits, push_pop)| {
            let (lo, hi) = if signed {
                if bits == 32 {
                    (i32::MIN, i32::MAX)
                } else {
                    (-(1i32 << (bits - 1)), (1i32 << (bits - 1)) - 1)
                }
            } else if bits >= 31 {
                (0i32, i32::MAX)
            } else {
                (0i32, (1i32 << bits) - 1)
            };
            (lo..=hi).prop_map(move |value| FuzzField {
                page,
                usage,
                bits,
                signed,
                relative,
                pad_bits,
                push_pop,
                value,
            })
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn differential_hid_descriptor_compiler_recovers_every_bit_identically(
        report_id in proptest::option::of(1u8..=120),
        fields in prop::collection::vec(arb_field(), 1..=18),
    ) {
        let mut desc = vec![0x05, 0x01, 0x09, 0x00, 0xA1, 0x01];
        if let Some(rid) = report_id {
            desc.extend_from_slice(&[0x85, rid]);
        }

        let mut total_bits = 0usize;
        for f in &fields {
            if f.push_pop {
                desc.push(0xA4);
                desc.extend_from_slice(&[0x05, 0x09, 0x75, 0x01, 0x95, 0x01]);
                desc.push(0xB4);
            }
            push_short_item(&mut desc, 0x04, u32::from(f.page), false);
            push_short_item(&mut desc, 0x08, u32::from(f.usage), false);
            let (lo, hi) = if f.signed {
                if f.bits == 32 {
                    (i32::MIN, i32::MAX)
                } else {
                    (-(1i32 << (f.bits - 1)), (1i32 << (f.bits - 1)) - 1)
                }
            } else if f.bits >= 31 {
                (0i32, i32::MAX)
            } else {
                (0i32, (1i32 << f.bits) - 1)
            };
            push_short_item(&mut desc, 0x14, lo as u32, true);
            push_short_item(&mut desc, 0x24, hi as u32, f.signed);
            push_short_item(&mut desc, 0x74, u32::from(f.bits), false);
            push_short_item(&mut desc, 0x94, 1, false);
            let flags = 0x02 | if f.relative { 0x04 } else { 0x00 };
            desc.extend_from_slice(&[0x81, flags]);
            total_bits += usize::from(f.bits);

            if f.pad_bits > 0 {
                push_short_item(&mut desc, 0x74, u32::from(f.pad_bits), false);
                push_short_item(&mut desc, 0x94, 1, false);
                desc.extend_from_slice(&[0x81, 0x03]);
                total_bits += usize::from(f.pad_bits);
            }
        }
        desc.push(0xC0);

        let payload_bytes = total_bits.div_ceil(8);
        let mut wire = if let Some(rid) = report_id {
            let mut v = vec![0u8; 1 + payload_bytes];
            v[0] = rid;
            v
        } else {
            vec![0u8; payload_bytes]
        };
        let payload_slice = if report_id.is_some() { &mut wire[1..] } else { &mut wire[..] };

        let mut cursor = 0usize;
        for f in &fields {
            pack_bits_le(payload_slice, cursor, f.bits, f.value);
            cursor += usize::from(f.bits) + usize::from(f.pad_bits);
        }

        let map = CompiledReportMap::from_descriptor(&desc);
        prop_assert_eq!(map.uses_report_ids, report_id.is_some());
        let rid = report_id.unwrap_or(0);
        prop_assert_eq!(map.report_bytes.get(&(ReportKind::Input, rid)), Some(&(payload_bytes as u16)));

        let decoded = map.decode_input(&wire);
        prop_assert_eq!(decoded.len(), fields.len());
        for (expected, got) in fields.iter().zip(decoded.iter()) {
            prop_assert_eq!(got.usage_page, expected.page);
            prop_assert_eq!(got.usage, expected.usage);
            prop_assert_eq!(got.value, expected.value);
            prop_assert_eq!(got.relative, expected.relative);
        }
    }
}

// ── 5. 6-Archetype Deterministic Raw-Byte Protocol Fingerprint Classifier ────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Archetype {
    HighRateMouse,
    Gamepad12Bit,
    RotaryDial,
    ViaVialKeyboard,
    HidppReceiver,
    LampArrayLightbar,
}

fn classify_raw_descriptor(desc: &[u8]) -> Option<Archetype> {
    let feat = FeatureLayout::from_descriptor(desc, 0);
    if feat.fields.iter().any(|f| f.usage.0 == lamparray::PAGE) {
        return Some(Archetype::LampArrayLightbar);
    }
    let map = CompiledReportMap::from_descriptor(desc);
    if map.vendor_pipes.iter().any(|p| p.usage_page == 0xFF60 && p.input_bytes == 32 && p.output_bytes == 32) {
        return Some(Archetype::ViaVialKeyboard);
    }
    if map.vendor_pipes.iter().any(|p| p.usage_page == 0xFF00 && (p.report_id == 0x10 || p.report_id == 0x11) && p.is_bidirectional()) {
        return Some(Archetype::HidppReceiver);
    }
    let all_in: Vec<_> = map.iter_input_fields().collect();
    if all_in.iter().any(|f| f.usage_page == 0x01 && f.usage == 0x37 && f.relative) {
        return Some(Archetype::RotaryDial);
    }
    if all_in.iter().any(|f| f.usage_page == 0x01 && f.usage == 0x30 && !f.relative && f.bit_size == 12 && f.logical_max == 4095) {
        return Some(Archetype::Gamepad12Bit);
    }
    if all_in.iter().any(|f| f.usage_page == 0x09)
        && all_in.iter().any(|f| f.usage_page == 0x01 && f.usage == 0x30 && f.relative)
    {
        return Some(Archetype::HighRateMouse);
    }
    None
}

#[test]
fn raw_byte_fingerprint_classifier_identifies_six_peripheral_archetypes_without_vid_pid() {
    const MOUSE: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
        0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x05, 0x81, 0x02,
        0x75, 0x03, 0x95, 0x01, 0x81, 0x03,
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x06,
        0xC0,
    ];
    const GAMEPAD: &[u8] = &[
        0x05, 0x01, 0x09, 0x05, 0xA1, 0x01,
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xFF, 0x0F, 0x75, 0x0C, 0x95, 0x02, 0x81, 0x02,
        0xC0,
    ];
    const DIAL: &[u8] = &[
        0x05, 0x01, 0x09, 0x0E, 0xA1, 0x01,
        0x09, 0x37, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
        0xC0,
    ];
    const VIA: &[u8] = &[
        0x06, 0x60, 0xFF, 0x09, 0x61, 0xA1, 0x01,
        0x09, 0x62, 0x75, 0x08, 0x95, 0x20, 0x81, 0x02,
        0x09, 0x63, 0x75, 0x08, 0x95, 0x20, 0x91, 0x02,
        0xC0,
    ];
    const HIDPP: &[u8] = &[
        0x06, 0x00, 0xFF, 0x09, 0x02, 0xA1, 0x01,
        0x85, 0x11, 0x75, 0x08, 0x95, 0x13, 0x81, 0x02, 0x91, 0x02,
        0xC0,
    ];

    assert_eq!(classify_raw_descriptor(MOUSE), Some(Archetype::HighRateMouse));
    assert_eq!(classify_raw_descriptor(GAMEPAD), Some(Archetype::Gamepad12Bit));
    assert_eq!(classify_raw_descriptor(DIAL), Some(Archetype::RotaryDial));
    assert_eq!(classify_raw_descriptor(VIA), Some(Archetype::ViaVialKeyboard));
    assert_eq!(classify_raw_descriptor(HIDPP), Some(Archetype::HidppReceiver));
    assert_eq!(classify_raw_descriptor(LAMPARRAY_LIGHTBAR_DESC), Some(Archetype::LampArrayLightbar));
}

// ── Layer 2: Next-Tier HID++ 2.0, Vial Dynamic/Unlock, Router & Bit-Encoder Fuzzing ──────────

#[test]
fn virtual_hidpp_next_tier_reprog_smartshift_hires_and_hosts_info() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    use neuron::hidpp::{
        change_host, parse_diverted_buttons_event, parse_diverted_raw_xy_event,
        parse_hires_wheel_event, read_cid_count, read_cid_info, read_cid_reporting,
        read_hires_wheel_capability, read_hires_wheel_mode, read_hosts_info, read_smartshift,
        read_smartshift_capabilities, write_cid_reporting, write_hires_wheel_mode,
        write_smartshift, CidReportingPatch, FeatureTable, HiResWheelMode, HostBusType,
        HostOsType, OwnedHidppBackend, WheelMode, FEATURE_CHANGE_HOST, FEATURE_HIRES_WHEEL,
        FEATURE_HOSTS_INFO, FEATURE_REPROG_CONTROLS_V4, FEATURE_SMARTSHIFT_ENHANCED,
    };
    use neuron::facet::CapabilityBackend;

    struct NextTierMouse {
        last_cid_write: Mutex<Vec<u8>>,
        last_smartshift_write: Mutex<Vec<u8>>,
        last_host_switch: Mutex<Option<u8>>,
        wheel_mode: Mutex<u8>,
        torque: Mutex<u8>,
        hires_b0: Mutex<u8>,
        reply: Mutex<VecDeque<Vec<u8>>>,
    }

    impl Transport for NextTierMouse {
        fn set_feature(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, data: &[u8]) -> anyhow::Result<()> {
            if data.len() < 4 { return Ok(()); }
            let idx = data[1];
            let fidx = data[2];
            let fn_id = data[3] >> 4;
            let sw = data[3] & 0x0F;
            let args = &data[4..];
            let mut out = vec![0x11, idx, fidx, (fn_id << 4) | sw];
            match (fidx, fn_id) {
                // 0x1B04 ReprogControlsV4 at feature index 1
                (1, 0) => out.extend_from_slice(&[5u8]), // count = 5
                (1, 1) => {
                    // getCidInfo(slot) -> CID 0x00C3 (gesture button), TID 0x00A9, flags1=0x31, flags2=0x01
                    out.extend_from_slice(&[0x00, 0xC3, 0x00, 0xA9, 0x31, 0, 1, 0x03, 0x01]);
                }
                (1, 2) => {
                    // getCidReporting(0x00C3) -> divert=1, rawXY=1, remap=0
                    out.extend_from_slice(&[0x00, 0xC3, 0x11, 0x00, 0x00]);
                }
                (1, 3) => {
                    *self.last_cid_write.lock().unwrap() = args.to_vec();
                    out.extend_from_slice(&args[..args.len().min(5)]);
                }
                // 0x2111 SmartShiftEnhanced at feature index 2
                (2, 0) => out.extend_from_slice(&[0x01, 20, 50, 120]),
                (2, 1) => {
                    let m = *self.wheel_mode.lock().unwrap();
                    let t = *self.torque.lock().unwrap();
                    out.extend_from_slice(&[m, 20, t]);
                }
                (2, 2) => {
                    *self.last_smartshift_write.lock().unwrap() = args.to_vec();
                    if args[0] != 0 { *self.wheel_mode.lock().unwrap() = args[0]; }
                    if args[2] != 0 { *self.torque.lock().unwrap() = args[2]; }
                    out.extend_from_slice(&args[..args.len().min(3)]);
                }
                // 0x2121 HiResWheel at feature index 3
                (3, 0) => out.extend_from_slice(&[8, 0x0F, 24, 22]),
                (3, 1) => out.extend_from_slice(&[*self.hires_b0.lock().unwrap(), 1, 2]),
                (3, 2) => {
                    *self.hires_b0.lock().unwrap() = args[0];
                    out.extend_from_slice(&args[..args.len().min(3)]);
                }
                // 0x1815 HostsInfo at feature index 4
                (4, 0) => out.extend_from_slice(&[0x01, 0x00, 2, 0]), // can_get_name, 2 hosts, active=0
                (4, 1) => {
                    let h = args[0];
                    if h == 0 {
                        // paired, LogiBolt (5), name_len = 18 ("Workstation-Linux!")
                        out.extend_from_slice(&[0, 1, 5, 1, 18, 24]);
                    } else {
                        // empty slot
                        out.extend_from_slice(&[1, 0, 0, 0, 0, 24]);
                    }
                }
                (4, 3) => {
                    let h = args[0];
                    let off = usize::from(args[1]);
                    let full = b"Workstation-Linux!";
                    out.push(h);
                    out.push(args[1]);
                    let end = (off + 14).min(full.len());
                    if off < full.len() {
                        out.extend_from_slice(&full[off..end]);
                    }
                }
                (4, 7) => out.extend_from_slice(&[args[0], 3, 6, 0, 12, 0, 0]), // Linux 6.12.0
                // 0x1814 ChangeHost at feature index 5 (no reply!)
                (5, 1) => {
                    *self.last_host_switch.lock().unwrap() = Some(args[0]);
                    return Ok(());
                }
                _ => return Ok(()),
            }
            out.resize(20, 0);
            self.reply.lock().unwrap().push_back(out);
            Ok(())
        }
        fn read_input(&self, buf: &mut [u8], _: u32) -> anyhow::Result<usize> {
            let Some(pkt) = self.reply.lock().unwrap().pop_front() else {
                anyhow::bail!("empty");
            };
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }
        fn input_report_len(&self, id: u8) -> Option<usize> {
            match id { 0x10 => Some(7), 0x11 => Some(20), _ => None }
        }
        fn output_report_len(&self, id: u8) -> Option<usize> {
            match id { 0x10 => Some(7), 0x11 => Some(20), _ => None }
        }
    }

    let mouse = NextTierMouse {
        last_cid_write: Mutex::new(Vec::new()),
        last_smartshift_write: Mutex::new(Vec::new()),
        last_host_switch: Mutex::new(None),
        wheel_mode: Mutex::new(2), // Ratchet
        torque: Mutex::new(50),
        hires_b0: Mutex::new(0x02), // high_res=true
        reply: Mutex::new(VecDeque::new()),
    };

    let table = FeatureTable {
        entries: vec![
            neuron::hidpp::FeatureEntry { id: FEATURE_REPROG_CONTROLS_V4, index: 1, flags: 0, version: 4 },
            neuron::hidpp::FeatureEntry { id: FEATURE_SMARTSHIFT_ENHANCED, index: 2, flags: 0, version: 1 },
            neuron::hidpp::FeatureEntry { id: FEATURE_HIRES_WHEEL, index: 3, flags: 0, version: 1 },
            neuron::hidpp::FeatureEntry { id: FEATURE_HOSTS_INFO, index: 4, flags: 0, version: 1 },
            neuron::hidpp::FeatureEntry { id: FEATURE_CHANGE_HOST, index: 5, flags: 0, version: 1 },
        ],
    };

    // 0x1B04
    assert_eq!(read_cid_count(&mouse, 0xFF, &table), Some(5));
    let info = read_cid_info(&mouse, 0xFF, &table, 0).expect("cid info");
    assert_eq!(info.cid, 0x00C3);
    assert!(info.can_reprogram() && info.can_divert() && info.can_raw_xy());
    let rep = read_cid_reporting(&mouse, 0xFF, &table, 0x00C3).expect("cid reporting");
    assert!(rep.divert && rep.raw_xy && !rep.persist);
    write_cid_reporting(
        &mouse,
        0xFF,
        &table,
        0x00C3,
        CidReportingPatch {
            divert: Some(true),
            persist: None,
            raw_xy: Some(true),
            remap: None,
        },
    )
    .expect("setCidReporting");
    let raw_cid = mouse.last_cid_write.lock().unwrap().clone();
    // Flags byte: dvalid(0x02)|divert(0x01)|rvalid(0x20)|rawXY(0x10) = 0x33; byte[5] must be 0/omitted
    assert_eq!(&raw_cid[..5], &[0x00, 0xC3, 0x33, 0x00, 0x00]);
    assert_eq!(parse_diverted_buttons_event(&[0x00, 0xC3, 0x00, 0x52, 0x00, 0x00]), vec![0x00C3, 0x0052]);
    assert_eq!(parse_diverted_raw_xy_event(&[0xFF, 0xF6, 0x00, 0x14]), Some((-10, 20)));

    // 0x2111 SmartShiftEnhanced + MX Master 4 wheel_mode pass-through when setting torque only
    let caps = read_smartshift_capabilities(&mouse, 0xFF, &table).expect("caps");
    assert!(caps.tunable_torque && caps.max_force_gf == 120);
    write_smartshift(&mouse, 0xFF, &table, None, None, Some(85)).expect("torque write");
    let ss_write = mouse.last_smartshift_write.lock().unwrap().clone();
    assert_eq!(ss_write[0], 2, "must include current wheel_mode=Ratchet for MX Master 4 quirk");
    assert_eq!(ss_write[2], 85);
    let ss = read_smartshift(&mouse, 0xFF, &table).expect("smartshift");
    assert_eq!(ss.wheel_mode, WheelMode::Ratchet);
    assert_eq!(ss.tunable_torque, Some(85));

    // 0x2121 HiResWheel
    let wc = read_hires_wheel_capability(&mouse, 0xFF, &table).expect("wheel cap");
    assert_eq!(wc.multiplier, 8);
    assert!(wc.has_invert && wc.has_switch);
    write_hires_wheel_mode(
        &mouse,
        0xFF,
        &table,
        HiResWheelMode {
            target_hidpp: true,
            high_res: true,
            invert: true,
            analytics: false,
            priority: 1,
            rate: 2,
        },
    )
    .expect("setWheelMode");
    let wm = read_hires_wheel_mode(&mouse, 0xFF, &table).expect("getWheelMode");
    assert!(wm.target_hidpp && wm.high_res && wm.invert);
    let we = parse_hires_wheel_event(&[0x13, 0xFF, 0xE8, 0x00, 0x04]).expect("wheel ev");
    assert!(we.high_res && we.periods == 3 && we.delta_v == -24 && we.delta_h == 4);

    // 0x1815 HostsInfo (14-byte chunked name) + 0x1814 ChangeHost (fire-and-forget)
    let (cur, slots) = read_hosts_info(&mouse, 0xFF, &table).expect("hosts");
    assert_eq!(cur, 0);
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0].bus, HostBusType::LogiBolt);
    assert_eq!(slots[0].name.as_deref(), Some("Workstation-Linux!"));
    assert_eq!(slots[0].os, Some(HostOsType::Linux));
    assert!(!slots[1].paired);
    change_host(&mouse, 0xFF, &table, 1).expect("change_host");
    assert_eq!(*mouse.last_host_switch.lock().unwrap(), Some(1));

    // OwnedHidppBackend lives in Box<dyn CapabilityBackend>
    let owned: Box<dyn CapabilityBackend> = Box::new(OwnedHidppBackend {
        transport: Box::new(mouse),
        index: 0xFF,
        name: Some("MX Master Virtual".into()),
        features: table,
        sensor: 0,
    });
    let desc = owned.describe();
    assert!(desc.capabilities.contains(&"hosts-info"));
    assert!(desc.capabilities.contains(&"hires-wheel"));
}

#[test]
fn vial_unlock_status_fail_closed_and_dynamic_counts_and_xz_magic() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    use neuron::via::{
        is_valid_xz_header, vial_get_dynamic_counts, vial_get_unlock_status, VIAL_XZ_MAGIC,
    };

    assert!(is_valid_xz_header(&VIAL_XZ_MAGIC));
    assert!(!is_valid_xz_header(&[0xFF, 0x02, 0x00, 0x00, 0x00, 0x00]));

    struct ScriptedVial(Mutex<VecDeque<Vec<u8>>>);
    impl Transport for ScriptedVial {
        fn set_feature(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn read_input(&self, buf: &mut [u8], _: u32) -> anyhow::Result<usize> {
            let Some(pkt) = self.0.lock().unwrap().pop_front() else {
                anyhow::bail!("empty");
            };
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(n)
        }
    }

    // 1. Valid locked status with 2 unlock keys: (0,0) and (0,1), followed by 0xFF fill
    let mut unlock_ok = vec![0xFFu8; 32];
    unlock_ok[0] = 0; // locked
    unlock_ok[1] = 0; // not in progress
    unlock_ok[2] = 0;
    unlock_ok[3] = 0;
    unlock_ok[4] = 0;
    unlock_ok[5] = 1;

    // 2. Non-boolean garbage (0xFF in byte 0) must fail closed (None, NOT unlocked=true!)
    let unlock_garbage = vec![0xFFu8; 32];

    // 3. Dynamic counts: 8 tap-dance, 16 combos, 4 overrides, 2 alt-repeat, caps_word + layer_lock
    let mut dyn_counts = vec![0u8; 32];
    dyn_counts[0] = 8;
    dyn_counts[1] = 16;
    dyn_counts[2] = 4;
    dyn_counts[3] = 0x03; // feature flags: caps_word | layer_lock
    dyn_counts[4] = 2; // alt_repeat_key

    let t = ScriptedVial(Mutex::new(VecDeque::from([
        unlock_ok,
        unlock_garbage,
        dyn_counts,
    ])));

    let st = vial_get_unlock_status(&t).expect("valid unlock status");
    assert!(!st.unlocked && !st.in_progress);
    assert_eq!(st.keys, vec![(0, 0), (0, 1)]);

    assert!(
        vial_get_unlock_status(&t).is_none(),
        "0xFF status byte must fail closed rather than reporting unlocked=true"
    );

    let dc = vial_get_dynamic_counts(&t).expect("dynamic counts");
    assert_eq!(dc.tap_dance, 8);
    assert_eq!(dc.combo, 16);
    assert_eq!(dc.key_override, 4);
    assert_eq!(dc.alt_repeat_key, 2);
    assert!(dc.caps_word && dc.layer_lock);
}

#[test]
fn universal_router_deduplicates_transports_composes_os_battery_and_blocks_razer_hidpp_leak() {
    use neuron::ble_hid::{
        find_power_supply_battery_for_uniq, parse_hid_uevent, parse_windows_bthle_instance_id,
        HidBusType, TransportLink, TransportLinkKind,
    };
    use neuron::facet::BatteryInfo;
    use neuron::router::{classify_descriptor, CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::hid_schema::CompiledReportMap;

    // 1. OS uevent + Windows BTHLEDEVICE + sysfs power_supply correlation
    let uevent = parse_hid_uevent(
        "DRIVER=hid-generic\nHID_ID=0005:0000046D:0000B034\nHID_NAME=MX Master 3S\nHID_PHYS=aa:bb\nHID_UNIQ=C4:23:60:11:22:33\n",
    )
    .expect("uevent");
    assert_eq!(uevent.bus, HidBusType::Bluetooth);
    assert_eq!(uevent.vid, 0x046D);
    assert_eq!(uevent.pid, 0xB034);
    assert_eq!(
        parse_windows_bthle_instance_id(
            r"BTHLEDEVICE\{00001812-0000-1000-8000-00805F9B34FB}_DEV_VID&02046D_PID&B034\8&1234"
        ),
        Some((0x02, 0x046D, 0xB034))
    );

    let tmp_root = std::env::temp_dir().join(format!("neuron_ps_test_{}", std::process::id()));
    let ps_name = if cfg!(windows) {
        "hid-c4-23-60-11-22-33-battery-0"
    } else {
        "hid-c4:23:60:11:22:33-battery-0"
    };
    let ps_dir = tmp_root.join(ps_name);
    std::fs::create_dir_all(&ps_dir).unwrap();
    std::fs::write(ps_dir.join("capacity"), "77\n").unwrap();
    std::fs::write(ps_dir.join("status"), "Discharging\n").unwrap();
    let ps_batt = find_power_supply_battery_for_uniq(&tmp_root, "C4:23:60:11:22:33").expect("ps batt");
    assert_eq!(ps_batt.percent, 77);
    let _ = std::fs::remove_dir_all(&tmp_root);

    // 2. Cross-protocol safety: Razer 0xFF00 pipe MUST NEVER be classified as Hidpp20
    const VENDOR_FF00_DESC: &[u8] = &[
        0x06, 0x00, 0xFF, 0x09, 0x02, 0xA1, 0x01,
        0x85, 0x11, 0x75, 0x08, 0x95, 0x13, 0x81, 0x02, 0x91, 0x02,
        0xC0,
    ];
    let ff00_map = CompiledReportMap::from_descriptor(VENDOR_FF00_DESC);
    let razer_hints = classify_descriptor(0x1532, Some(&ff00_map), 91);
    assert!(razer_hints.contains(&DescriptorProbeHint::Razer));
    assert!(!razer_hints.contains(&DescriptorProbeHint::Hidpp20));
    let logi_hints = classify_descriptor(0x046D, Some(&ff00_map), 0);
    assert!(logi_hints.contains(&DescriptorProbeHint::Hidpp20));

    // 3. Multi-transport deduplication + standby OS battery fallback + identical BLE separation
    let bt_batt = BatteryInfo {
        percent: 82,
        charging: false,
        voltage_mv: None,
        source: "bluez-battery1",
    };
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let candidates = vec![
        CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::Bluetooth,
                os_unit_key: "bt-1".into(),
                vid: 0x046D,
                pid: 0xB034,
                serial: Some("SN-UNIT-ALPHA".into()),
                bt_mac: Some("aa:bb:cc:dd:ee:01".into()),
                pnp_id: None,
                os_battery: Some(bt_batt),
            },
            name: Some("Dual-Mode Mouse".into()),
            usage_page: 0,
            usage: 0,
            input_len: 0,
            output_len: 0,
            feature_len: 0,
            extra: None,
        },
        CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::WiredUsb,
                os_unit_key: "usb-1".into(),
                vid: 0x046D,
                pid: 0xC099,
                serial: Some("sn-unit-alpha".into()),
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
            name: Some("Dual-Mode Mouse".into()),
            usage_page: 0xFF00,
            usage: 0x02,
            input_len: 20,
            output_len: 20,
            feature_len: 0,
            extra: neuron::router::CandidateEndpointMeta {
                report_map: Some(std::sync::Arc::new(ff00_map)),
                ..neuron::router::CandidateEndpointMeta::default()
            }
            .into_opt_arc(),
        },
        // Two identical BLE mice with placeholder serial "00000000" -> MUST stay separate
        CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::Bluetooth,
                os_unit_key: "bt-a".into(),
                vid: 0x046D,
                pid: 0xB034,
                serial: Some("00000000".into()),
                bt_mac: Some("11:22:33:44:55:01".into()),
                pnp_id: None,
                os_battery: None,
            },
            name: Some("Clone A".into()),
            usage_page: 0,
            usage: 0,
            input_len: 0,
            output_len: 0,
            feature_len: 0,
            extra: None,
        },
        CandidateEndpoint {
            link: TransportLink {
                kind: TransportLinkKind::Bluetooth,
                os_unit_key: "bt-b".into(),
                vid: 0x046D,
                pid: 0xB034,
                serial: Some("00000000".into()),
                bt_mac: Some("11:22:33:44:55:02".into()),
                pnp_id: None,
                os_battery: None,
            },
            name: Some("Clone B".into()),
            usage_page: 0,
            usage: 0,
            input_len: 0,
            output_len: 0,
            feature_len: 0,
            extra: None,
        },
    ];

    let routed = UniversalDeviceRouter::route(&candidates, |_, _| None);
    assert_eq!(routed.len(), 3, "dual-mode collapses to 1 + 2 distinct BLE clones = 3");
    let alpha = routed
        .iter()
        .find(|d| d.unit.canonical_key == "serial:snunitalpha")
        .expect("alpha");
    assert_eq!(alpha.unit.active_link.kind, TransportLinkKind::WiredUsb);
    assert_eq!(alpha.unit.standby_links.len(), 1);
    assert_eq!(
        alpha.backend.read_battery().map(|b| (b.percent, b.source)),
        Some((82, "bluez-battery1")),
        "FallbackBatteryBackend must inherit standby BT battery when primary returns None"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]
    #[test]
    fn differential_bit_encoder_decoder_round_trip_no_clobber(
        report_id in 0u8..=4u8,
        bit_offset in 0u16..24u16,
        bit_size in 1u8..=32u8,
        signed in any::<bool>(),
        raw_val in any::<u32>(),
        guard_bits in 0u8..=0xFFu8,
    ) {
        use neuron::transport::hid_schema::{BitField, ReportKind};

        let f = BitField {
            kind: ReportKind::Output,
            report_id,
            bit_offset: u32::from(bit_offset),
            bit_size,
            usage_page: 0x01,
            usage: 0x30,
            logical_min: if signed { -(1i64 << (bit_size - 1)) } else { 0 },
            logical_max: if signed {
                (1i64 << (bit_size - 1)) - 1
            } else if bit_size == 32 {
                i64::from(u32::MAX)
            } else {
                (1i64 << bit_size) - 1
            },
            physical_min: 0,
            physical_max: 0,
            unit_exponent: 0,
            unit: 0,
            signed,
            relative: false,
            constant: false,
            variable: true,
            null_state: false,
            collection_type: 1,
            top_usage: (0x01, 0x05),
            parent_usage: (0x01, 0x05),
        };
        let payload_bytes = usize::from(bit_offset + u16::from(bit_size)).div_ceil(8) + 2;
        let total_len = payload_bytes + usize::from(report_id != 0);
        let mut buf = vec![guard_bits; total_len];
        if report_id != 0 {
            buf[0] = report_id;
        }
        let before = buf.clone();

        let mask = if bit_size == 32 { u32::MAX } else { (1u32 << bit_size) - 1 };
        let expected_u32 = raw_val & mask;
        prop_assert!(f.write_u32(&mut buf, expected_u32));
        prop_assert_eq!(f.extract_u32(&buf), Some(expected_u32));

        // Verify signed sign-extension round-trip
        if signed {
            let expected_i32 = if bit_size < 32 && (expected_u32 & (1u32 << (bit_size - 1))) != 0 {
                (expected_u32 | !mask) as i32
            } else {
                expected_u32 as i32
            };
            prop_assert_eq!(f.extract(&buf), Some(expected_i32));
            prop_assert!(f.write_i32(&mut buf, expected_i32));
            prop_assert_eq!(f.extract(&buf), Some(expected_i32));
        }

        // Verify trailing guard byte was NEVER clobbered
        prop_assert_eq!(buf[total_len - 1], before[total_len - 1]);
    }
}

// ── Layer 3: Cross-Platform HUTRR 63 Haptics, Physical Unit Scaling & Linux Sysfs Routing ───

#[test]
fn hutrr63_simple_haptics_controller_discovers_encodes_and_stops_without_vid_pid() {
    use neuron::facet::CapabilityBackend;
    use neuron::haptics_universal::{HapticsCommand, SimpleHapticsController};
    use neuron::transport::hid_schema::CompiledReportMap;

    const HAPTICS_DESC: &[u8] = &[
        0x05, 0x0E, // Usage Page (Haptics)
        0x09, 0x01, // Usage (Simple Haptic Controller)
        0xA1, 0x01, // Collection (Application)
        0x85, 0x04, //   Report ID (4)
        0x15, 0x00, //   Logical Minimum (0)
        0x26, 0xFF, 0x7F, // Logical Maximum (32767)
        0x75, 0x10, //   Report Size (16)
        0x95, 0x01, //   Report Count (1)
        0x09, 0x21, //   Usage (Manual Trigger)
        0x91, 0x02, //   Output (Data, Var, Abs)
        0x25, 0x64, //   Logical Maximum (100)
        0x75, 0x08, //   Report Size (8)
        0x95, 0x02, //   Report Count (2)
        0x09, 0x23, //   Usage (Intensity)
        0x09, 0x24, //   Usage (Repeat Count)
        0x91, 0x02, //   Output (Data, Var, Abs)
        0x26, 0xFF, 0x7F, // Logical Maximum (32767)
        0x75, 0x10, //   Report Size (16)
        0x95, 0x02, //   Report Count (2)
        0x09, 0x25, //   Usage (Retrigger Period)
        0x09, 0x28, //   Usage (Waveform Cutoff Time)
        0x91, 0x02, //   Output (Data, Var, Abs)
        0xC0,
    ];

    struct RecordingTransport(Mutex<Vec<Vec<u8>>>);
    impl Transport for RecordingTransport {
        fn set_feature(&self, _: &[u8]) -> anyhow::Result<()> { Ok(()) }
        fn get_feature(&self, _: &mut [u8]) -> anyhow::Result<usize> { Ok(0) }
        fn write_output(&self, data: &[u8]) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn read_input(&self, _: &mut [u8], _: u32) -> anyhow::Result<usize> { Ok(0) }
    }

    let map = CompiledReportMap::from_descriptor(HAPTICS_DESC);
    let ctrl = SimpleHapticsController::discover(&map, Some("Haptic Touchpad".into()))
        .expect("must discover HUTRR 63 ManualTrigger");
    assert_eq!(ctrl.report_id, 4);
    assert!(ctrl.has_intensity && ctrl.has_repeat_group);
    let desc = ctrl.describe();
    assert_eq!(desc.dialect, "hid-haptics");
    assert!(desc.capabilities.contains(&"haptics-repeat"));

    let rec = RecordingTransport(Mutex::new(Vec::new()));
    ctrl.send_trigger(
        &rec,
        HapticsCommand {
            waveform_ordinal: 3, // Click
            intensity_pct: 120,  // clamped to 100
            repeat_count: 1,
            retrigger_period_ms: 40,
            cutoff_ms: 500,
        },
    )
    .expect("descriptor-bounded HUTRR 63 trigger runs automatically");
    ctrl.stop(&rec).expect("stop remains allowed");

    // Enterprise VID allowlist still blocks unallowlisted controllers when vid is attached.
    let _policy_wr = TEST_POLICY_LOCK.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    struct PolicyReset(neuron::ambient_workplace::WorkplacePolicy);
    impl Drop for PolicyReset {
        fn drop(&mut self) {
            neuron::ambient_workplace::set_active_workplace_policy(self.0.clone());
        }
    }
    let prev = neuron::ambient_workplace::active_workplace_policy_arc();
    let mut allow_only = (*prev).clone();
    allow_only.vid_policy = neuron::ambient_workplace::VidPolicy::AllowList(vec![0x1532]);
    let _pol = PolicyReset((*prev).clone());
    neuron::ambient_workplace::set_active_workplace_policy(allow_only);
    let tagged = ctrl.clone().with_vid(Some(0x1234));
    assert!(tagged.send_trigger(&rec, HapticsCommand::one_shot(3, 50)).is_err());
    let allowed = ctrl.with_vid(Some(0x1532));
    allowed
        .send_trigger(&rec, HapticsCommand::one_shot(3, 50))
        .expect("allowlisted VID passes gate_write");

    let frames = rec.0.lock().unwrap().clone();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0], vec![0x04, 0x03, 0x00, 100, 1, 40, 0, 0xF4, 0x01]);
    assert_eq!(frames[1], vec![0x04, 0x02, 0x00, 0, 0, 0, 0, 0, 0]);
    assert_eq!(frames[2], vec![0x04, 0x03, 0x00, 50, 0, 0, 0, 0, 0]);
}

#[test]
fn hid_physical_unit_conversion_scales_logical_to_si_with_signed_exponent() {
    use neuron::transport::hid_schema::CompiledReportMap;

    // 10-bit touchpad X axis: Logical 0..=1000, Physical 0..=10000, Unit Exponent -2 (10^-2 cm = 0.1 mm -> 0..=100 cm)
    const TOUCHPAD_DESC: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
        0x09, 0x30,
        0x15, 0x00, 0x26, 0xE8, 0x03, // Logical 0..=1000
        0x35, 0x00, 0x46, 0x10, 0x27, // Physical 0..=10000
        0x55, 0x0E,                   // Unit Exponent = -2 (4-bit signed 0xE)
        0x65, 0x11,                   // Unit = SI Linear (cm)
        0x75, 0x10, 0x95, 0x01, 0x81, 0x02,
        0xC0,
    ];
    let map = CompiledReportMap::from_descriptor(TOUCHPAD_DESC);
    let field = &map.input_fields_for(0)[0];
    assert_eq!(field.unit_exponent, -2);
    assert!((field.to_physical(0).unwrap() - 0.0).abs() < 1e-9);
    assert!((field.to_physical(500).unwrap() - 50.0).abs() < 1e-9);
    assert!((field.to_physical(1000).unwrap() - 100.0).abs() < 1e-9);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_sysfs_enumerate_candidates_feeds_universal_router_end_to_end() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    use neuron::ble_hid::TransportLinkKind;
    use neuron::router::{DescriptorProbeHint, UniversalDeviceRouter};
    use neuron::transport::enumerate_candidates_in;

    const HIDPP_DESC: &[u8] = &[
        0x06, 0x00, 0xFF, 0x09, 0x02, 0xA1, 0x01,
        0x85, 0x11, 0x75, 0x08, 0x95, 0x13, 0x81, 0x02, 0x91, 0x02,
        0xC0,
    ];

    let root = std::env::temp_dir().join(format!("neuron_sysfs_router_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let hidraw_root = root.join("class/hidraw");
    let ps_root = root.join("class/power_supply");

    // USB interface with serial "SN-LOGI-99"
    let usb_dev = root.join("devices/usb1/1-1");
    let usb_hr = usb_dev.join("1-1:1.0/hidraw/hidraw0");
    std::fs::create_dir_all(usb_hr.join("device")).unwrap();
    std::fs::write(usb_dev.join("product"), "MX Master 3S\n").unwrap();
    std::fs::write(usb_dev.join("serial"), "SN-LOGI-99\n").unwrap();
    std::fs::write(
        usb_hr.join("device/uevent"),
        "HID_ID=0003:0000046D:0000C099\nHID_NAME=MX Master 3S\nHID_PHYS=usb-0000:00:14.0-1/input0\nHID_UNIQ=SN-LOGI-99\n",
    )
    .unwrap();
    std::fs::write(usb_hr.join("device/report_descriptor"), HIDPP_DESC).unwrap();

    // Bluetooth interface with BT MAC + matching /sys/class/power_supply battery
    let bt_hr = root.join("devices/virtual/hidraw/hidraw1");
    std::fs::create_dir_all(bt_hr.join("device")).unwrap();
    std::fs::write(
        bt_hr.join("device/uevent"),
        "HID_ID=0005:0000046D:0000B034\nHID_NAME=MX Master 3S BT\nHID_PHYS=aa:bb\nHID_UNIQ=AA:BB:CC:DD:EE:99\n",
    )
    .unwrap();
    std::fs::write(bt_hr.join("device/report_descriptor"), HIDPP_DESC).unwrap();

    std::fs::create_dir_all(&hidraw_root).unwrap();
    std::os::unix::fs::symlink(&usb_hr, hidraw_root.join("hidraw0")).unwrap();
    std::os::unix::fs::symlink(&bt_hr, hidraw_root.join("hidraw1")).unwrap();

    let ps_dir = ps_root.join("hid-aa:bb:cc:dd:ee:99-battery-0");
    std::fs::create_dir_all(&ps_dir).unwrap();
    std::fs::write(ps_dir.join("capacity"), "64\n").unwrap();
    std::fs::write(ps_dir.join("status"), "Charging\n").unwrap();

    let candidates = enumerate_candidates_in(&hidraw_root, &ps_root).expect("enumerate");
    assert_eq!(candidates.len(), 2);

    let routed = UniversalDeviceRouter::route(&candidates, |_, _| None);
    assert_eq!(routed.len(), 2);
    let bt = routed
        .iter()
        .find(|d| d.unit.active_link.kind == TransportLinkKind::Bluetooth)
        .expect("bt device");
    assert!(bt.hints.contains(&DescriptorProbeHint::Hidpp20));
    let batt = bt.backend.read_battery().expect("sysfs battery fallback");
    assert_eq!(batt.percent, 64);
    assert!(batt.charging);

    let usb = routed
        .iter()
        .find(|d| d.unit.active_link.kind == TransportLinkKind::WiredUsb)
        .expect("usb device");
    assert_eq!(usb.unit.canonical_key, "serial:snlogi99");
    assert!(usb.hints.contains(&DescriptorProbeHint::Hidpp20));

    let _ = std::fs::remove_dir_all(&root);
}

// ── Layer 4: Windows HIDP_CAPS Classification, Multi-Collection Ranking, Receiver Expansion & Hotplug ──

#[test]
fn windows_hidp_caps_classification_and_multi_collection_priority_ranking() {
    use neuron::ble_hid::{
        find_power_supply_battery_for_uniq, is_windows_bluetooth_hid_path,
        parse_windows_bthle_instance_id, TransportLink, TransportLinkKind,
    };
    use neuron::router::{
        classify_candidate, CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter,
    };

    // 1. Windows HID# BLE HOGP path (not just BTHLEDEVICE\) is detected & parsed
    let hid_bt_path = r"\\?\hid#{00001812-0000-1000-8000-00805f9b34fb}_dev_vid&02046d_pid&b034&col01#9&1234";
    assert!(is_windows_bluetooth_hid_path(hid_bt_path));
    assert_eq!(parse_windows_bthle_instance_id(hid_bt_path), Some((0x02, 0x046D, 0xB034)));
    assert!(!is_windows_bluetooth_hid_path(r"\\?\hid#vid_1532&pid_00b7&mi_00#7&1234"));

    // 2. Linux hidpp_battery_* serial_number matching
    let root = std::env::temp_dir().join(format!("neuron_hidpp_ps_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ps = root.join("hidpp_battery_3");
    std::fs::create_dir_all(&ps).unwrap();
    std::fs::write(ps.join("serial_number"), "ab-cd-ef-01\n").unwrap();
    std::fs::write(ps.join("capacity"), "53\n").unwrap();
    std::fs::write(ps.join("status"), "Discharging\n").unwrap();
    let b = find_power_supply_battery_for_uniq(&root, "AB-CD-EF-01").expect("hidpp_battery match");
    assert_eq!(b.percent, 53);
    let _ = std::fs::remove_dir_all(&root);

    // 3. Windows HIDP_CAPS-only (report_map: None) classification for all 5 protocols
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mk = |vid, up, u, il, ol, fl| CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            os_unit_key: "win-container:deadbeef".into(),
            vid,
            pid: 0x1234,
            serial: None,
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        },
        name: None,
        usage_page: up,
        usage: u,
        input_len: il,
        output_len: ol,
        feature_len: fl,
        extra: None,
    };
    assert!(classify_candidate(&mk(0x1234, 0x0059, 0x01, 0, 0, 20)).contains(&DescriptorProbeHint::LampArray));
    assert!(classify_candidate(&mk(0xFEED, 0xFF60, 0x61, 33, 33, 0)).contains(&DescriptorProbeHint::ViaVial));
    assert!(classify_candidate(&mk(0x046D, 0xFF00, 0x02, 20, 20, 0)).contains(&DescriptorProbeHint::Hidpp20));
    // Razer 0xFF00 with 91B feature report MUST be Razer and NEVER Hidpp20
    let razer_hints = classify_candidate(&mk(0x1532, 0xFF00, 0x02, 20, 20, 91));
    assert!(razer_hints.contains(&DescriptorProbeHint::Razer));
    assert!(!razer_hints.contains(&DescriptorProbeHint::Hidpp20));
    assert!(classify_candidate(&mk(0x045E, 0x000E, 0x01, 0, 9, 0)).contains(&DescriptorProbeHint::HidHaptics));

    // 4. Multi-collection ranking: Mouse 0x01/0x02 enumerated BEFORE Razer control must NOT shadow Razer
    let mouse_tlc = mk(0x1532, 0x0001, 0x02, 8, 0, 0);
    let razer_ctrl_tlc = mk(0x1532, 0xFF00, 0x02, 0, 0, 91);
    let routed = UniversalDeviceRouter::route(&[mouse_tlc, razer_ctrl_tlc], |_, _| None);
    assert_eq!(routed.len(), 1);
    assert!(
        routed[0].hints.contains(&DescriptorProbeHint::Razer),
        "control collection must outrank sibling mouse TLC under the same ContainerId"
    );
}

#[test]
fn universal_router_expands_multi_slot_hidpp_receiver_via_shared_transport() {
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    use neuron::ble_hid::{ResolvedUnit, TransportLink, TransportLinkKind};
    use neuron::router::UniversalDeviceRouter;

    let mut s1 = VirtualHidppDevice::superlight("G Pro X Superlight");
    s1.battery_pct = 88;
    s1.battery_charging = false;
    s1.dpi_x = 1600;
    s1.dpi_y = 1600;
    let mut s3 = VirtualHidppDevice::superlight("MX Keys Mini");
    s3.battery_pct = 42;
    s3.battery_charging = true;
    let mut slots: [Option<VirtualHidppDevice>; 6] = Default::default();
    slots[0] = Some(s1);
    slots[2] = Some(s3);
    let receiver = VirtualLightspeedReceiver::receiver(slots);

    let unit = ResolvedUnit {
        canonical_key: "serial:bolt-dongle-1".into(),
        active_link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            os_unit_key: "usb-bolt".into(),
            vid: 0x046D,
            pid: 0xC548,
            serial: Some("bolt-dongle-1".into()),
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        },
        standby_links: Vec::new(),
    };

    let expanded = UniversalDeviceRouter::expand_hidpp_receiver(Box::new(receiver), &unit);
    assert_eq!(expanded.len(), 2);
    assert_eq!(expanded[0].unit.canonical_key, "hidpp-slot:serial:bolt-dongle-1:1");
    assert_eq!(expanded[1].unit.canonical_key, "hidpp-slot:serial:bolt-dongle-1:3");
    assert_eq!(expanded[0].backend.read_battery().map(|b| b.percent), Some(88));
    assert_eq!(expanded[0].backend.read_dpi().map(|d| d.x), Some(1600));
    assert_eq!(expanded[1].backend.read_battery().map(|b| (b.percent, b.charging)), Some((42, true)));
}

#[test]
fn universal_session_reconciles_unplug_promotion_replug_and_standby_battery_refresh() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::facet::BatteryInfo;
    use neuron::router::{CandidateEndpoint, UniversalSession};
    use std::cell::Cell;

    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mk_link = |kind, key: &str, batt: Option<u8>| CandidateEndpoint {
        link: TransportLink {
            kind,
            os_unit_key: key.into(),
            vid: 0x046D,
            pid: 0xB034,
            serial: Some("SN-TRI-MODE".into()),
            bt_mac: None,
            pnp_id: None,
            os_battery: batt.map(|p| BatteryInfo {
                percent: p,
                charging: false,
                voltage_mv: None,
                source: "bluez-battery1",
            }),
        },
        name: Some("Tri-Mode Mouse".into()),
        usage_page: 0xFF00,
        usage: 0x02,
        input_len: 20,
        output_len: 20,
        feature_len: 0,
        extra: None,
    };

    let opens = Cell::new(0u32);
    let opener = |_: &CandidateEndpoint, _: &[neuron::router::DescriptorProbeHint]| {
        opens.set(opens.get() + 1);
        None
    };

    let mut session = UniversalSession::default();
    let usb = mk_link(TransportLinkKind::WiredUsb, "usb-1", None);
    let dongle = mk_link(TransportLinkKind::ProprietaryDongle, "dongle-1", None);
    let bt_91 = mk_link(TransportLinkKind::Bluetooth, "bt-1", Some(91));
    let bt_73 = mk_link(TransportLinkKind::Bluetooth, "bt-1", Some(73));

    // 1. Initial plug: WiredUsb wins, standby BT supplies 91% battery
    let d1 = session.reconcile(&[bt_91, dongle.clone(), usb.clone()], opener);
    assert_eq!(d1.added, vec!["serial:sntrimode"]);
    assert!(d1.promoted.is_empty() && d1.removed.is_empty());
    assert_eq!(opens.get(), 1);
    assert_eq!(session.read_battery("serial:sntrimode").map(|b| b.percent), Some(91));

    // 2. Refresh standby battery (91 -> 73) with same active link: ZERO re-opens!
    let d2 = session.reconcile(&[bt_73.clone(), dongle.clone(), usb.clone()], opener);
    assert!(d2.added.is_empty() && d2.removed.is_empty() && d2.promoted.is_empty());
    assert_eq!(opens.get(), 1, "unchanged active link must not re-open hardware");
    assert_eq!(session.read_battery("serial:sntrimode").map(|b| b.percent), Some(73));

    // 3. Unplug USB -> promotes ProprietaryDongle
    let d3 = session.reconcile(&[bt_73.clone(), dongle], opener);
    assert_eq!(d3.promoted.len(), 1);
    assert_eq!(d3.promoted[0].previous_kind, TransportLinkKind::WiredUsb);
    assert_eq!(d3.promoted[0].active_kind, TransportLinkKind::ProprietaryDongle);
    assert_eq!(opens.get(), 2);

    // 4. Unplug Dongle -> promotes Bluetooth
    let d4 = session.reconcile(std::slice::from_ref(&bt_73), opener);
    assert_eq!(d4.promoted.len(), 1);
    assert_eq!(d4.promoted[0].previous_kind, TransportLinkKind::ProprietaryDongle);
    assert_eq!(d4.promoted[0].active_kind, TransportLinkKind::Bluetooth);
    assert_eq!(opens.get(), 3);

    // 5. Re-plug USB -> promotes back to WiredUsb
    let d5 = session.reconcile(&[bt_73, usb], opener);
    assert_eq!(d5.promoted.len(), 1);
    assert_eq!(d5.promoted[0].previous_kind, TransportLinkKind::Bluetooth);
    assert_eq!(d5.promoted[0].active_kind, TransportLinkKind::WiredUsb);
    assert_eq!(opens.get(), 4);

    // 6. Full disconnect -> removed
    let d6 = session.reconcile(&[], opener);
    assert_eq!(d6.removed, vec!["serial:sntrimode"]);
    assert!(session.is_empty());
}

// ── Red-Team Regression Suite (P0/P1 Exploit Killers) ────────────────────────────────────────

#[test]
fn red_team_regression_killers_utf8_rollover_haptics_scaling_and_standby_dedup() {
    use neuron::ble_hid::{parse_windows_bthle_instance_id, TransportLink, TransportLinkKind};
    use neuron::haptics_universal::{HapticsCommand, SimpleHapticsController};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter, UniversalSession};
    use neuron::transport::hid_schema::{CompiledReportMap, HidEvent, HidStateTracker};

    // 1. P1 UTF-8 slice panic killer in parse_windows_bthle_instance_id
    assert_eq!(
        parse_windows_bthle_instance_id("BTHLEDEVICE\\DEV_VID&0\u{00E9}1234_PID&0001"),
        None
    );
    assert_eq!(
        parse_windows_bthle_instance_id("BTHLEDEVICE\\_PID&9999_DEV_VID&02046DFFFF_PID&0001"),
        None
    );

    // 2. P1 6KRO ErrorRollOver (0x01) must NOT release held keys or emit key 0x01
    const KBD_6KRO: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01,
        0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, 0x15, 0x00, 0x26, 0xFF, 0x00,
        0x75, 0x08, 0x95, 0x06, 0x81, 0x00,
        0xC0,
    ];
    let kbd_map = CompiledReportMap::from_descriptor(KBD_6KRO);
    let mut tracker = HidStateTracker::default();
    let ev1 = tracker.process_report(&kbd_map, &[0x04, 0x05, 0, 0, 0, 0]); // A, B pressed
    assert_eq!(ev1.len(), 2);
    // 7th key causes ErrorRollOver [0x01; 6] -> MUST emit ZERO events (preserve held A, B!)
    let ev_ro = tracker.process_report(&kbd_map, &[0x01, 0x01, 0x01, 0x01, 0x01, 0x01]);
    assert!(ev_ro.is_empty(), "ErrorRollOver must not release held keys or emit 0x01: {ev_ro:?}");
    // Release B -> only B released, A still held
    let ev2 = tracker.process_report(&kbd_map, &[0x04, 0, 0, 0, 0, 0]);
    assert_eq!(ev2, vec![HidEvent::Button { page: 0x07, usage: 0x05, pressed: false }]);

    // 3. P1 Haptics intensity scaling into 0..=255 + out-of-range ordinal rejection
    const HAPTICS_255: &[u8] = &[
        0x05, 0x0E, 0x09, 0x01, 0xA1, 0x01,
        0x15, 0x01, 0x25, 0x05, 0x75, 0x08, 0x95, 0x01, 0x09, 0x21, 0x91, 0x02, // ManualTrigger 1..=5
        0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x01, 0x09, 0x23, 0x91, 0x02, // Intensity 0..=255
        0xC0,
    ];
    let hmap = CompiledReportMap::from_descriptor(HAPTICS_255);
    let hctrl = SimpleHapticsController::discover(&hmap, None).expect("haptics");
    assert_eq!(hctrl.encode_trigger(HapticsCommand::one_shot(3, 100)), Some(vec![3, 255]));
    assert_eq!(hctrl.encode_trigger(HapticsCommand::one_shot(99, 50)), None);

    // 4. P1 Sibling Windows TLCs must NOT pollute standby_links + late control TLC triggers upgrade
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mk = |up, u, fl| CandidateEndpoint {
        link: TransportLink {
            kind: TransportLinkKind::WiredUsb,
            os_unit_key: "win-container:cafe".into(),
            vid: 0x1532,
            pid: 0x00B7,
            serial: None,
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        },
        name: None,
        usage_page: up,
        usage: u,
        input_len: 8,
        output_len: 0,
        feature_len: fl,
        extra: None,
    };
    let mouse = mk(0x01, 0x02, 0);
    let kbd = mk(0x01, 0x06, 0);
    let razer_ctrl = mk(0xFF00, 0x02, 91);
    let routed = UniversalDeviceRouter::route(&[mouse.clone(), kbd.clone(), razer_ctrl.clone()], |_, _| None);
    assert_eq!(routed.len(), 1);
    assert!(
        routed[0].unit.standby_links.is_empty(),
        "sibling TLCs sharing os_unit_key must NOT pollute standby_links!"
    );

    let mut sess = UniversalSession::default();
    let _ = sess.reconcile(std::slice::from_ref(&mouse), |_, _| None);
    assert_eq!(sess.hints("os:win-container:cafe"), Some(&[DescriptorProbeHint::GenericHid][..]));
    let _ = sess.reconcile(&[mouse, razer_ctrl], |_, _| None);
    assert!(
        sess.hints("os:win-container:cafe")
            .unwrap()
            .contains(&DescriptorProbeHint::Razer),
        "late-arriving sibling control TLC must upgrade hints out of GenericHid"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn red_team_p0_linux_usb_serial_never_climbs_onto_root_hub_pci_address() {
    use neuron::transport::enumerate_candidates_in;

    const MOUSE_DESC: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01,
        0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01,
        0x75, 0x01, 0x95, 0x03, 0x81, 0x02, 0x75, 0x05, 0x95, 0x01, 0x81, 0x03,
        0xC0,
    ];

    let root = std::env::temp_dir().join(format!("neuron_roothub_p0_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let hidraw_root = root.join("class/hidraw");
    let ps_root = root.join("class/power_supply");

    // Parent xHCI root hub has serial="0000:00:14.0" and product="xHCI Host Controller"
    let hub = root.join("devices/pci0000:00/0000:00:14.0/usb1");
    std::fs::create_dir_all(&hub).unwrap();
    std::fs::write(hub.join("serial"), "0000:00:14.0\n").unwrap();
    std::fs::write(hub.join("product"), "xHCI Host Controller\n").unwrap();
    std::fs::write(hub.join("uevent"), "DEVTYPE=usb_device\n").unwrap();

    // Child serial-less mouse under usb1/1-2 (NO serial file!)
    let dev = hub.join("1-2");
    let hr = dev.join("1-2:1.0/0003:1234:5678.0001/hidraw/hidraw0");
    std::fs::create_dir_all(hr.join("device")).unwrap();
    std::fs::write(dev.join("uevent"), "DEVTYPE=usb_device\n").unwrap();
    std::fs::write(dev.join("idVendor"), "1234\n").unwrap();
    std::fs::write(
        hr.join("device/uevent"),
        "HID_ID=0003:00001234:00005678\nHID_NAME=Serial-less Mouse\nHID_UNIQ=\n",
    )
    .unwrap();
    std::fs::write(hr.join("device/report_descriptor"), MOUSE_DESC).unwrap();

    std::fs::create_dir_all(&hidraw_root).unwrap();
    std::os::unix::fs::symlink(&hr, hidraw_root.join("hidraw0")).unwrap();

    let cands = enumerate_candidates_in(&hidraw_root, &ps_root).expect("enumerate");
    assert_eq!(cands.len(), 1);
    assert_eq!(
        cands[0].link.serial, None,
        "MUST NOT steal parent xHCI root hub PCI address as mouse serial!"
    );
    assert_eq!(
        cands[0].name.as_deref(),
        Some("Serial-less Mouse"),
        "MUST NOT steal parent xHCI Host Controller product name!"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn multi_endpoint_device_composes_primary_and_auxiliary_backends_without_dropping_sibling() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::facet::{CapabilityBackend, HardwareDescriptor};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint, UniversalDeviceRouter};

    struct StubBackend(&'static str, &'static [&'static str]);
    impl CapabilityBackend for StubBackend {
        fn describe(&self) -> HardwareDescriptor {
            HardwareDescriptor {
                dialect: self.0,
                name: Some(self.0.to_string()),
                capabilities: self.1.to_vec(),
                zones: Vec::new(),
            }
        }
    }

    let base_link = TransportLink {
        kind: TransportLinkKind::WiredUsb,
        vid: 0x1532,
        pid: 0x0266, // Razer Huntsman V2 Analog
        serial: Some("HUNTSMAN-SN-1".to_string()),
        bt_mac: None,
        os_unit_key: "usb-1-2".to_string(),
        os_battery: None,
        pnp_id: None,
    };

    // IF1 analog pipe (HallEffect p52) + IF2 Razer 91B control pipe (Razer p40)
    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let analog_ep = CandidateEndpoint {
        link: base_link.clone(),
        name: Some("Huntsman V2 Analog IF1".to_string()),
        usage_page: 0x0001,
        usage: 0x0000,
        input_len: 16,
        output_len: 0,
        feature_len: 0,
        extra: None,
    };
    let razer_ctrl_ep = CandidateEndpoint {
        link: base_link,
        name: Some("Huntsman V2 Analog IF2".to_string()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 0,
        output_len: 0,
        feature_len: 91,
        extra: None,
    };

    let probed = UniversalDeviceRouter::route(&[analog_ep, razer_ctrl_ep], |_cand, hints| {
        if hints.contains(&DescriptorProbeHint::Razer) {
            Some(Box::new(StubBackend("razer", &["lighting", "brightness"])))
        } else if hints.contains(&DescriptorProbeHint::HallEffect) {
            Some(Box::new(StubBackend("hall-effect", &["analog-keys"])))
        } else {
            None
        }
    });

    assert_eq!(probed.len(), 1, "both interfaces belong to one physical keyboard");
    let dev = &probed[0];
    assert!(dev.has_capability("analog-keys"), "primary HallEffect capability present");
    assert!(dev.has_capability("lighting"), "composed auxiliary Razer capability present");
    assert_eq!(dev.auxiliary_backends.len(), 1);
}

proptest::proptest! {
    #[test]
    fn fuzz_oem_rgb_and_kraken_collection_matchers_enforce_report_ids_and_bounds(
        vid in proptest::prop_oneof![
            proptest::strategy::Just(0x0B05u16),
            proptest::strategy::Just(0x048Du16),
            proptest::strategy::Just(0x0CF2u16),
            proptest::strategy::Just(0x043Eu16),
            proptest::strategy::Just(0x187Cu16),
            proptest::strategy::Just(0x1038u16),
            proptest::strategy::Just(0x03F0u16),
            proptest::strategy::Just(0x258Au16),
            proptest::strategy::Just(0x320Fu16),
            proptest::strategy::Just(0x1532u16),
            proptest::prelude::any::<u16>(),
        ],
        pid in proptest::prop_oneof![
            proptest::strategy::Just(0x1866u16),
            proptest::strategy::Just(0x19B6u16),
            proptest::strategy::Just(0x1B2Bu16),
            proptest::strategy::Just(0xC985u16),
            proptest::strategy::Just(0xC195u16),
            proptest::strategy::Just(0xC197u16),
            proptest::strategy::Just(0xC968u16),
            proptest::strategy::Just(0xCE00u16),
            proptest::strategy::Just(0x8910u16),
            proptest::strategy::Just(0xA102u16),
            proptest::strategy::Just(0x5130u16),
            proptest::strategy::Just(0x9A8Au16),
            proptest::strategy::Just(0x0550u16),
            proptest::strategy::Just(0x113Au16),
            proptest::strategy::Just(0x16E5u16),
            proptest::strategy::Just(0x0049u16),
            proptest::strategy::Just(0x5004u16),
            proptest::strategy::Just(0x0568u16),
            proptest::strategy::Just(0x0567u16),
            proptest::prelude::any::<u16>(),
        ],
        usage_page in proptest::prop_oneof![
            proptest::strategy::Just(0x0001u16),
            proptest::strategy::Just(0xFF00u16),
            proptest::strategy::Just(0xFF31u16),
            proptest::strategy::Just(0xFF5Au16),
            proptest::strategy::Just(0xFF72u16),
            proptest::strategy::Just(0xFF89u16),
            proptest::prelude::any::<u16>(),
        ],
        usage in proptest::prop_oneof![
            proptest::strategy::Just(0x0001u16),
            proptest::strategy::Just(0x0076u16),
            proptest::strategy::Just(0x0079u16),
            proptest::strategy::Just(0x0080u16),
            proptest::prelude::any::<u16>(),
        ],
        feature_len in 0u16..1024u16,
        output_len in 0u16..512u16,
        feat_entries in proptest::collection::vec((proptest::prelude::any::<u8>(), 0u16..1024u16), 0..4),
        out_entries in proptest::collection::vec((proptest::prelude::any::<u8>(), 0u16..512u16), 0..4),
        mi in 0u8..8u8,
    ) {
        use neuron::oem_rgb::{match_oem_rgb_collection, OemRgbFamily};
        use neuron::sensa::match_kraken_link;
        use neuron::transport::{DevicePath, HidDeviceInfo};

        let info = HidDeviceInfo {
            vid,
            pid,
            usage_page,
            usage,
            feature_len,
            input_len: 0,
            output_len,
            input_reports: std::collections::BTreeMap::new(),
            output_reports: out_entries.into_iter().collect(),
            feature_reports: feat_entries.into_iter().collect(),
            path: DevicePath::from_str_for_tests(&format!(r"\\?\hid#vid_{vid:04x}&pid_{pid:04x}&mi_{mi:02x}#fuzz#{{g}}")),
            product: String::new(),
        };

        let matched_oem = match_oem_rgb_collection(&info);
        if let Some(fam) = matched_oem {
            proptest::prop_assert!(info.usage_page >= 0xFF00);
            if fam == OemRgbFamily::AsusAura {
                proptest::prop_assert_eq!(info.usage_page, 0xFF31);
                proptest::prop_assert_eq!(info.usage, 0x0079);
                proptest::prop_assert!(info.supports_feature_report(0x5D, 64));
            }
            if fam == OemRgbFamily::LianLiSlInf {
                proptest::prop_assert!(info.supports_output_report(0xE0, 353));
            }
        }

        // Single-source-of-truth parity: router::classify_candidate emits OemRgb iff
        // oem_rgb::match_oem_rgb_collection matches the exact same collection descriptor.
        let cand = neuron::router::CandidateEndpoint {
            link: neuron::ble_hid::TransportLink {
                kind: neuron::ble_hid::TransportLinkKind::WiredUsb,
                os_unit_key: format!("fuzz:{vid:04x}:{pid:04x}"),
                vid,
                pid,
                serial: None,
                bt_mac: None,
                pnp_id: None,
                os_battery: None,
            },
            name: None,
            usage_page,
            usage,
            input_len: 0,
            output_len,
            feature_len,
            extra: neuron::router::CandidateEndpointMeta {
                device_path: Some(info.path.clone()),
                report_map: None,
                hid_meta: None,
                feature_reports: info.feature_reports.clone(),
                output_reports: info.output_reports.clone(),
            }
            .into_opt_arc(),
        };
        let router_hints = neuron::router::classify_candidate(&cand);
        proptest::prop_assert_eq!(
            router_hints.contains(&neuron::router::DescriptorProbeHint::OemRgb),
            matched_oem.is_some(),
            "router and match_oem_rgb_collection diverged on vid={:#06x} pid={:#06x} up={:#06x} u={:#06x}",
            vid,
            pid,
            usage_page,
            usage
        );
        if vid == 0x0B05 && usage_page == 0xFF31 {
            proptest::prop_assert!(
                !router_hints.contains(&neuron::router::DescriptorProbeHint::AsusRogWireless),
                "ASUS 0xFF31 Aura/EC collection must never be misclassified as AsusRogWireless"
            );
        }

        if let Some(_link) = match_kraken_link(&info) {
            proptest::prop_assert_eq!(info.vid, 0x1532);
            proptest::prop_assert!(info.supports_output_report(0x02, 64));
        }
    }
}

#[test]
fn router_permutation_invariance_and_fallback_prevent_sibling_shadowing() {
    use neuron::ble_hid::{TransportLink, TransportLinkKind};
    use neuron::facet::{CapabilityBackend, HardwareDescriptor};
    use neuron::router::{
        classify_candidate, CandidateEndpoint, CandidateEndpointMeta, DescriptorProbeHint,
        UniversalDeviceRouter, UniversalSession,
    };
    use neuron::transport::DevicePath;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    let _policy_rd = TEST_POLICY_LOCK.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    struct TaggedBackend(&'static str);
    impl CapabilityBackend for TaggedBackend {
        fn dialect(&self) -> &'static str {
            self.0
        }
        fn describe(&self) -> HardwareDescriptor {
            HardwareDescriptor {
                dialect: self.0,
                name: Some(self.0.to_string()),
                capabilities: vec!["lighting-rgb"],
                zones: Vec::new(),
            }
        }
    }

    let base_link = |vid: u16, pid: u16, key: &str| TransportLink {
        kind: TransportLinkKind::WiredUsb,
        os_unit_key: key.into(),
        vid,
        pid,
        serial: None,
        bt_mac: None,
        pnp_id: None,
        os_battery: None,
    };

    // 1. Lian Li SL-INF (0CF2:A102): decoy 65B feature sibling must NOT beat the real 353B 0xE0
    // output pipe in router ranking regardless of enumeration order.
    let lian_decoy = CandidateEndpoint {
        link: base_link(0x0CF2, 0xA102, "win-container:{lian-1}"),
        name: Some("Lian Li Decoy".into()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 64,
        output_len: 64,
        feature_len: 65,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_0cf2&pid_a102&col01#1#{g}")),
            feature_reports: BTreeMap::from([(0x01, 65)]),
            output_reports: BTreeMap::from([(0x01, 64)]),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    let lian_real = CandidateEndpoint {
        link: base_link(0x0CF2, 0xA102, "win-container:{lian-1}"),
        name: Some("Lian Li SL-INF".into()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 0,
        output_len: 353,
        feature_len: 0,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_0cf2&pid_a102&col02#1#{g}")),
            output_reports: BTreeMap::from([(0xE0, 353)]),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    assert!(!classify_candidate(&lian_decoy).contains(&DescriptorProbeHint::OemRgb));
    assert!(classify_candidate(&lian_real).contains(&DescriptorProbeHint::OemRgb));
    for order in [
        [lian_decoy.clone(), lian_real.clone()],
        [lian_real.clone(), lian_decoy.clone()],
    ] {
        let routed = UniversalDeviceRouter::route(&order, |cand, hints| {
            if hints.contains(&DescriptorProbeHint::OemRgb) {
                assert_eq!(cand.device_path(), lian_real.device_path());
                Some(Box::new(TaggedBackend("oem-keyboard-rgb")))
            } else {
                None
            }
        });
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].backend.dialect(), "oem-keyboard-rgb");
        assert!(routed[0].hints.contains(&DescriptorProbeHint::OemRgb));
    }

    // 1b. LG UltraGear (043E:9A8A): decoy 65B feature sibling with wrong Report ID gets only
    // GenericHid, so open_backend is ONLY ever invoked for the real 65B output 0x00 pipe.
    let lg_decoy = CandidateEndpoint {
        link: base_link(0x043E, 0x9A8A, "win-container:{lg-1}"),
        name: Some("LG Decoy".into()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 0,
        output_len: 64,
        feature_len: 65,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_043e&pid_9a8a&col01#1#{g}")),
            feature_reports: BTreeMap::from([(0x02, 65)]),
            output_reports: BTreeMap::from([(0x02, 64)]),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    let lg_real = CandidateEndpoint {
        link: base_link(0x043E, 0x9A8A, "win-container:{lg-1}"),
        name: Some("LG UltraGear".into()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 0,
        output_len: 65,
        feature_len: 0,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_043e&pid_9a8a&col02#1#{g}")),
            output_reports: BTreeMap::from([(0x00, 65)]),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    assert_eq!(classify_candidate(&lg_decoy), vec![DescriptorProbeHint::GenericHid]);
    assert!(classify_candidate(&lg_real).contains(&DescriptorProbeHint::OemRgb));
    for order in [
        [lg_decoy.clone(), lg_real.clone()],
        [lg_real.clone(), lg_decoy.clone()],
    ] {
        let routed = UniversalDeviceRouter::route(&order, |cand, hints| {
            if hints.contains(&DescriptorProbeHint::OemRgb) {
                assert_eq!(cand.device_path(), lg_real.device_path());
                Some(Box::new(TaggedBackend("oem-keyboard-rgb")))
            } else {
                None
            }
        });
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].backend.dialect(), "oem-keyboard-rgb");
    }

    // 2. ASUS 0B05:1866 3-TLC permutation invariance: 0x5A (0x0076) and 0x5E (0x0080) get neither
    // OemRgb nor AsusRogWireless, while 0x5D (0x0079) wins in all 6 orders.
    let mk_asus = |col: &str, usage: u16, rid: u8, out_len: u16| CandidateEndpoint {
        link: base_link(0x0B05, 0x1866, "win-container:{asus-1}"),
        name: Some("ITE Device(8910)".into()),
        usage_page: 0xFF31,
        usage,
        input_len: 6,
        output_len: out_len,
        feature_len: 64,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(&format!(
                r"\\?\hid#vid_0b05&pid_1866&{col}#1#{{g}}"
            ))),
            feature_reports: BTreeMap::from([(rid, 64)]),
            output_reports: if out_len > 0 {
                BTreeMap::from([(rid, out_len)])
            } else {
                BTreeMap::new()
            },
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    let asus_5a = mk_asus("col01", 0x0076, 0x5A, 0);
    let asus_5d = mk_asus("col02", 0x0079, 0x5D, 64);
    let asus_5e = mk_asus("col03", 0x0080, 0x5E, 0);
    for [a, b, c] in [
        [&asus_5a, &asus_5d, &asus_5e],
        [&asus_5a, &asus_5e, &asus_5d],
        [&asus_5d, &asus_5a, &asus_5e],
        [&asus_5d, &asus_5e, &asus_5a],
        [&asus_5e, &asus_5a, &asus_5d],
        [&asus_5e, &asus_5d, &asus_5a],
    ] {
        let routed = UniversalDeviceRouter::route(&[a.clone(), b.clone(), c.clone()], |cand, _| {
            Some(Box::new(TaggedBackend(
                if cand.device_path() == asus_5d.device_path() {
                    "oem-keyboard-rgb"
                } else {
                    "wrong"
                },
            )))
        });
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].backend.dialect(), "oem-keyboard-rgb");
        assert!(routed[0].hints.contains(&DescriptorProbeHint::OemRgb));
    }

    // 3. Primary-open-failure fallback + zero re-probe churn on subsequent UniversalSession ticks:
    // two Razer 91B collections share the same win-container and identical caps; col01 fails open
    // (returns None), col02 succeeds — device must NOT degrade to hid-generic and must be strictly
    // permutation-invariant across [col01, col02] vs [col02, col01].
    let rz_col01 = CandidateEndpoint {
        link: base_link(0x1532, 0x00A8, "win-container:{naga-1}"),
        name: Some("Naga Col01".into()),
        usage_page: 0xFF00,
        usage: 0x0001,
        input_len: 0,
        output_len: 0,
        feature_len: 91,
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&col01#1#{g}")),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
    };
    let rz_col02 = CandidateEndpoint {
        name: Some("Naga Col02".into()),
        extra: CandidateEndpointMeta {
            device_path: Some(DevicePath::from_str_for_tests(r"\\?\hid#vid_1532&pid_00a8&col02#1#{g}")),
            ..CandidateEndpointMeta::default()
        }
        .into_opt_arc(),
        ..rz_col01.clone()
    };
    for order in [
        [rz_col01.clone(), rz_col02.clone()],
        [rz_col02.clone(), rz_col01.clone()],
    ] {
        let tried = std::cell::RefCell::new(Vec::new());
        let routed = UniversalDeviceRouter::route(&order, |cand, _| {
            tried.borrow_mut().push(cand.device_path().cloned());
            if cand.device_path() == rz_col02.device_path() {
                Some(Box::new(TaggedBackend("razer")))
            } else {
                None
            }
        });
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].backend.dialect(), "razer");
        // col01 sorts before col02 by Reverse(device_path), fails open, then falls back to col02.
        assert_eq!(
            tried.into_inner(),
            vec![rz_col01.device_path().cloned(), rz_col02.device_path().cloned()]
        );
    }

    let opens = Cell::new(0u32);
    let mut session = UniversalSession::default();
    let col02_path = rz_col02.device_path().cloned();
    let opener = |cand: &CandidateEndpoint, _: &[DescriptorProbeHint]| -> Option<Box<dyn CapabilityBackend>> {
        opens.set(opens.get() + 1);
        if cand.device_path() == col02_path.as_ref() {
            Some(Box::new(TaggedBackend("razer")))
        } else {
            None
        }
    };
    let d1 = session.reconcile(&[rz_col02.clone(), rz_col01.clone()], opener);
    assert_eq!(d1.added.len(), 1);
    assert_eq!(session.backend(&d1.added[0]).map(|b| b.dialect()), Some("razer"));
    let opens_after_first = opens.get();
    // Second tick with unchanged endpoints must NOT re-open or churn!
    let d2 = session.reconcile(&[rz_col01, rz_col02], opener);
    assert!(d2.added.is_empty() && d2.promoted.is_empty() && d2.removed.is_empty());
    assert_eq!(opens.get(), opens_after_first, "stable fallback primary must not churn re-opens");
}
