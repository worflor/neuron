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
use std::sync::{Arc, Mutex};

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
    let all_in: Vec<_> = map.input_fields.values().flat_map(|v| v.iter()).collect();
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
