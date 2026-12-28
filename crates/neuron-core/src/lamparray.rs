// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! HID LampArray (HID Usage Tables page 0x59, Lighting and Illumination): the standard lighting
//! interface behind Windows Dynamic Lighting, on any vendor's device.
//!
//! The device declares everything: its report ids and field positions in its descriptor
//! ([`Transport::feature_layout`]), its lamps, their positions, colour depth and key bindings in
//! attribute reports. Nothing here is per-vendor. Every report is a feature report. Colour writes
//! are volatile by spec (a power loss or a new host resets every lamp to off) and there is no colour
//! getter; a write counts as taken when the transfer completes. Neuron turns the device's own
//! effect off (AutonomousMode 0) while it paints and back on when it lets go.
//!
//! While Windows Dynamic Lighting is on, Windows drives these devices itself, so neuron doesn't take
//! one. Facts: `protocol/ledger.toml`, keys `lamparray/*`.

use crate::dialect::{Dialect, Sent};
use crate::lighting::{LightingDef, Rgb};
use crate::transport::{FeatureField, FeatureLayout, HidDeviceInfo, Transport};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Lighting and Illumination usage page.
pub const PAGE: u16 = 0x0059;
/// The LampArray application collection.
pub const LAMP_ARRAY: u16 = 0x01;

const ATTRIBUTES_REPORT: u16 = 0x02;
const LAMP_COUNT: u16 = 0x03;
const BOX_WIDTH: u16 = 0x04;
const BOX_HEIGHT: u16 = 0x05;
const BOX_DEPTH: u16 = 0x06;
const KIND: u16 = 0x07;
const MIN_UPDATE_INTERVAL: u16 = 0x08;
const REQUEST_REPORT: u16 = 0x20;
const LAMP_ID: u16 = 0x21;
const RESPONSE_REPORT: u16 = 0x22;
const POSITION_X: u16 = 0x23;
const POSITION_Y: u16 = 0x24;
const POSITION_Z: u16 = 0x25;
const PURPOSES: u16 = 0x26;
const UPDATE_LATENCY: u16 = 0x27;
/// Red, green, blue and intensity level counts, in that order.
const LEVEL_COUNTS: [u16; 4] = [0x28, 0x29, 0x2A, 0x2B];
const IS_PROGRAMMABLE: u16 = 0x2C;
const INPUT_BINDING: u16 = 0x2D;
const MULTI_UPDATE_REPORT: u16 = 0x50;
/// Red, green, blue and intensity update channels, in that order.
const CHANNELS: [u16; 4] = [0x51, 0x52, 0x53, 0x54];
const UPDATE_FLAGS: u16 = 0x55;
const RANGE_UPDATE_REPORT: u16 = 0x60;
const LAMP_ID_START: u16 = 0x61;
const LAMP_ID_END: u16 = 0x62;
const CONTROL_REPORT: u16 = 0x70;
const AUTONOMOUS_MODE: u16 = 0x71;

/// LampUpdateFlags bit 0: apply every update buffered since the last one that carried it.
const UPDATE_COMPLETE: u32 = 0x01;
/// LampArrayKind 1.
const KIND_KEYBOARD: u32 = 1;
/// Lamps asked at adoption. LampId is 16 bits; a device past this is not a peripheral.
pub(crate) const MAX_LAMPS: u16 = 4096;
/// The longest neuron waits between frames for a device's MinUpdateInterval.
const MAX_FRAME_WAIT: Duration = Duration::from_millis(250);
/// The keyboard frame a keyboard's lamps are placed on: the same grid every keyboard paints.
const KEYBOARD_GRID: (u8, u8) = (6, 22);

/// The device row's line while Windows holds the lights.
pub const DYNAMIC_LIGHTING_HOLDS: &str = "Windows Dynamic Lighting is on, so Windows drives this device; turn it off to let neuron light it";

/// One feature report of the collection, as its descriptor lays it out.
#[derive(Clone, Debug)]
struct Report {
    id: u8,
    len: usize,
    fields: Vec<FeatureField>,
}

impl Report {
    /// The report whose logical collection is `usage`. `None` when it is absent, or split over
    /// several report ids (not a shape neuron can frame).
    fn of(layout: &FeatureLayout, usage: u16) -> Option<Report> {
        let mut fields: Vec<FeatureField> = layout.fields.iter().filter(|f| f.link == (PAGE, usage)).copied().collect();
        let id = fields.first()?.report_id;
        if id == 0 || fields.iter().any(|f| f.report_id != id) {
            return None;
        }
        fields.sort_by_key(|f| f.bit);
        let len = *layout.report_len.get(&id)?;
        let bits = fields.iter().try_fold(0u32, |acc, f| {
            f.bit.checked_add(u32::from(f.bits)).map(|end| acc.max(end))
        })?;
        (len > bits.div_ceil(8) as usize).then_some(Report { id, len, fields })
    }

    fn slots(&self, usage: u16) -> impl Iterator<Item = &FeatureField> {
        self.fields.iter().filter(move |f| f.usage == (PAGE, usage))
    }

    fn has(&self, usage: u16) -> bool {
        self.slots(usage).next().is_some()
    }

    /// A zeroed report carrying its id.
    fn blank(&self) -> Vec<u8> {
        let mut b = vec![0u8; self.len];
        b[0] = self.id;
        b
    }

    /// The first `usage` field's value.
    fn get(&self, buf: &[u8], usage: u16) -> Option<u32> {
        self.slots(usage).next().map(|f| read_bits(buf, f))
    }

    /// The first `usage` field as a signed value.
    fn get_signed(&self, buf: &[u8], usage: u16) -> Option<i32> {
        self.slots(usage).next().map(|f| {
            let v = read_bits(buf, f);
            let shift = 32 - u32::from(f.bits.clamp(1, 32));
            ((v << shift) as i32) >> shift
        })
    }

    /// Write `value` into the `k`th `usage` field, clamped to what the field holds.
    fn put(&self, buf: &mut [u8], usage: u16, k: usize, value: u32) -> Result<()> {
        let f = self.slots(usage).nth(k).with_context(|| format!("report {} has no slot {k} for usage {usage:#04x}", self.id))?;
        write_bits(buf, f, value.min(field_max(f)));
        Ok(())
    }
}

fn field_max(f: &FeatureField) -> u32 {
    if f.bits >= 32 { u32::MAX } else { (1u32 << f.bits) - 1 }
}

/// Fields are little-endian, bit 0 of the first data byte first (HID 1.11 §5.8).
#[inline]
fn read_bits(buf: &[u8], f: &FeatureField) -> u32 {
    let Some(payload) = buf.get(1..) else { return 0 };
    crate::transport::hid_schema::extract_bits_le(payload, f.bit as usize, f.bits.min(32) as u8)
        .unwrap_or(0)
}

#[inline]
fn write_bits(buf: &mut [u8], f: &FeatureField, value: u32) {
    let Some(payload) = buf.get_mut(1..) else { return };
    let _ = crate::transport::hid_schema::write_bits_le(
        payload,
        f.bit as usize,
        f.bits.min(32) as u8,
        value,
    );
}

/// The collection's reports. Attributes, the lamp interrogation pair and one update report are
/// required; the control report is optional (a device without one has no effect of its own).
#[derive(Clone, Debug)]
struct Reports {
    attributes: Report,
    request: Report,
    response: Report,
    multi: Option<Report>,
    range: Option<Report>,
    control: Option<Report>,
}

impl Reports {
    fn of(layout: &FeatureLayout) -> Result<Reports> {
        let need = |usage: u16, what: &str| Report::of(layout, usage).with_context(|| format!("no {what} report"));
        let attributes = need(ATTRIBUTES_REPORT, "LampArrayAttributes")?;
        let request = need(REQUEST_REPORT, "LampAttributesRequest")?;
        let response = need(RESPONSE_REPORT, "LampAttributesResponse")?;
        let multi = Report::of(layout, MULTI_UPDATE_REPORT)
            .filter(|r| r.has(LAMP_COUNT) && r.has(UPDATE_FLAGS) && r.slots(LAMP_ID).count() >= 1 && CHANNELS.iter().all(|&c| r.slots(c).count() >= r.slots(LAMP_ID).count()));
        let range = Report::of(layout, RANGE_UPDATE_REPORT)
            .filter(|r| r.has(UPDATE_FLAGS) && r.has(LAMP_ID_START) && r.has(LAMP_ID_END) && CHANNELS.iter().all(|&c| r.has(c)));
        let control = Report::of(layout, CONTROL_REPORT).filter(|r| r.has(AUTONOMOUS_MODE));
        anyhow::ensure!(attributes.has(LAMP_COUNT), "the attributes report has no LampCount");
        anyhow::ensure!(request.has(LAMP_ID) && response.has(LAMP_ID), "lamp interrogation carries no LampId");
        anyhow::ensure!(LEVEL_COUNTS.iter().all(|&u| response.has(u)), "lamp attributes carry no level counts");
        anyhow::ensure!(multi.is_some() || range.is_some(), "no update report neuron can frame");
        Ok(Reports { attributes, request, response, multi, range, control })
    }

    /// Lamps per LampMultiUpdate report.
    fn slots(&self) -> usize {
        self.multi.as_ref().map_or(0, |m| m.slots(LAMP_ID).count())
    }
}

/// What the attributes report says about the whole array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Array {
    pub lamps: u16,
    /// Micrometres: width (x), height (y), depth (z).
    pub bounds: [i32; 3],
    pub kind: u32,
    pub min_update_interval_us: u32,
}

/// One lamp, as its attribute response describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lamp {
    pub id: u16,
    /// Micrometres from the array's origin.
    pub position: [i32; 3],
    pub purposes: u32,
    pub update_latency_us: u32,
    /// The highest value each channel takes, red, green, blue and intensity; 0 = not supported.
    pub levels: [u32; 4],
    pub programmable: bool,
    /// The keyboard usage of the key the lamp sits under, 0 for none.
    pub binding: u32,
}

/// A human word for LampArrayKind.
#[must_use]
pub fn kind_name(kind: u32) -> &'static str {
    match kind {
        1 => "keyboard",
        2 => "mouse",
        3 => "game controller",
        4 => "peripheral",
        5 => "scene",
        6 => "notification",
        7 => "chassis",
        8 => "wearable",
        9 => "furniture",
        10 => "art",
        0x0001_0000.. => "vendor-defined",
        _ => "undefined",
    }
}

fn get(t: &dyn Transport, r: &Report) -> Result<Vec<u8>> {
    let mut buf = r.blank();
    let n = t.get_feature(&mut buf).with_context(|| format!("reading feature report {}", r.id))?;
    let bits = r
        .fields
        .iter()
        .try_fold(0u32, |acc, f| {
            f.bit.checked_add(u32::from(f.bits)).map(|end| acc.max(end))
        })
        .ok_or_else(|| anyhow::anyhow!("feature report {} field bit offset overflow", r.id))?;
    anyhow::ensure!(n > bits.div_ceil(8) as usize, "feature report {} came back short ({n} bytes)", r.id);
    anyhow::ensure!(buf[0] == r.id, "asked for feature report {}, got {}", r.id, buf[0]);
    Ok(buf)
}

fn read_array(t: &dyn Transport, reports: &Reports) -> Result<Array> {
    let a = &reports.attributes;
    let buf = get(t, a)?;
    Ok(Array {
        lamps: a.get(&buf, LAMP_COUNT).unwrap_or(0).min(u32::from(u16::MAX)) as u16,
        bounds: [BOX_WIDTH, BOX_HEIGHT, BOX_DEPTH].map(|u| a.get_signed(&buf, u).unwrap_or(0)),
        kind: a.get(&buf, KIND).unwrap_or(0),
        min_update_interval_us: a.get(&buf, MIN_UPDATE_INTERVAL).unwrap_or(0),
    })
}

/// Ask one lamp's attributes: request it by id, read the response, and check the response names
/// it (a device answers an id it doesn't have with lamp 0).
fn read_lamp(t: &dyn Transport, reports: &Reports, id: u16) -> Result<Lamp> {
    let wire = t.wire_lock();
    let _wire = wire.as_ref().map(|w| w.acquire());
    let mut req = reports.request.blank();
    reports.request.put(&mut req, LAMP_ID, 0, u32::from(id))?;
    t.set_feature(&req).with_context(|| format!("requesting lamp {id}"))?;
    let r = &reports.response;
    let buf = get(t, r)?;
    let got = r.get(&buf, LAMP_ID).unwrap_or(u32::MAX);
    anyhow::ensure!(got == u32::from(id), "asked for lamp {id}, the device described lamp {got}");
    Ok(Lamp {
        id,
        position: [POSITION_X, POSITION_Y, POSITION_Z].map(|u| r.get_signed(&buf, u).unwrap_or(0)),
        purposes: r.get(&buf, PURPOSES).unwrap_or(0),
        update_latency_us: r.get(&buf, UPDATE_LATENCY).unwrap_or(0),
        levels: LEVEL_COUNTS.map(|u| r.get(&buf, u).unwrap_or(0)),
        programmable: r.get(&buf, IS_PROGRAMMABLE).is_none_or(|v| v != 0),
        binding: r.get(&buf, INPUT_BINDING).unwrap_or(0),
    })
}

/// Everything a LampArray collection says about itself. Reads only; the lamp requests select
/// which lamp the next response describes and change nothing the device shows.
#[derive(Clone, Debug)]
pub struct Survey {
    pub array: Array,
    pub lamps: Vec<Lamp>,
    pub has_control: bool,
    pub multi_slots: usize,
    pub has_range: bool,
}

/// Read a LampArray collection's attributes and every lamp's (up to [`MAX_LAMPS`]).
pub fn survey(t: &dyn Transport) -> Result<Survey> {
    let reports = Reports::of(&t.feature_layout()?)?;
    let array = read_array(t, &reports)?;
    let lamps = (0..array.lamps.min(MAX_LAMPS)).map(|id| read_lamp(t, &reports, id)).collect::<Result<Vec<_>>>()?;
    Ok(Survey {
        array,
        lamps,
        has_control: reports.control.is_some(),
        multi_slots: reports.slots(),
        has_range: reports.range.is_some(),
    })
}

/// Where each programmable lamp shows on a frame: `(rows, cols, [id, row, col])`. A keyboard's
/// lamps take the keyboard grid by the key each sits under, or by position when it sits under
/// none; any other device's lamps run left to right along one row. Fixed-colour lamps are left
/// out, so neuron never touches them. `None` with no programmable lamp.
#[must_use]
pub fn place(array: &Array, lamps: &[Lamp]) -> Option<(u8, u8, Vec<[u16; 3]>)> {
    let lit: Vec<&Lamp> = lamps.iter().filter(|l| l.programmable).collect();
    if lit.is_empty() {
        return None;
    }
    let (rows, cols) = KEYBOARD_GRID;
    let key_cell = |l: &Lamp| {
        u16::try_from(l.binding).ok().filter(|&b| b != 0).and_then(crate::lighting::hid_usage_key).and_then(crate::lighting::razer_key_cell)
    };
    if array.kind == KIND_KEYBOARD && lit.iter().any(|l| key_cell(l).is_some()) {
        let [w, h, _] = array.bounds;
        let by_position = |l: &Lamp| {
            (w > 0 && h > 0).then(|| {
                let scale = |v: i32, span: i32, cells: u8| ((i64::from(v.clamp(0, span)) * i64::from(cells) / i64::from(span)) as u8).min(cells - 1);
                (scale(l.position[1], h, rows), scale(l.position[0], w, cols))
            })
        };
        let leds = lit
            .iter()
            .map(|l| match key_cell(l).or_else(|| by_position(l)) {
                Some((r, c)) => [l.id, u16::from(r), u16::from(c)],
                None => [l.id, crate::hidpp::NO_CELL, 0],
            })
            .collect();
        return Some((rows, cols, leds));
    }
    let mut order = lit;
    order.sort_by_key(|l| (l.position[0], l.position[1], l.id));
    let n = order.len();
    let cols = n.min(255);
    let leds = order.iter().enumerate().map(|(i, l)| [l.id, 0, (i * cols / n) as u16]).collect();
    Some((1, cols as u8, leds))
}

/// A device's name for its def: its product string, else what it says it is.
fn device_name(product: &str, kind: u32, vid: u16, pid: u16) -> String {
    let p = product.trim();
    if p.is_empty() { format!("LampArray {} {vid:04x}:{pid:04x}", kind_name(kind)) } else { p.to_string() }
}

pub struct LampArrayDialect;

impl Dialect for LampArrayDialect {
    fn id(&self) -> &'static str {
        "lamparray"
    }

    /// The LampArray application collection, any vendor.
    fn claims(&self, info: &HidDeviceInfo) -> bool {
        info.usage_page == PAGE && info.usage == LAMP_ARRAY && info.feature_len > 1
    }

    fn interested(&self, info: &HidDeviceInfo) -> bool {
        info.usage_page == PAGE
    }

    fn matches_control(&self, def: &crate::registry::DeviceDef, info: &HidDeviceInfo) -> bool {
        self.claims(info) && info.vid == def.vendor_id && def.modes.iter().any(|m| m.product_id == info.pid)
    }

    /// Read-only: the attributes and every lamp's. A collection whose reports neuron can't frame,
    /// or whose lamps are all fixed-colour, is not adopted.
    fn probe(&self, t: &dyn Transport, ctx: &crate::synth::SynthCtx) -> Option<crate::synth::Synthesis> {
        use crate::registry::{ControlInterface, DefOrigin, DeviceDef, Mode};
        use crate::synth::{Heuristic, Synthesis};
        let start = Instant::now();
        let s = survey(t).ok()?;
        let roundtrip_ms = start.elapsed().as_millis() as u64 / u64::from(s.array.lamps.max(1));
        let (rows, cols, leds) = place(&s.array, &s.lamps)?;
        let lit = leds.len();
        cache_spatial_geometry(
            ctx.vid,
            ctx.pid,
            s.lamps.iter().map(|l| (l.position[0], l.position[1], l.position[2])).collect(),
            (s.array.bounds[0], s.array.bounds[1], s.array.bounds[2]),
        );
        let def = DeviceDef {
            name: device_name(&ctx.product, s.array.kind, ctx.vid, ctx.pid),
            codename: format!("auto-{:04x}", ctx.pid),
            dialect: "lamparray".into(),
            origin: DefOrigin::Auto,
            vendor_id: ctx.vid,
            transaction_id: 0,
            stream_wait_us: 0,
            modes: vec![Mode { name: "default".into(), product_id: ctx.pid }],
            event_alias_pids: Vec::new(),
            control_interface: ControlInterface {
                usage_page: ctx.usage_page,
                usage: ctx.usage,
                feature_report_len: ctx.feature_len,
                interface: None,
            },
            commands: std::collections::BTreeMap::new(),
            lighting: Some(lighting_def(rows, cols, leds)),
            side_plates: None,
            side_plate_binds: std::collections::BTreeMap::new(),
            fn_binds: std::collections::BTreeMap::new(),
            events: None,
            buttons: Vec::new(),
            custody: None,
            lit_by_lamparray: false,
        };
        let mut syn = Synthesis::from_probe(def, Vec::new(), Heuristic(0), None, Heuristic(0), String::new(), Some(roundtrip_ms));
        syn.provenance.push(format!(
            "#   - lighting: HID LampArray, a {} with {} lamps ({lit} programmable) on a {rows}x{cols} frame; {} lamps a report{}{}.",
            kind_name(s.array.kind),
            s.array.lamps,
            s.multi_slots.max(1),
            if s.has_range { ", range updates" } else { "" },
            if s.has_control { "" } else { ", no effect of its own" },
        ));
        Some(syn)
    }

    fn exec(&self, _t: &dyn Transport, _tx: u8, class: u8, id: u8, _size: u8, _args: &[u8]) -> Result<[u8; 80]> {
        bail!("a LampArray device takes no {class:#04x}/{id:#04x} command; it is lit through its lamps")
    }

    fn exec_fast(&self, _t: &dyn Transport, _tx: u8, _class: u8, _id: u8, _size: u8, _args: &[u8], _wait: u64) -> Sent {
        Sent::Lost
    }
}

fn lighting_def(rows: u8, cols: u8, leds: Vec<[u16; 3]>) -> LightingDef {
    LightingDef {
        protocol: crate::lighting::Protocol::Lamparray,
        rows,
        cols,
        varstore: 0,
        led_id: 0,
        effects: std::collections::BTreeMap::new(),
        custom_id: 0,
        effect: crate::registry::CommandSpec::default(),
        custom_frame: None,
        brightness: None,
        framing: crate::lighting::Framing::default(),
        display_args: None,
        channel: None,
        leds,
    }
}

// ── painting ─────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
thread_local! {
    /// The Dynamic Lighting switch a test sees, so the suite never depends on the machine's.
    static WINDOWS_HOLDS_IN_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Windows Dynamic Lighting is on, so Windows drives LampArray devices itself.
fn windows_holds() -> bool {
    #[cfg(test)]
    {
        WINDOWS_HOLDS_IN_TEST.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        crate::dynlight::state().is_some_and(|d| d.enabled)
    }
}

/// A colour channel scaled to a lamp's levels: 0..=255 onto 0..=`levels`. A device ignores a whole
/// report carrying any channel above the lamp's level count.
fn scale(c: u8, levels: u32) -> u32 {
    ((u64::from(c) * u64::from(levels) + 127) / 255) as u32
}

/// Neuron's hold on a LampArray: its reports, each painted lamp's levels, what it last showed, and
/// whether it turned the device's own effect off.
pub(crate) struct ColourLink {
    reports: Reports,
    levels: HashMap<u16, [u32; 4]>,
    sent: HashMap<u16, Rgb>,
    interval: Duration,
    last: Option<Instant>,
    took_control: bool,
}

/// Take the device's lights: re-read its layout and the lamps the def paints (so a device that
/// changed since it was learned is refused, not painted blind), then turn its own effect off.
pub(crate) fn take_lighting(t: &dyn Transport, def: &LightingDef) -> Result<ColourLink> {
    anyhow::ensure!(!windows_holds(), "{DYNAMIC_LIGHTING_HOLDS}");
    let reports = Reports::of(&t.feature_layout()?)?;
    let array = read_array(t, &reports)?;
    let mut levels = HashMap::new();
    for &[id, _, _] in &def.leds {
        anyhow::ensure!(id < array.lamps, "lamp {id} is gone (the device has {} now); it needs relearning", array.lamps);
        let lamp = read_lamp(t, &reports, id)?;
        anyhow::ensure!(lamp.programmable, "lamp {id} is fixed-colour now; the device needs relearning");
        levels.insert(id, lamp.levels);
    }
    let mut took_control = false;
    if let Some(c) = &reports.control {
        let mut buf = c.blank();
        c.put(&mut buf, AUTONOMOUS_MODE, 0, 0)?;
        t.set_feature(&buf).context("turning the device's own effect off")?;
        took_control = true;
        // Where the control report reads back, it has to say the effect is off.
        if let Ok(now) = get(t, c) {
            if c.get(&now, AUTONOMOUS_MODE) != Some(0) {
                let mut back = c.blank();
                let _ = c.put(&mut back, AUTONOMOUS_MODE, 0, 1).map(|()| t.set_feature(&back));
                bail!("the device kept its own effect on");
            }
        }
    }
    Ok(ColourLink {
        interval: Duration::from_micros(u64::from(array.min_update_interval_us)),
        reports,
        levels,
        sent: HashMap::new(),
        // The first update waits one interval after the effect is turned off (HUT 1.4 §26.10).
        last: took_control.then(Instant::now),
        took_control,
    })
}

impl ColourLink {
    /// Paint one frame: the lamps whose colour changed, a whole-array colour as one range update
    /// where the device has one, the last report flagged complete so the device shows them together.
    pub(crate) fn paint(&mut self, t: &dyn Transport, def: &LightingDef, px: &[Rgb]) -> Sent {
        let colours = crate::family::led_colours(def, px);
        let changed: Vec<(u16, Rgb)> = colours.iter().copied().filter(|(id, c)| self.sent.get(id) != Some(c)).collect();
        if changed.is_empty() {
            return Sent::Taken;
        }
        if let Some(last) = self.last {
            let wait = self.interval.saturating_sub(last.elapsed()).min(MAX_FRAME_WAIT);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        let reports = match self.frame(&colours, &changed) {
            Ok(r) => r,
            Err(_) => return Sent::Lost,
        };
        for r in &reports {
            if t.set_feature(r).is_err() {
                self.sent.clear();
                return Sent::Lost;
            }
        }
        self.last = Some(Instant::now());
        self.sent.extend(changed);
        Sent::Taken
    }

    /// The reports that show `changed`, given the whole frame `all`.
    fn frame(&self, all: &[(u16, Rgb)], changed: &[(u16, Rgb)]) -> Result<Vec<Vec<u8>>> {
        let levels = |id: u16| self.levels.get(&id).copied().unwrap_or([0; 4]);
        if let (Some(r), Some(range)) = (&self.reports.range, whole_range(all)) {
            // One value goes to every lamp in the range, so their levels have to agree.
            if changed.len() == all.len() && all.iter().all(|&(id, _)| levels(id) == levels(all[0].0)) {
                let (c, lv) = (all[0].1, levels(all[0].0));
                let mut b = r.blank();
                r.put(&mut b, UPDATE_FLAGS, 0, UPDATE_COMPLETE)?;
                r.put(&mut b, LAMP_ID_START, 0, u32::from(range.0))?;
                r.put(&mut b, LAMP_ID_END, 0, u32::from(range.1))?;
                for (k, &ch) in CHANNELS.iter().enumerate() {
                    r.put(&mut b, ch, 0, channel_value(c, k, lv))?;
                }
                return Ok(vec![b]);
            }
        }
        let m = self.reports.multi.as_ref().context("no multi-lamp update report")?;
        let slots = self.reports.slots();
        let chunks: Vec<&[(u16, Rgb)]> = changed.chunks(slots).collect();
        let mut out = Vec::with_capacity(chunks.len());
        for (i, chunk) in chunks.iter().enumerate() {
            let mut b = m.blank();
            m.put(&mut b, LAMP_COUNT, 0, chunk.len() as u32)?;
            m.put(&mut b, UPDATE_FLAGS, 0, if i + 1 == chunks.len() { UPDATE_COMPLETE } else { 0 })?;
            for (k, &(id, c)) in chunk.iter().enumerate() {
                m.put(&mut b, LAMP_ID, k, u32::from(id))?;
                for (n, &ch) in CHANNELS.iter().enumerate() {
                    m.put(&mut b, ch, k, channel_value(c, n, levels(id)))?;
                }
            }
            out.push(b);
        }
        Ok(out)
    }

    /// Hand the lights back: turn the device's own effect on again.
    pub(crate) fn release(&self, t: &dyn Transport) {
        if let (true, Some(c)) = (self.took_control, &self.reports.control) {
            let mut buf = c.blank();
            if c.put(&mut buf, AUTONOMOUS_MODE, 0, 1).is_ok() {
                let _ = t.set_feature(&buf);
            }
        }
    }
}

/// Channel `k` (red, green, blue, intensity) of `c` at `levels`. Intensity is always full; the
/// colour carries the brightness.
fn channel_value(c: Rgb, k: usize, levels: [u32; 4]) -> u32 {
    match k {
        0 => scale(c.r, levels[0]),
        1 => scale(c.g, levels[1]),
        2 => scale(c.b, levels[2]),
        _ => levels[3],
    }
}

/// The id range when every lamp in it shows one colour and the lamps are exactly that range.
fn whole_range(all: &[(u16, Rgb)]) -> Option<(u16, u16)> {
    let first = all.first()?;
    if all.iter().any(|(_, c)| *c != first.1) {
        return None;
    }
    let mut ids: Vec<u16> = all.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    ids.dedup();
    let (lo, hi) = (ids[0], *ids.last()?);
    (usize::from(hi - lo) + 1 == ids.len()).then_some((lo, hi))
}


/// Protocol-agnostic [`crate::facet::CapabilityBackend`] adapter over a surveyed HUTRR 84
/// LampArray device, exposing exact 3D micrometre lamp coordinates via
/// [`crate::facet::ZoneGeometry::Spatial3D`].
pub struct LampArrayBackend {
    pub name: Option<String>,
    pub survey: Survey,
}

impl LampArrayBackend {
    pub fn from_transport(t: &dyn Transport, name: Option<String>) -> Result<Self> {
        let survey = survey(t)?;
        Ok(Self { name, survey })
    }
}

impl crate::facet::CapabilityBackend for LampArrayBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        let positions_um: Vec<_> = self
            .survey
            .lamps
            .iter()
            .map(|l| (l.position[0], l.position[1], l.position[2]))
            .collect();
        let b = self.survey.array.bounds;
        let mut capabilities = vec!["lamparray"];
        if !positions_um.is_empty() {
            capabilities.push("spatial-3d");
        }
        if self.survey.has_control {
            capabilities.push("autonomous-control");
        }
        if self.survey.multi_slots > 0 {
            capabilities.push("multi-update");
        }
        if self.survey.has_range {
            capabilities.push("range-update");
        }
        crate::facet::HardwareDescriptor {
            dialect: "lamparray",
            name: self.name.clone(),
            capabilities,
            zones: vec![crate::facet::ZoneGeometry::Spatial3D {
                positions_um,
                bounds_um: (b[0], b[1], b[2]),
            }],
        }
    }
}

#[cfg(test)]
#[path = "lamparray_tests.rs"]
mod tests;

type Spatial3dRecord = (Vec<(i32, i32, i32)>, (i32, i32, i32));

fn spatial_cache() -> &'static std::sync::Mutex<std::collections::HashMap<(u16, u16), Spatial3dRecord>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(u16, u16), Spatial3dRecord>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn cache_spatial_geometry(vid: u16, pid: u16, positions_um: Vec<(i32, i32, i32)>, bounds_um: (i32, i32, i32)) {
    if positions_um.is_empty() || (bounds_um.0 <= 0 && bounds_um.1 <= 0) {
        return;
    }
    let mut map = spatial_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert((vid, pid), (positions_um, bounds_um));
}

/// Cached HUTRR 84 Spatial3D lamp positions (`µm`) paired with chassis bounding box (`µm`).
pub type SpatialGeometry = (Vec<(i32, i32, i32)>, (i32, i32, i32));

/// Retrieve cached HUTRR 84 Spatial3D lamp positions and micrometer bounds captured during
/// LampArray probe without issuing extra HID round-trips per UI scan.
#[must_use]
pub fn spatial_geometry_for(vid: u16, pid: u16) -> Option<SpatialGeometry> {
    spatial_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(vid, pid))
        .cloned()
}
