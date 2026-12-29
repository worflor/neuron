// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! LampArray against a modelled device. The model keeps its own byte offsets, taken from
//! Microsoft's reference descriptor (ArduinoHidForWindows `LampArrayReportDescriptor.h`), and
//! behaves as HUT 1.4 §26 says a device must: it ignores a whole update carrying a lamp id it
//! doesn't have, a repeated id, or a channel above a lamp's level count, buffers updates until one
//! carries the complete flag, and ignores updates while its own effect runs.

#![cfg(test)]

use super::*;
use crate::lighting::Lights;
use crate::transport::DevicePath;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

// ── a descriptor, item by item ──────────────────────────────────────────────────────────────────

fn short(tag: u8, kind: u8, v: u32) -> Vec<u8> {
    let bytes: Vec<u8> = match v {
        0..=0xFF => vec![v as u8],
        0x100..=0xFFFF => (v as u16).to_le_bytes().to_vec(),
        _ => v.to_le_bytes().to_vec(),
    };
    let size = match bytes.len() { 1 => 1, 2 => 2, _ => 3 };
    let mut out = vec![(tag << 4) | (kind << 2) | size];
    out.extend(bytes);
    out
}
fn page(p: u32) -> Vec<u8> { short(0x0, 1, p) }
fn logical_max(v: u32) -> Vec<u8> { short(0x2, 1, v) }
fn size(bits: u32) -> Vec<u8> { short(0x7, 1, bits) }
fn report(id: u8) -> Vec<u8> { short(0x8, 1, u32::from(id)) }
fn count(n: u32) -> Vec<u8> { short(0x9, 1, n) }
fn usage(u: u16) -> Vec<u8> { short(0x0, 2, u32::from(u)) }
fn collection(kind: u8) -> Vec<u8> { short(0xA, 0, u32::from(kind)) }
fn end() -> Vec<u8> { vec![0xC0] }
/// A Feature main item: Data,Var,Abs; or Cnst for padding.
fn feature(constant: bool) -> Vec<u8> { short(0xB, 0, if constant { 0x03 } else { 0x02 }) }

fn values(usages: &[u16], bits: u32) -> Vec<u8> {
    let mut v: Vec<u8> = usages.iter().flat_map(|&u| usage(u)).collect();
    v.extend(logical_max(if bits >= 32 { 0x7FFF_FFFF } else { (1 << bits) - 1 }));
    v.extend(size(bits));
    v.extend(count(usages.len() as u32));
    v.extend(feature(false));
    v
}

/// How a modelled device lays out its reports. `standard()` is Microsoft's reference layout.
#[derive(Clone, Copy)]
struct Shape {
    ids: [u8; 6],
    slots: usize,
    channel_bytes: usize,
    /// Padding bytes after the multi-update flags.
    pad: usize,
    range: bool,
    control: bool,
}

impl Shape {
    fn standard() -> Self {
        Shape { ids: [1, 2, 3, 4, 5, 6], slots: 8, channel_bytes: 1, pad: 0, range: true, control: true }
    }

    fn descriptor(&self) -> Vec<u8> {
        let [attr, req, resp, multi, range, ctl] = self.ids;
        let cbits = (self.channel_bytes * 8) as u32;
        let mut d = Vec::new();
        d.extend(page(0x59));
        d.extend(usage(LAMP_ARRAY));
        d.extend(collection(0x01));
        let logical = |d: &mut Vec<u8>, id: u8, u: u16, body: Vec<u8>| {
            d.extend(report(id));
            d.extend(usage(u));
            d.extend(collection(0x02));
            d.extend(body);
            d.extend(end());
        };
        logical(&mut d, attr, ATTRIBUTES_REPORT, [values(&[LAMP_COUNT], 16), values(&[BOX_WIDTH, BOX_HEIGHT, BOX_DEPTH, KIND, MIN_UPDATE_INTERVAL], 32)].concat());
        logical(&mut d, req, REQUEST_REPORT, values(&[LAMP_ID], 16));
        logical(
            &mut d,
            resp,
            RESPONSE_REPORT,
            [
                values(&[LAMP_ID], 16),
                // Latency before purposes: descriptor order, not usage order.
                values(&[POSITION_X, POSITION_Y, POSITION_Z, UPDATE_LATENCY, PURPOSES], 32),
                values(&[0x28, 0x29, 0x2A, 0x2B, IS_PROGRAMMABLE, INPUT_BINDING], 8),
            ]
            .concat(),
        );
        let mut m = [values(&[LAMP_COUNT], 8), values(&[UPDATE_FLAGS], 8)].concat();
        if self.pad > 0 {
            m.extend(size(8));
            m.extend(count(self.pad as u32));
            m.extend(feature(true));
        }
        m.extend(usage(LAMP_ID));
        m.extend(logical_max(0xFFFF));
        m.extend(size(16));
        m.extend(count(self.slots as u32));
        m.extend(feature(false));
        let rgbi: Vec<u16> = (0..self.slots).flat_map(|_| CHANNELS).collect();
        m.extend(values(&rgbi, cbits));
        logical(&mut d, multi, MULTI_UPDATE_REPORT, m);
        if self.range {
            logical(&mut d, range, RANGE_UPDATE_REPORT, [values(&[UPDATE_FLAGS], 8), values(&[LAMP_ID_START, LAMP_ID_END], 16), values(&CHANNELS, cbits)].concat());
        }
        if self.control {
            logical(&mut d, ctl, CONTROL_REPORT, values(&[AUTONOMOUS_MODE], 8));
        }
        d.extend(end());
        d
    }
}

// ── the modelled device ─────────────────────────────────────────────────────────────────────────

fn lamp(id: u16, x: i32, y: i32, binding: u32) -> Lamp {
    Lamp { id, position: [x, y, 0], purposes: 1, update_latency_us: 4000, levels: [255, 255, 255, 1], programmable: true, binding }
}

#[derive(Default)]
struct State {
    cursor: u16,
    autonomous: bool,
    pending: HashMap<u16, [u32; 4]>,
    shown: HashMap<u16, [u32; 4]>,
    ignored: usize,
    sets: Vec<Vec<u8>>,
    stamps: Vec<Instant>,
}

struct Device {
    shape: Shape,
    array: Array,
    lamps: Vec<Lamp>,
    /// Answers every lamp request with lamp 0.
    deaf: bool,
    control_reads: bool,
    keeps_effect: bool,
    st: Mutex<State>,
}

impl Device {
    fn new(shape: Shape, array: Array, lamps: Vec<Lamp>) -> Arc<Device> {
        Arc::new(Device { shape, array, lamps, deaf: false, control_reads: true, keeps_effect: false, st: Mutex::new(State { autonomous: true, ..State::default() }) })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    fn sets_to(&self, id: u8) -> Vec<Vec<u8>> {
        self.st().sets.iter().filter(|s| s[0] == id).cloned().collect()
    }

    fn channel(&self, d: &[u8], at: usize) -> u32 {
        (0..self.shape.channel_bytes).fold(0, |v, i| v | (u32::from(d[at + i]) << (8 * i)))
    }

    fn fits(&self, id: u16, rgbi: [u32; 4]) -> bool {
        self.lamps.get(usize::from(id)).is_some_and(|l| (0..4).all(|k| rgbi[k] <= l.levels[k]))
    }

    fn update(&self, st: &mut State, writes: Vec<(u16, [u32; 4])>, complete: bool) {
        let mut ids: Vec<u16> = writes.iter().map(|w| w.0).collect();
        ids.sort_unstable();
        ids.dedup();
        if st.autonomous || ids.len() != writes.len() || writes.iter().any(|&(id, c)| !self.fits(id, c)) {
            st.ignored += 1;
            return;
        }
        st.pending.extend(writes);
        if complete {
            let p: Vec<_> = st.pending.drain().collect();
            st.shown.extend(p);
        }
    }
}

struct Wire(Arc<Device>);

fn u16_at(d: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([d[at], d[at + 1]])
}

impl Transport for Wire {
    fn feature_layout(&self) -> Result<FeatureLayout> {
        Ok(FeatureLayout::from_descriptor(&self.0.shape.descriptor(), 0))
    }

    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        let dev = &self.0;
        let [_, req, _, multi, range, ctl] = dev.shape.ids;
        let mut st = dev.st();
        st.sets.push(buf.to_vec());
        st.stamps.push(Instant::now());
        let d = &buf[1..];
        let cb = dev.shape.channel_bytes;
        match buf[0] {
            id if id == req => {
                let want = u16_at(d, 0);
                st.cursor = if usize::from(want) < dev.lamps.len() { want } else { 0 };
            }
            id if id == multi => {
                let n = usize::from(d[0]);
                let complete = d[1] & 1 != 0;
                let ids_at = 2 + dev.shape.pad;
                let chans_at = ids_at + 2 * dev.shape.slots;
                if n > dev.shape.slots {
                    st.ignored += 1;
                    return Ok(());
                }
                let writes = (0..n)
                    .map(|k| (u16_at(d, ids_at + 2 * k), std::array::from_fn(|c| dev.channel(d, chans_at + (4 * k + c) * cb))))
                    .collect();
                dev.update(&mut st, writes, complete);
            }
            id if id == range && dev.shape.range => {
                let (lo, hi) = (u16_at(d, 1), u16_at(d, 3));
                let c: [u32; 4] = std::array::from_fn(|k| dev.channel(d, 5 + k * cb));
                if lo > hi {
                    st.ignored += 1;
                    return Ok(());
                }
                dev.update(&mut st, (lo..=hi).map(|id| (id, c)).collect(), d[0] & 1 != 0);
            }
            id if id == ctl && dev.shape.control => st.autonomous = dev.keeps_effect || d[0] != 0,
            other => bail!("no feature report {other}"),
        }
        Ok(())
    }

    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        let dev = &self.0;
        let [attr, _, resp, _, _, ctl] = dev.shape.ids;
        let mut st = dev.st();
        let asked = buf[0];
        let d = &mut buf[1..];
        match asked {
            id if id == attr => {
                let a = &dev.array;
                d[0..2].copy_from_slice(&a.lamps.to_le_bytes());
                for (k, v) in [a.bounds[0], a.bounds[1], a.bounds[2], a.kind as i32, a.min_update_interval_us as i32].iter().enumerate() {
                    d[2 + 4 * k..6 + 4 * k].copy_from_slice(&v.to_le_bytes());
                }
            }
            id if id == resp => {
                let l = &dev.lamps[usize::from(if dev.deaf { 0 } else { st.cursor })];
                d[0..2].copy_from_slice(&l.id.to_le_bytes());
                for (k, v) in [l.position[0], l.position[1], l.position[2], l.update_latency_us as i32, l.purposes as i32].iter().enumerate() {
                    d[2 + 4 * k..6 + 4 * k].copy_from_slice(&v.to_le_bytes());
                }
                for (k, v) in l.levels.iter().enumerate() {
                    d[22 + k] = *v as u8;
                }
                d[26] = u8::from(l.programmable);
                d[27] = l.binding as u8;
                st.cursor = (st.cursor + 1) % dev.lamps.len() as u16;
            }
            id if id == ctl && dev.shape.control && dev.control_reads => d[0] = u8::from(st.autonomous),
            other => bail!("feature report {other} doesn't read"),
        }
        Ok(buf.len())
    }
}

fn keyboard_array(lamps: u16) -> Array {
    Array { lamps, bounds: [440_000, 140_000, 30_000], kind: KIND_KEYBOARD, min_update_interval_us: 0 }
}

/// A board with A, ESC and Enter under lamps 0-2, an underglow lamp under no key on the right edge,
/// and a fixed-colour status lamp.
fn board() -> Arc<Device> {
    let mut status = lamp(4, 10_000, 10_000, 0);
    status.programmable = false;
    Device::new(
        Shape::standard(),
        keyboard_array(5),
        vec![lamp(0, 40_000, 80_000, 0x04), lamp(1, 5_000, 5_000, 0x29), lamp(2, 300_000, 80_000, 0x28), lamp(3, 435_000, 135_000, 0), status],
    )
}

fn ctx() -> crate::synth::SynthCtx {
    crate::synth::SynthCtx { vid: 0x1234, pid: 0x5678, usage_page: PAGE, usage: LAMP_ARRAY, feature_len: 52, product: "Test Board".into(), keyboard: true }
}

fn adopted(dev: &Arc<Device>) -> crate::registry::DeviceDef {
    LampArrayDialect.probe(&Wire(dev.clone()), &ctx()).expect("adopted").def
}

fn device(dev: &Arc<Device>, unit: &str) -> crate::device::Device {
    let mut d = crate::device::Device::with_transport(adopted(dev), 0x5678, Box::new(Wire(dev.clone())));
    d.dpi_unit = unit.into();
    d
}

fn cell(name: &str) -> [u16; 2] {
    crate::lighting::razer_key_cell(name).map(|(r, c)| [u16::from(r), u16::from(c)]).unwrap()
}

// ── tests ───────────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_reference_descriptor_places_every_field_where_its_reports_put_them() {
    let layout = FeatureLayout::from_descriptor(&Shape::standard().descriptor(), 0);
    let r = Reports::of(&layout).expect("every report frames");
    assert_eq!(r.slots(), 8);
    assert_eq!((r.attributes.id, r.attributes.len), (1, 23));
    assert_eq!(r.multi.as_ref().map(|m| m.len), Some(51));
    let at = |rep: &Report, u: u16| rep.slots(u).next().map(|f| (f.bit, f.bits));
    assert_eq!(at(&r.response, UPDATE_LATENCY), Some((14 * 8, 32)), "latency sits before purposes");
    assert_eq!(at(&r.response, PURPOSES), Some((18 * 8, 32)));
    assert_eq!(at(&r.response, INPUT_BINDING), Some((27 * 8, 8)));
    let m = r.multi.as_ref().unwrap();
    assert_eq!(m.slots(CHANNELS[2]).nth(1).map(|f| f.bit), Some((2 + 16 + 4 + 2) * 8), "slot 1's blue");
    assert_eq!(r.control.as_ref().map(|c| c.len), Some(2));
}

#[test]
fn a_layout_neuron_cannot_frame_is_refused() {
    let no_updates = Shape { range: false, ..Shape::standard() };
    let mut d = no_updates.descriptor();
    // Cut the multi-update collection's usage so its fields belong to no report neuron knows.
    let multi = d.windows(2).position(|w| w == [0x09, MULTI_UPDATE_REPORT as u8]).unwrap();
    d[multi + 1] = 0x5F;
    assert!(Reports::of(&FeatureLayout::from_descriptor(&d, 0)).is_err());
    assert!(Reports::of(&FeatureLayout::default()).is_err());
}

#[test]
fn adoption_reads_every_lamp_and_puts_keys_on_their_cells() {
    let dev = board();
    let def = adopted(&dev);
    let l = def.lighting.clone().expect("lighting");
    assert_eq!((l.protocol, l.rows, l.cols), (crate::lighting::Protocol::Lamparray, 6, 22));
    let at = |id: u16| l.leds.iter().find(|x| x[0] == id).map(|x| [x[1], x[2]]);
    assert_eq!(at(0), Some(cell("A")));
    assert_eq!(at(1), Some(cell("ESC")));
    assert_eq!(at(2), Some(cell("ENTER")));
    assert_eq!(at(3), Some([5, 21]), "a lamp under no key goes by position");
    assert_eq!(at(4), None, "a fixed-colour lamp is left alone");
    assert_eq!(def.name, "Test Board");
    assert!(def.commands.is_empty());
    assert_eq!(crate::defcheck::check(&def), Ok(()), "what adoption learns loads");
    let requests: Vec<u16> = dev.sets_to(2).iter().map(|s| u16_at(&s[1..], 0)).collect();
    assert_eq!(requests, [0, 1, 2, 3, 4], "each lamp asked by id");
    assert!(dev.st().autonomous, "adoption changes nothing the device shows");
}

#[test]
fn a_learned_file_round_trips() {
    let syn = LampArrayDialect.probe(&Wire(board()), &ctx()).unwrap();
    let text = crate::synth::emit_toml(&syn);
    assert!(text.contains("protocol = \"lamparray\""), "{text}");
    let back: crate::registry::DeviceDef = toml::from_str(&text).expect("parses");
    let shape = |l: &LightingDef| (l.protocol, l.rows, l.cols, l.leds.clone());
    assert_eq!(back.lighting.as_ref().map(shape), syn.def.lighting.as_ref().map(shape));
    assert_eq!(back.dialect, "lamparray");
}

#[test]
fn a_device_that_describes_the_wrong_lamp_is_not_adopted() {
    let mut dev = Arc::try_unwrap(board()).ok().unwrap();
    dev.deaf = true;
    assert!(LampArrayDialect.probe(&Wire(Arc::new(dev)), &ctx()).is_none());
}

#[test]
fn a_device_of_only_fixed_colour_lamps_is_not_adopted() {
    let mut l = lamp(0, 0, 0, 0);
    l.programmable = false;
    let dev = Device::new(Shape::standard(), Array { kind: 7, ..keyboard_array(1) }, vec![l]);
    assert!(LampArrayDialect.probe(&Wire(dev), &ctx()).is_none());
}

#[test]
fn other_devices_run_left_to_right() {
    let dev = Device::new(Shape::standard(), Array { kind: 2, ..keyboard_array(3) }, vec![lamp(0, 30, 0, 0), lamp(1, 10, 0, 0), lamp(2, 20, 0, 0)]);
    let l = adopted(&dev).lighting.unwrap();
    assert_eq!((l.rows, l.cols), (1, 3));
    assert_eq!(l.leds, vec![[1, 0, 0], [2, 0, 1], [0, 0, 2]]);
}

#[test]
fn a_frame_is_taken_painted_together_and_handed_back() {
    let dev = Device::new(Shape::standard(), keyboard_array(12), (0..12).map(|i| lamp(i, 0, 0, 0x04 + u32::from(i))).collect());
    let d = device(&dev, "unit-lamps-frame");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    let mut frame = vec![Rgb::new(0, 0, 0); 6 * 22];
    for i in 0..12u16 {
        let [r, c] = cell(crate::lighting::hid_usage_key(0x04 + i).unwrap());
        frame[usize::from(r) * 22 + usize::from(c)] = Rgb::new(i as u8 * 10, 0, 255);
    }
    lights.paint_frame(&frame).unwrap();
    assert!(!dev.st().autonomous, "the device's own effect is off while neuron paints");
    let multis = dev.sets_to(4);
    assert_eq!(multis.len(), 2, "twelve lamps, eight a report");
    assert_eq!((multis[0][1], multis[0][2]), (8, 0), "the first report isn't complete");
    assert_eq!((multis[1][1], multis[1][2]), (4, 1), "the last one is");
    let st = dev.st();
    assert_eq!(st.ignored, 0);
    assert_eq!(st.shown.get(&3), Some(&[30, 0, 255, 1]));
    assert_eq!(st.shown.len(), 12);
    drop(st);

    lights.paint_frame(&frame).unwrap();
    assert_eq!(dev.sets_to(4).len(), 2, "an unchanged frame sends nothing");

    let [r, c] = cell("A");
    frame[usize::from(r) * 22 + usize::from(c)] = Rgb::new(255, 255, 255);
    lights.paint_frame(&frame).unwrap();
    let multis = dev.sets_to(4);
    assert_eq!(multis.len(), 3);
    assert_eq!(&multis[2][1..5], &[1, 1, 0, 0], "one lamp, complete, lamp 0");
    assert_eq!(dev.st().shown.get(&0), Some(&[255, 255, 255, 1]));

    d.release_custody().ok();
    assert!(dev.st().autonomous, "its own effect comes back when neuron lets go");
}

#[test]
fn colours_scale_to_each_lamps_levels() {
    let mut coarse = lamp(1, 20, 0, 0);
    coarse.levels = [15, 15, 3, 7];
    let dev = Device::new(Shape { range: false, ..Shape::standard() }, Array { kind: 4, ..keyboard_array(2) }, vec![lamp(0, 10, 0, 0), coarse]);
    let d = device(&dev, "unit-lamps-levels");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&[Rgb::new(255, 128, 255), Rgb::new(255, 128, 255)]).unwrap();
    let st = dev.st();
    assert_eq!(st.ignored, 0, "no channel above a lamp's levels");
    assert_eq!(st.shown.get(&0), Some(&[255, 128, 255, 1]));
    assert_eq!(st.shown.get(&1), Some(&[15, 8, 3, 7]));
    drop(st);
    d.release_custody().ok();
}

#[test]
fn a_whole_board_colour_is_one_range_update() {
    let dev = Device::new(Shape::standard(), keyboard_array(20), (0..20).map(|i| lamp(i, i32::from(i), 0, 0)).collect());
    let d = device(&dev, "unit-lamps-range");
    let l = d.def.lighting.clone().unwrap();
    let lights = Lights::new(&d, l.clone());
    lights.paint_frame(&vec![Rgb::new(0, 255, 0); usize::from(l.rows) * usize::from(l.cols)]).unwrap();
    assert_eq!(dev.sets_to(5).len(), 1);
    assert!(dev.sets_to(4).is_empty());
    assert_eq!(dev.st().shown.len(), 20);
    assert!(dev.st().shown.values().all(|c| *c == [0, 255, 0, 1]));
    d.release_custody().ok();
}

#[test]
fn mixed_levels_never_share_a_range_value() {
    let mut odd = lamp(1, 20, 0, 0);
    odd.levels = [15, 15, 15, 1];
    let dev = Device::new(Shape::standard(), Array { kind: 4, ..keyboard_array(2) }, vec![lamp(0, 10, 0, 0), odd]);
    let d = device(&dev, "unit-lamps-mixed");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&[Rgb::new(255, 255, 255); 2]).unwrap();
    assert!(dev.sets_to(5).is_empty());
    assert_eq!(dev.st().shown.get(&1), Some(&[15, 15, 15, 1]));
    assert_eq!(dev.st().ignored, 0);
    d.release_custody().ok();
}

#[test]
fn wide_channels_and_padding_follow_the_descriptor() {
    let shape = Shape { ids: [9, 8, 7, 6, 5, 4], slots: 3, channel_bytes: 2, pad: 1, range: false, control: true };
    let mut wide = lamp(1, 20, 0, 0);
    wide.levels = [255, 255, 255, 255];
    let dev = Device::new(shape, Array { kind: 4, ..keyboard_array(4) }, vec![lamp(0, 10, 0, 0), wide, lamp(2, 30, 0, 0), lamp(3, 40, 0, 0)]);
    let d = device(&dev, "unit-lamps-wide");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&[Rgb::new(1, 2, 3), Rgb::new(200, 100, 50), Rgb::new(4, 5, 6), Rgb::new(7, 8, 9)]).unwrap();
    let st = dev.st();
    assert_eq!(st.ignored, 0);
    assert_eq!(st.shown.get(&1), Some(&[200, 100, 50, 255]));
    assert_eq!(st.shown.get(&3), Some(&[7, 8, 9, 1]));
    drop(st);
    assert_eq!(dev.sets_to(6).len(), 2, "three lamps a report");
    d.release_custody().ok();
}

#[test]
fn while_windows_dynamic_lighting_is_on_neuron_leaves_the_device_to_it() {
    let dev = board();
    let d = device(&dev, "unit-lamps-windows");
    WINDOWS_HOLDS_IN_TEST.with(|w| w.set(true));
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    let err = lights.paint_frame(&vec![Rgb::new(9, 9, 9); 6 * 22]).unwrap_err();
    WINDOWS_HOLDS_IN_TEST.with(|w| w.set(false));
    assert!(format!("{err:#}").contains("Dynamic Lighting"), "{err:#}");
    assert!(dev.sets_to(6).is_empty() && dev.sets_to(4).is_empty(), "nothing was sent");
}

#[test]
fn a_device_that_keeps_its_own_effect_on_is_refused() {
    let mut dev = Arc::try_unwrap(board()).ok().unwrap();
    dev.keeps_effect = true;
    let dev = Arc::new(dev);
    let d = device(&dev, "unit-lamps-stubborn");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    assert!(lights.paint_frame(&vec![Rgb::new(9, 9, 9); 6 * 22]).is_err());
    assert!(dev.sets_to(4).is_empty());
    assert_eq!(dev.sets_to(6).last().map(|s| s[1]), Some(1), "the effect is asked back on");
}

#[test]
fn a_control_report_that_doesnt_read_still_takes() {
    let mut dev = Arc::try_unwrap(board()).ok().unwrap();
    dev.control_reads = false;
    let dev = Arc::new(dev);
    let d = device(&dev, "unit-lamps-writeonly");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&vec![Rgb::new(9, 9, 9); 6 * 22]).unwrap();
    assert!(!dev.st().autonomous);
    assert_eq!(dev.st().ignored, 0);
    d.release_custody().ok();
}

#[test]
fn a_device_with_no_effect_of_its_own_is_painted_without_a_control_report() {
    let dev = Device::new(Shape { control: false, ..Shape::standard() }, Array { kind: 4, ..keyboard_array(2) }, vec![lamp(0, 10, 0, 0), lamp(1, 20, 0, 0)]);
    dev.st().autonomous = false;
    let d = device(&dev, "unit-lamps-nocontrol");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&[Rgb::new(1, 1, 1), Rgb::new(2, 2, 2)]).unwrap();
    assert_eq!(dev.st().shown.len(), 2);
    let before = dev.st().sets.len();
    d.release_custody().ok();
    assert_eq!(dev.st().sets.len(), before, "nothing to hand back");
}

#[test]
fn a_lamp_gone_since_adoption_refuses_the_take() {
    let dev = board();
    let mut def = adopted(&dev);
    def.lighting.as_mut().unwrap().leds.push([9, 0, 0]);
    let mut d = crate::device::Device::with_transport(def, 0x5678, Box::new(Wire(dev.clone())));
    d.dpi_unit = "unit-lamps-gone".into();
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    assert!(lights.paint_frame(&vec![Rgb::new(9, 9, 9); 6 * 22]).is_err());
    assert!(dev.st().autonomous, "the device was never taken");
}

#[test]
fn frames_keep_the_devices_update_interval() {
    let dev = Device::new(Shape::standard(), Array { min_update_interval_us: 20_000, kind: 4, ..keyboard_array(2) }, vec![lamp(0, 10, 0, 0), lamp(1, 20, 0, 0)]);
    let d = device(&dev, "unit-lamps-interval");
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    lights.paint_frame(&[Rgb::new(1, 1, 1), Rgb::new(2, 2, 2)]).unwrap();
    lights.paint_frame(&[Rgb::new(3, 3, 3), Rgb::new(4, 4, 4)]).unwrap();
    let st = dev.st();
    let ctl = st.sets.iter().position(|s| s[0] == 6).unwrap();
    let frames: Vec<Instant> = st.sets.iter().zip(&st.stamps).filter(|(s, _)| s[0] == 4).map(|(_, t)| *t).collect();
    assert_eq!(frames.len(), 2);
    assert!(frames[0] - st.stamps[ctl] >= Duration::from_millis(20), "the first frame waits after the effect goes off");
    assert!(frames[1] - frames[0] >= Duration::from_millis(20));
    drop(st);
    d.release_custody().ok();
}

#[test]
fn the_dialect_claims_lamp_arrays_of_any_vendor() {
    let info = |page: u16, usage: u16, feature_len: u16| HidDeviceInfo {
        vid: 0x046D,
        pid: 0xC339,
        usage_page: page,
        usage,
        feature_len,
        input_len: 0,
        output_len: 0,
        input_reports: std::collections::BTreeMap::new(),
        output_reports: std::collections::BTreeMap::new(),
        feature_reports: std::collections::BTreeMap::new(),
        path: DevicePath::from_str_for_tests("lamps"),
        product: String::new(),
    };
    assert!(LampArrayDialect.claims(&info(PAGE, LAMP_ARRAY, 52)));
    assert!(!LampArrayDialect.claims(&info(PAGE, LAMP_ARRAY, 0)), "a LampArray with no feature report frames nothing");
    assert!(!LampArrayDialect.claims(&info(0xFF00, 0x01, 52)));
    assert!(LampArrayDialect.interested(&info(PAGE, 0x02, 0)));
    assert_eq!(crate::dialect::claimed_by(&info(PAGE, LAMP_ARRAY, 52)).map(|d| d.id()), Some("lamparray"));
    let file = crate::synth::auto_def_path_for("lamparray", 0x046D, 0xC339);
    assert!(file.ends_with("lamparray-046d-c339.toml"), "{}", file.display());
}

#[test]
fn a_learned_file_holds_no_commands_and_lamp_ids_past_a_byte() {
    let dev = Device::new(Shape::standard(), Array { kind: 4, ..keyboard_array(300) }, (0..300).map(|i| lamp(i, i32::from(i), 0, 0)).collect());
    let mut def = adopted(&dev);
    assert_eq!(def.lighting.as_ref().map(|l| l.leds.len()), Some(300), "every lamp, ids past 255 included");
    assert_eq!(crate::defcheck::check(&def), Ok(()));
    def.commands.insert("brightness".into(), crate::registry::CommandSpec::default());
    assert!(crate::defcheck::check(&def).is_err());
}

/// A control pipe that answers nothing and counts what it was asked.
#[derive(Default)]
struct Mute(std::sync::atomic::AtomicUsize);

impl Transport for Mute {
    fn set_feature(&self, _: &[u8]) -> Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        bail!("mute")
    }
    fn get_feature(&self, _: &mut [u8]) -> Result<usize> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        bail!("mute")
    }
}

impl Transport for Arc<Mute> {
    fn set_feature(&self, b: &[u8]) -> Result<()> {
        self.as_ref().set_feature(b)
    }
    fn get_feature(&self, b: &mut [u8]) -> Result<usize> {
        self.as_ref().get_feature(b)
    }
}

#[test]
fn a_board_lit_through_its_lamparray_paints_there_and_never_on_its_control_pipe() {
    let dev = board();
    let mut def: crate::registry::DeviceDef = toml::from_str(include_str!("../devices/razer-blackwidow-chroma-v2.toml")).unwrap();
    def.lighting = adopted(&dev).lighting;
    def.lit_by_lamparray = true;
    let control = Arc::new(Mute::default());
    let mut d = crate::device::Device::with_transport(def, 0x0221, Box::new(control.clone())).with_lighting_transport(Box::new(Wire(dev.clone())));
    d.dpi_unit = "unit-lamps-borrowed".into();
    let lights = Lights::new(&d, d.def.lighting.clone().unwrap());
    let mut frame = vec![Rgb::new(0, 0, 0); 6 * 22];
    let [r, c] = cell("A");
    frame[usize::from(r) * 22 + usize::from(c)] = Rgb::new(255, 0, 0);
    lights.paint_frame(&frame).unwrap();
    assert_eq!(control.0.load(std::sync::atomic::Ordering::SeqCst), 0, "the control pipe heard nothing");
    assert_eq!(dev.st().shown.get(&0), Some(&[255, 0, 0, 1]));
    assert!(!dev.st().autonomous);
    let _ = d.release_custody();
    assert!(dev.st().autonomous, "the LampArray is handed back");
}
