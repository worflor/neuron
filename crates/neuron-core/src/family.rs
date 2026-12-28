// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Colour lighting on the non-Razer families (VIA, Vial, HID++, LampArray). [`crate::lighting::Lights`] routes a
//! family device here; each family frames its own writes. A unit's hold on its lighting outlives a
//! single stream, so what neuron took (and what it must put back) is kept per unit until
//! [`release`], which [`crate::device::Device::release_custody`] calls.

use crate::device::Device;
use crate::dialect::Sent;
use crate::lighting::{LightingDef, Protocol, Rgb};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// Opaque per-[`Device`] ownership token for non-Razer lighting slots so a stale handle cannot
/// release a newer handle's active lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CustodyToken(u64);

impl CustodyToken {
    pub(crate) fn next() -> Self {
        static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
        CustodyToken(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed))
    }
}

enum Link {
    Hidpp(Box<crate::hidpp::ColourLink>),
    Via(crate::via::ColourLink),
    Lamp(Box<crate::lamparray::ColourLink>),
}

/// One unit's hold. Taking, painting and releasing all happen under its lock, so two painters
/// can't both take, and a painter that held the slot through a release stops instead of painting.
#[derive(Default)]
struct Slot {
    link: Option<Link>,
    owner: Option<CustodyToken>,
}

fn slots() -> &'static Mutex<HashMap<String, Arc<Mutex<Slot>>>> {
    static SLOTS: OnceLock<Mutex<HashMap<String, Arc<Mutex<Slot>>>>> = OnceLock::new();
    SLOTS.get_or_init(Mutex::default)
}

fn slot_of(dev: &Device) -> Arc<Mutex<Slot>> {
    slots().lock().unwrap_or_else(PoisonError::into_inner).entry(dev.dpi_unit.clone()).or_default().clone()
}

fn lock(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The slot's link, taking the unit's lighting first when neuron doesn't hold it yet.
fn held<'a>(slot: &'a mut Slot, dev: &Device, def: &LightingDef) -> Result<&'a mut Link> {
    anyhow::ensure!(
        !dev.family_released.load(Ordering::Acquire),
        "custody was already released on this device handle"
    );
    if slot.link.is_none() {
        let t = dev.lighting_transport()?;
        slot.link = Some(match def.protocol {
            Protocol::Hidpp => Link::Hidpp(Box::new(crate::hidpp::take_lighting(t, &dev.def)?)),
            Protocol::Via | Protocol::Vialrgb => Link::Via(crate::via::take_lighting(t, def)?),
            Protocol::Lamparray => Link::Lamp(Box::new(crate::lamparray::take_lighting(t, def)?)),
            Protocol::Legacy | Protocol::Matrix => anyhow::bail!("a Razer lighting block has no family link"),
        });
    }
    slot.owner = Some(dev.family_token);
    Ok(slot.link.as_mut().expect("just taken"))
}

/// Take the unit's lighting, if neuron doesn't hold it already.
pub(crate) fn take(dev: &Device, def: &LightingDef) -> Result<()> {
    crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(dev.def.vendor_id))?;
    let slot = slot_of(dev);
    let mut slot = lock(&slot);
    held(&mut slot, dev, def).map(|_| ())
}

/// The colour each of the device's LEDs shows from a `rows`×`cols` frame, in its wire order. An
/// LED with no cell shows the frame's mean, so nothing is left at a firmware default.
#[must_use]
pub fn led_colours(def: &LightingDef, px: &[Rgb]) -> Vec<(u16, Rgb)> {
    let cols = usize::from(def.cols);
    let mean = mean_of(px);
    def.leds
        .iter()
        .map(|&[id, row, col]| {
            let at = usize::from(row) * cols + usize::from(col);
            let c = if row == crate::hidpp::NO_CELL { mean } else { px.get(at).copied().unwrap_or(mean) };
            (id, c)
        })
        .collect()
}

/// The frame's average colour.
#[must_use]
pub fn mean_of(px: &[Rgb]) -> Rgb {
    if px.is_empty() {
        return Rgb::new(0, 0, 0);
    }
    let n = px.len() as u32;
    let sum = px.iter().fold([0u32; 3], |s, c| [s[0] + u32::from(c.r), s[1] + u32::from(c.g), s[2] + u32::from(c.b)]);
    Rgb::new((sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8)
}

/// Paint one frame on a family device, taking its lighting first if needed.
pub(crate) fn paint(dev: &Device, def: &LightingDef, px: &[Rgb]) -> Result<Sent> {
    crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(dev.def.vendor_id))?;
    let slot = slot_of(dev);
    let mut slot = lock(&slot);
    let t = dev.lighting_transport()?;
    Ok(match held(&mut slot, dev, def)? {
        Link::Hidpp(h) => h.paint(t, &led_colours(def, px)),
        Link::Via(v) => v.paint(t, def, px),
        Link::Lamp(l) => l.paint(t, def, px),
    })
}

/// The unit's slot when neuron holds its lighting.
fn holding(dev: &Device) -> Option<Arc<Mutex<Slot>>> {
    slots().lock().unwrap_or_else(PoisonError::into_inner).get(&dev.dpi_unit).cloned()
}

/// Set the brightness slider's level (0..=255) on a held whole-board colour, which scales what
/// neuron paints. `None` when neuron doesn't hold the unit that way; the caller sets the board.
pub(crate) fn set_level(dev: &Device, level: u8) -> Option<Result<()>> {
    let slot = holding(dev)?;
    if let Err(e) = crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(dev.def.vendor_id)) {
        return Some(Err(e));
    }
    let mut slot = lock(&slot);
    match slot.link.as_mut()? {
        Link::Via(v) => v.set_level(dev.transport(), level),
        Link::Hidpp(_) | Link::Lamp(_) => None,
    }
}

/// The brightness slider's level on a held whole-board colour.
pub(crate) fn level(dev: &Device) -> Option<u8> {
    let slot = holding(dev)?;
    let slot = lock(&slot);
    match slot.link.as_ref()? {
        Link::Via(v) => v.level(),
        Link::Hidpp(_) | Link::Lamp(_) => None,
    }
}

fn release_slot_link(slot: &mut Slot, dev: &Device) {
    slot.owner = None;
    let Ok(t) = dev.lighting_transport() else {
        slot.link = None;
        return;
    };
    match slot.link.take() {
        Some(Link::Hidpp(h)) => h.release(t),
        Some(Link::Via(v)) => v.release(t),
        Some(Link::Lamp(l)) => l.release(t),
        None => {}
    }
}

/// Release the unit's lighting ONLY if `dev`'s token still owns the active slot.
pub(crate) fn release_owned(dev: &Device) {
    dev.family_released.store(true, Ordering::Release);
    let Some(slot) = holding(dev) else { return };
    let mut guard = lock(&slot);
    if guard.owner != Some(dev.family_token) {
        return;
    }
    release_slot_link(&mut guard, dev);
}

/// Unconditionally release any lighting held for `dev`'s physical unit (process shutdown restore).
pub(crate) fn release_unit(dev: &Device) {
    dev.family_released.store(true, Ordering::Release);
    let Some(slot) = slots().lock().unwrap_or_else(PoisonError::into_inner).remove(&dev.dpi_unit) else {
        return;
    };
    let mut guard = lock(&slot);
    release_slot_link(&mut guard, dev);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lighting::Framing;
    use crate::lighting::Protocol;
    use crate::registry::{CommandSpec, ControlInterface, DefOrigin, DeviceDef, Mode};
    use crate::transport::Transport;
    use std::collections::BTreeMap;

    struct FakeViaTransport {
        last_reply: Mutex<[u8; 33]>,
    }
    impl FakeViaTransport {
        fn new() -> Self {
            Self { last_reply: Mutex::new([0u8; 33]) }
        }
    }
    impl Transport for FakeViaTransport {
        fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
        fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
        fn write_output(&self, data: &[u8]) -> Result<()> {
            let mut rep = [0u8; 33];
            let n = data.len().min(33);
            rep[..n].copy_from_slice(&data[..n]);
            // VIA GET_VALUE replies preserve header bytes and overwrite FILLERS [0xA5, 0x5A] with stored values.
            if n >= 4 && rep[1] == 0x08 {
                for b in &mut rep[3..n] {
                    if *b == 0xA5 || *b == 0x5A {
                        *b = 0x01;
                    }
                }
            }
            *self.last_reply.lock().unwrap_or_else(PoisonError::into_inner) = rep;
            Ok(())
        }
        fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
            let rep = *self.last_reply.lock().unwrap_or_else(PoisonError::into_inner);
            let n = buf.len().min(33);
            buf[..n].copy_from_slice(&rep[..n]);
            Ok(n)
        }
    }

    fn dummy_via_device(pid: u16, unit: &str) -> (Device, LightingDef) {
        let mut effects = BTreeMap::new();
        effects.insert("static".into(), 1);
        let ldef = LightingDef {
            protocol: Protocol::Via,
            rows: 1,
            cols: 1,
            varstore: 0,
            led_id: 0,
            custom_id: 1,
            effects,
            effect: CommandSpec { class: 0, id: 0, size: 0, args: vec![], transaction_id: None },
            custom_frame: None,
            brightness: None,
            framing: Framing::Compact,
            display_args: None,
            channel: Some(crate::via::FLAT_RGB),
            leds: vec![[0, 0, 0]],
        };
        let def = DeviceDef {
            name: "VIA Test".into(),
            codename: "viatest".into(),
            dialect: "via".into(),
            origin: DefOrigin::Auto,
            vendor_id: 0x1234,
            transaction_id: 0,
            stream_wait_us: 0,
            modes: vec![Mode { name: "default".into(), product_id: pid }],
            event_alias_pids: Vec::new(),
            control_interface: ControlInterface {
                usage_page: 0xFF60,
                usage: 0x61,
                feature_report_len: 0,
                interface: None,
            },
            commands: BTreeMap::new(),
            lighting: Some(ldef.clone()),
            side_plates: None,
            side_plate_binds: BTreeMap::new(),
            fn_binds: BTreeMap::new(),
            events: None,
            buttons: vec![],
            custody: None,
            lit_by_lamparray: false,
        };
        let mut dev = Device::with_transport(def, pid, Box::new(FakeViaTransport::new()));
        dev.dpi_unit = unit.to_string();
        (dev, ldef)
    }

    #[test]
    fn custody_token_prevents_retake_after_release_and_blocks_stale_owner_release() {
        let unit = "test-custody-unit";
        let (dev_a, ldef) = dummy_via_device(0xF901, unit);
        let (dev_b, _) = dummy_via_device(0xF901, unit);

        take(&dev_a, &ldef).expect("dev_a takes custody");
        take(&dev_b, &ldef).expect("dev_b takes ownership");
        // Stale release on dev_a marks dev_a released but must NOT drop dev_b's held slot.
        release_owned(&dev_a);
        assert!(holding(&dev_a).is_some_and(|s| lock(&s).link.is_some()), "dev_b's link stays held");
        // Released dev_a refuses silent re-take.
        assert!(paint(&dev_a, &ldef, &[Rgb::new(10, 20, 30)]).is_err());
        // Owned release on dev_b releases the slot cleanly.
        release_owned(&dev_b);
        assert!(holding(&dev_b).is_some_and(|s| lock(&s).link.is_none()), "dev_b released its own link");

        // Fresh handle can release_unit unconditionally on shutdown.
        let (dev_c, _) = dummy_via_device(0xF901, unit);
        take(&dev_c, &ldef).expect("dev_c takes custody");
        let (dev_shutdown, _) = dummy_via_device(0xF901, unit);
        release_unit(&dev_shutdown);
        assert!(holding(&dev_c).is_none(), "release_unit clears the unit slot unconditionally");
    }
}
