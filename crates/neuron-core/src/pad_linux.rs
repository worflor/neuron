// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Linux gamepads: evdev in, the shared [`crate::pad::StandardPad`] shape out.
//!
//! # Why this file is thin and the mapping in it is thick
//!
//! Everything that decides what a pad *means* is already shared and already tested: the W3C button
//! bits, the d-pad as a hat, the trigger scales, the stick pairs, and everything downstream of them —
//! binds, radial aiming, `pads`. So this file does not invent a pad model. It does one job: turn the
//! Linux kernel's evdev codes into [`StandardPad`], and it does it as a pure mapping with no
//! descriptors, no threads and no hardware, because that is the part that is easy to get subtly wrong
//! and impossible to eyeball.
//!
//! # The kernel ABI is the contract
//!
//! `linux/input-event-codes.h` names `BTN_SOUTH`/`BTN_EAST`/`BTN_WEST`/`BTN_NORTH` in *positional* order
//! (south, east, west, north) precisely so a gamepad is the same on every vendor's pad, which is why
//! `xpad`, `hid-playstation`, `hid-nintendo` and `hid-xboxcomm` all report through those codes and
//! nothing else. Mapping them to [`crate::pad::button`] is therefore a lookup table, not a heuristic,
//! and the table is pinned by a test against the codes as the header defines them.
//!
//! # Axes carry their own range
//!
//! `ABS_X` is `0..=65535` on some pads and `-32768..=32767` on others, with the rest position at the
//! middle of whatever the device reports. So every axis is read through its own `EVIOCGABS` range and
//! normalised from that, never from a constant. A pad that rests at 32768 and a pad that rests at 0
//! both come out centred.
//!
//! # Two sticks, and what a pad without them looks like
//!
//! A pad with no absolute axes is not a pad (that is a mouse, or our own virtual node), so it is not
//! opened. A pad with axes but no triggers is normal — many arcade sticks and fight sticks have no
//! triggers — and reads as two triggers resting low, which the analog model already handles as "not a
//! trigger yet".

use crate::analog::Device;
use crate::pad::{StandardPad, PAD_FIELD_PAGE};
use evdev::{AbsoluteAxisCode as A, InputEvent, KeyCode as K};
use std::collections::HashMap;

/// One evdev axis with the range the DEVICE reports for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Axis {
    pub code: A,
    pub min: i32,
    pub max: i32,
}

impl Axis {
    /// A neutral axis over `min..=max`, whose rest is the middle of that range.
    const fn new(code: A, min: i32, max: i32) -> Self {
        Axis { code, min, max }
    }

    /// The axis's own default, as `EVIOCGABS` reports it when the driver has not changed it.
    const fn spec(code: A, min: i32, max: i32) -> Self {
        Axis::new(code, min, max)
    }

    /// `0..=1` across the axis's own range. Used for triggers, whose rest is the low end.
    #[must_use]
    pub fn fraction(&self, raw: i32) -> f32 {
        let span = (i64::from(self.max) - i64::from(self.min)).max(1) as f32;
        (i64::from(raw) - i64::from(self.min)).clamp(0, i64::from(self.max) - i64::from(self.min)) as f32
            / span
    }

    /// `-1..=1` with the middle of the axis's range at zero. Used for sticks, whose rest is centred.
    #[must_use]
    pub fn centred(&self, raw: i32) -> f32 {
        self.fraction(raw) * 2.0 - 1.0
    }
}

/// Which evdev codes are which part of a standard pad, resolved once per device from what it reports.
///
/// `None` for any part the device does not have: absence is a fact, and the decoder treats it as a
/// part that rests rather than inventing values for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Map {
    pub left: Option<(Axis, Axis)>,
    pub right: Option<(Axis, Axis)>,
    pub triggers: Option<(Axis, Axis)>,
    /// evdev key code → W3C button bit.
    pub buttons: Vec<(K, u16)>,
}

impl Map {
    /// The evdev code → W3C button-bit table, from `linux/input-event-codes.h`.
///
///    /// The four face buttons are named positionally by the kernel — `BTN_NORTH` is the *top* button,
    /// whatever glyph a vendor prints on it — so a PlayStation pad and an Xbox pad land on the same
    /// bits without either vendor's naming leaking in. The d-pad keeps its own bits and travels as a
    /// hat, exactly as on the HID path.
    ///
    /// Two codes have no standard-pad equivalent and are deliberately absent: there is no Linux evdev
    /// code for a share/capture button, and pads that have one report it as a vendor-specific code, so
    /// [`crate::pad::button::CAPTURE`] has no Linux source and a bind to it simply never fires here.
    /// Mapping a guess would be worse than the gap.
    const BUTTONS: &'static [(K, u16)] = &[
        (K::BTN_SOUTH, crate::pad::button::SOUTH),
        (K::BTN_EAST, crate::pad::button::EAST),
        (K::BTN_WEST, crate::pad::button::WEST),
        (K::BTN_NORTH, crate::pad::button::NORTH),
        (K::BTN_TL, crate::pad::button::LEFT_SHOULDER),
        (K::BTN_TR, crate::pad::button::RIGHT_SHOULDER),
        (K::BTN_SELECT, crate::pad::button::BACK),
        (K::BTN_START, crate::pad::button::START),
        (K::BTN_THUMBL, crate::pad::button::LEFT_STICK),
        (K::BTN_THUMBR, crate::pad::button::RIGHT_STICK),
        (K::BTN_MODE, crate::pad::button::HOME),
        (K::BTN_DPAD_UP, crate::pad::button::DPAD_UP),
        (K::BTN_DPAD_DOWN, crate::pad::button::DPAD_DOWN),
        (K::BTN_DPAD_LEFT, crate::pad::button::DPAD_LEFT),
        (K::BTN_DPAD_RIGHT, crate::pad::button::DPAD_RIGHT),
    ];

    /// Every axis this module knows how to place, with the kernel's default range for it.
    ///
    /// The kernel's `input-event-codes.h` gives each of these `0 ..= 65535`, and a reading from the
    /// device overrides it — but a device can report an axis whose range this process cannot read
    /// (a permissions quirk on the node, a driver that answers late), and using the kernel's own
    /// default is better than assuming a narrower width and silently halving a deflection.
    const KNOWN_AXES: &'static [A] = &[
        A::ABS_X,
        A::ABS_Y,
        A::ABS_RX,
        A::ABS_RY,
        A::ABS_Z,
        A::ABS_RZ,
        A::ABS_THROTTLE,
        A::ABS_BRAKE,
        A::ABS_GAS,
        A::ABS_RUDDER,
    ];

    /// The kernel's default absolute-axis range for a code this module knows.
    fn default_axis(code: A) -> Axis {
        Axis::spec(code, 0, 65535)
    }

    /// Is this code one this module knows where to put? A caller resolving a device's ranges uses it
    /// to tell "the driver said nothing readable about an axis I place" from "this is a different
    /// axis I have no place for".
    #[must_use]
    pub fn known(code: A) -> bool {
        Self::KNOWN_AXES.contains(&code)
    }

    /// Resolve a map from what a device reports.
    ///
    /// `axes` is `(code, its reported range)` for every absolute axis the device has. The stick and
    /// trigger assignment follows the kernel's convention first (`ABS_X/Y` left, `ABS_RX/RY` right,
    /// `ABS_Z/RZ` triggers) and falls back to the automotive names some pads use for their triggers
    /// (`ABS_THROTTLE`/`ABS_BRAKE`, `ABS_GAS`/`ABS_RUDDER`), because a pad whose triggers are not on
    /// Z/RZ is common and its triggers should still work.
    ///
    /// A device with no absolute axes is not a pad and yields `None`: that is what keeps the Razer
    /// mouse, a laptop's touchpad and neuron's own virtual nodes out of a gamepad source.
    #[must_use]
    pub fn resolve(axes: &[(A, Axis)], keys: &[K]) -> Option<Self> {
        // ONLY what the device reports counts. A previous version treated any code this module knew as
        // present whenever the device reported some axis at all, which invented a pair of triggers for
        // every pad — including the many pads with no triggers, whose correct reading is "rests low,
        // not a trigger yet". The caller passes one entry per reported axis, using the kernel's default
        // range for any whose own range could not be read.
        let has = |code: A| {
            axes
                .iter()
                .find(|(have, _)| *have == code)
                .map(|(_, axis)| *axis)
        };
        // Sticks are what make it a pad: one centred pair, and the right one optional (many pads
        // report only one stick, and reporting one is honest).
        let left = match (has(A::ABS_X), has(A::ABS_Y)) {
            (Some(x), Some(y)) => Some((x, y)),
            _ => None,
        };
        let right = match (has(A::ABS_RX), has(A::ABS_RY)) {
            (Some(x), Some(y)) => Some((x, y)),
            _ => None,
        };
        if left.is_none() && right.is_none() {
            return None;
        }
        let triggers = match (has(A::ABS_Z), has(A::ABS_RZ)) {
            (Some(l), Some(r)) => Some((l, r)),
            _ => match (has(A::ABS_THROTTLE), has(A::ABS_BRAKE)) {
                (Some(l), Some(r)) => Some((l, r)),
                _ => match (has(A::ABS_GAS), has(A::ABS_RUDDER)) {
                    (Some(l), Some(r)) => Some((l, r)),
                    _ => None,
                },
            },
        };
        Some(Map {
            left,
            right,
            triggers,
            buttons: Self::BUTTONS
                .iter()
                .filter(|(code, _)| keys.contains(code))
                .copied()
                .collect(),
        })
    }

    /// The stick axes, whose rest is the MIDDLE of their range.
    #[must_use]
    pub fn stick_axes(&self) -> Vec<Axis> {
        [self.left, self.right]
            .into_iter()
            .flatten()
            .flat_map(|(x, y)| [x, y])
            .collect()
    }

    /// The trigger axes, whose rest is the LOW end of their range.
    ///
    /// The distinction is load-bearing. A trigger is not a centred axis: seeding it at its midpoint
    /// would present every pad as half-triggered from the first event, and the analog model — which
    /// decides what an axis IS by watching where it rests — would then spend its settling period
    /// deciding whether these were triggers at all.
    #[must_use]
    pub fn trigger_axes(&self) -> Vec<Axis> {
        self.triggers.map(|(l, r)| vec![l, r]).unwrap_or_default()
    }

    /// Every axis this map places.
    #[must_use]
    pub fn axes(&self) -> Vec<Axis> {
        [self.stick_axes(), self.trigger_axes()].concat()
    }
}

/// One pad's live state, built from its evdev events.
///
/// Pure: it holds no device, no file and no thread, so a test drives it with the kernel's own event
/// codes and asserts the shared [`StandardPad`] that comes out. That is the whole contract with the
/// rest of neuron — everything above this line is platform-agnostic and already tested.
#[derive(Clone, Debug)]
pub struct Feed {
    /// Which evdev codes are which part of this pad.
    pub map: Map,
    /// The last raw value per axis, and the last state per button.
    axes: HashMap<A, i32>,
    keys: HashMap<K, bool>,
    pad: StandardPad,
}

impl Feed {
    /// A feed for `map`, resting: every axis at its own rest, every button up.
    #[must_use]
    pub fn new(map: Map) -> Self {
        let mut feed = Feed {
            map,
            axes: HashMap::new(),
            keys: HashMap::new(),
            pad: StandardPad::default(),
        };
        feed.seed();
        feed
    }

    /// Put every axis at the rest position its own kind implies — a stick at the middle of its range,
    /// a trigger at the low end — so a pad reads as resting before its first event arrives.
    fn seed(&mut self) {
        for axis in self.map.stick_axes() {
            self.axes.insert(axis.code, midpoint(&axis));
        }
        for axis in self.map.trigger_axes() {
            self.axes.insert(axis.code, axis.min);
        }
        self.recompute();
    }

    /// Apply one evdev event, returning whether the pad's state changed.
    ///
    /// Only axes and buttons matter: synchronization frames, MSC_SCAN codes and force-feedback
    /// status events all arrive on the same stream and are bookkeeping, not a pad's state. A repeated
    /// value (the kernel sends one event per change, so this is rare) is not a change.
    pub fn apply(&mut self, event: &InputEvent) -> bool {
        match event.destructure() {
            evdev::EventSummary::AbsoluteAxis(_, code, value) => {
                if self.axes.insert(code, value) == Some(value) {
                    return false;
                }
            }
            evdev::EventSummary::Key(_, code, value) => {
                // 1 is down, 0 is up; the kernel also sends 2 for autorepeat, which is not a new press.
                let pressed = value != 0;
                if self.keys.insert(code, pressed) == Some(pressed) {
                    return false;
                }
            }
            _ => return false,
        }
        let before = self.pad;
        self.recompute();
        before != self.pad
    }

    /// Rebuild the standard pad from the last raw values.
    fn recompute(&mut self) {
        let mut pad = StandardPad::default();
        for (code, bit) in &self.map.buttons {
            if self.keys.get(code).copied().unwrap_or(false) {
                pad.buttons |= 1 << bit;
            }
        }
        if let Some((x, y)) = self.map.left {
            pad.left_x = self.centred(x);
            pad.left_y = self.centred(y);
        }
        if let Some((x, y)) = self.map.right {
            pad.right_x = self.centred(x);
            pad.right_y = self.centred(y);
        }
        if let Some((l, r)) = self.map.triggers {
            pad.left_trigger = self.fraction(l);
            pad.right_trigger = self.fraction(r);
        }
        self.pad = pad;
    }

    fn centred(&self, axis: Axis) -> f32 {
        axis.centred(self.raw(axis))
    }

    fn fraction(&self, axis: Axis) -> f32 {
        axis.fraction(self.raw(axis))
    }

    /// The raw value for an axis, or its rest when no event has arrived for it — the middle for a
    /// stick, the low end for a trigger.
    fn raw(&self, axis: Axis) -> i32 {
        self.axes.get(&axis.code).copied().unwrap_or_else(|| {
            if self.map.trigger_axes().iter().any(|t| t.code == axis.code) {
                axis.min
            } else {
                midpoint(&axis)
            }
        })
    }

    /// The pad's current state.
    #[must_use]
    pub fn pad(&self) -> StandardPad {
        self.pad
    }

    /// The analog device that turns this pad's values into sticks and hits, shared with every other
    /// platform's pad source.
    #[must_use]
    pub fn device(&self, device: &mut Device) -> Vec<(u16, u16)> {
        let mut hits = self.pad.button_hits();
        hits.extend(device.observe(&self.pad.values(), now_ms()));
        hits
    }
}

/// The middle of an axis's range, as an integer. For a 0..=65535 axis that is 32767, which reads as
/// a deflection of about 1.5e-5 — three orders of magnitude below the model's rest threshold, and the
/// reason no axis here is compared against a hard-coded centre.
fn midpoint(axis: &Axis) -> i32 {
    axis.min + (axis.max - axis.min) / 2
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

/// Whether this pad's page/usage is a standard-pad control, for [`crate::analog`]'s labelling.
#[must_use]
pub fn is_pad_page(page: u16) -> bool {
    page == crate::pad::PAD_PAGE || page == PAD_FIELD_PAGE
}

// ── the live arm: enumerate, listen, publish ───────────────────────────────────────────────────

use crate::worker;
use std::sync::Arc;

/// How often pads are looked for. A pad plugged in mid-session has to appear without a restart, and a
/// pad that leaves has to let go of anything it held — both of which are ordinary events on a desk,
/// not exceptional ones worth a long interval.
const RESCAN: std::time::Duration = std::time::Duration::from_secs(2);

/// A pad this session can see.
pub struct Pad {
    /// The key every shared slot uses for this pad: its display name and the node behind it, in one
    /// string two identical pads cannot collide on.
    pub key: String,
    /// The evdev node, which is what a worker opens.
    pub node: String,
    pub map: Map,
}

impl Pad {
    /// The node path out of a key, the other half of [`Self::key`]'s format. One function both ways,
    /// with the format pinned by a test, so a worker can never open the wrong device from a name.
    #[must_use]
    pub fn node_of(key: &str) -> Option<&str> {
        key.rsplit_once(" [").and_then(|(_, node)| node.strip_suffix(']'))
    }
}

/// Start the Linux gamepad source. Idempotent, and called from [`crate::pad::start_platform_sources`]
/// beside the Windows one.
///
/// One worker per pad and one supervisor for arrival and departure, with nothing shared but the
/// process-wide slots the Windows loop also uses. A pad's own thread blocks in the kernel's event
/// read, which is what it is for; the supervisor is idle 7/8 of the time and does only bookkeeping.
pub fn start() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        if !worker::spawn_detached("neuron-pads-linux", supervise) {
            eprintln!("[pads] could not start the gamepad source");
        }
    });
}

/// Every pad this session can see, and the nodes that were left out with a reason.
///
/// The reason is the point: a pad whose node the user cannot read is invisible without it, and
/// "no pads" sends the reader looking at their controller rather than at their permissions.
#[must_use]
pub fn discover() -> (Vec<Pad>, Vec<String>) {
    let mut pads = Vec::new();
    let mut skipped = Vec::new();
    // Every node `enumerate` handed back (resolved or not): the unreadable walk below must
    // not re-report a readable-but-unresolved pad as unreadable.
    let mut enumerated: Vec<String> = Vec::new();
    // `enumerate` is lazy and infallible; each node's `open()` below is the permission test.
    for (node_path, node) in evdev::enumerate() {
        // Opening for read is also the permission test: a node the user cannot read never opens, and
        // `evdev::enumerate` only hands back nodes whose device directory is visible — so an
        // unreadable pad is invisible here, which is why `skipped` speaks about node directories too.
        let node_path = node_path.display().to_string();
        enumerated.push(node_path.clone());
        let name = node.name().unwrap_or("unnamed pad").to_string();
        // Our own virtual nodes are not pads: a replaying control has a stick on it, and feeding one
        // back in would make neuron's own output look like a user's input.
        if name.starts_with("neuron ") {
            continue;
        }
        // Each axis with the device's OWN range, from one `EVIOCGABS` pass — never a guessed width,
        // which would silently halve a deflection on a pad that reports a different one.
        let ranges: std::collections::HashMap<A, Axis> = node
            .get_absinfo()
            .map(|infos| {
                infos
                    .map(|(code, info)| {
                        (code, Axis::new(code, info.minimum(), info.maximum()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let axes: Vec<(A, Axis)> = node
            .supported_absolute_axes()
            .map(|set| {
                set.iter()
                    .map(|code| {
                        let axis = ranges
                            .get(&code)
                            .copied()
                            .unwrap_or_else(|| Map::default_axis(code));
                        (code, axis)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let keys: Vec<K> = node
            .supported_keys()
            .map(|set| set.iter().collect())
            .unwrap_or_default();
        match Map::resolve(&axes, &keys) {
            Some(map) => pads.push(Pad {
                key: format!("{name} [{node_path}]"),
                node: node_path,
                map,
            }),
            // No absolute axes means no sticks to aim with. That is worth saying only for a device
            // that has face buttons or a d-pad — otherwise it is a keyboard or a mouse, and naming it
            // would be noise in a report about pads.
            None if looks_like_a_pad(&keys) => {
                skipped.push(format!("{name}: face buttons but no absolute axes, so no sticks"));
            }
            None => {}
        }
    }
    skipped.extend(unreadable_pad_nodes(&pads, &enumerated));
    (pads, skipped)
}

/// Pad-shaped nodes `evdev::enumerate()` never handed back — the unreadable ones, which are
/// exactly the case the permission hint exists for. `enumerate` only yields nodes that open, so
/// without this walk a pad the user cannot read produces no entry and no reason at all.
///
/// The walk is sysfs-only (names and modaliases are world-readable): a node counts as
/// pad-shaped when its modalias carries a face/d-pad button code (BTN_SOUTH 0x130,
/// BTN_NORTH 0x133, BTN_DPAD_UP 0x220 — the same triples `looks_like_a_pad` checks in the
/// opened-device world), which keeps keyboards and mice out of a pads report.
fn unreadable_pad_nodes(pads: &[Pad], enumerated: &[String]) -> Vec<String> {
    let known: std::collections::HashSet<&str> = pads.iter().map(|pad| pad.node.as_str()).collect();
    let enumerated: std::collections::HashSet<&str> = enumerated.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(node_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !node_name.starts_with("event")
            || known.contains(path.to_str().unwrap_or_default())
            || enumerated.contains(path.to_str().unwrap_or_default())
        {
            continue;
        }
        let sysroot = format!("/sys/class/input/{node_name}/device");
        let Ok(name) = std::fs::read_to_string(format!("{sysroot}/name")) else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.starts_with("neuron ") {
            continue;
        }
        let modalias = std::fs::read_to_string(format!("{sysroot}/modalias")).unwrap_or_default();
        // Face buttons alone also match full keyboards (their modalias lists game keys in the
        // same k-group): a pad also publishes absolute axes (the sticks). Require both.
        if !modalias_has_pad_button(&modalias) || !sysfs_abs_has_sticks(&sysroot) {
            continue;
        }
        out.push(format!(
            "{name} [{}]: exists but this session cannot read it \u{2014} the udev rule in \
             packaging/linux/70-neuron.rules grants read access",
            path.display()
        ));
    }
    out
}

/// Whether a sysfs modalias lists a face-button or d-pad key code in its `k…` group
/// (BTN_SOUTH `0x130`, BTN_NORTH `0x133`, BTN_DPAD_UP `0x220`, hex in the modalias).
/// Whether the device publishes stick axes, from the world-readable
/// `capabilities/abs` bitmask: word 0 (the LAST hex word sysfs prints) bit 0 = ABS_X,
/// bit 1 = ABS_Y. The modalias `a…` group is packed range letters with no comma before
/// the group letter, so it cannot be parsed the way the `k…` group can — the bitmask is
/// the honest source.
fn sysfs_abs_has_sticks(sysroot: &str) -> bool {
    let Ok(mask) = std::fs::read_to_string(format!("{sysroot}/capabilities/abs")) else {
        return false;
    };
    let Some(word0) = mask.split_whitespace().next_back() else {
        return false;
    };
    u64::from_str_radix(word0, 16).is_ok_and(|bits| bits & 0b11 == 0b11)
}

fn modalias_has_pad_button(modalias: &str) -> bool {
    let Some(kgroup) = modalias.split(",k").nth(1) else {
        return false;
    };
    kgroup.split(',').take_while(|token| {
        !token.is_empty() && token.chars().all(|c| c.is_ascii_hexdigit())
    }).any(|token| matches!(token, "130" | "133" | "220"))
}

/// Whether a keys-only device looks like a pad at all — a d-pad or face buttons with no axes.
fn looks_like_a_pad(keys: &[K]) -> bool {
    keys.iter()
        .any(|key| matches!(*key, K::BTN_SOUTH | K::BTN_NORTH | K::BTN_DPAD_UP))
}

/// Which of the pads found by a scan need a worker right now: the ones with no live worker of their own.
///
/// Extracted from [`supervise`] so the three cases that matter are three unit tests rather than three
/// things a live session has to be caught doing — a pad appearing, the same pad appearing again, and a
/// pad whose worker has ended.
#[must_use]
fn wants_worker(
    found: &[String],
    live: &std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>>,
) -> Vec<String> {
    found
        .iter()
        .filter(|key| {
            !live
                .get(*key)
                .is_some_and(|alive| alive.load(std::sync::atomic::Ordering::SeqCst))
        })
        .cloned()
        .collect()
}

/// Watch for pads arriving and leaving.
///
/// # The set is LIVENESS, not attempts
///
/// Each entry is a flag the pad's own worker clears when it ends, and the supervisor starts a worker for
/// any pad whose flag has fallen. The first version of this pushed the key into a `Vec` and never removed
/// it, which had two consequences: a pad whose node could not be opened on the first scan — udev has not
/// applied the rule yet, or a Bluetooth pad paired a second after the tray started — stayed invisible for
/// the rest of the session, and the comment above the loop described pruning that no code performed.
/// Liveness fixes both: the worker clears the flag on every exit path, so a retry happens.
///
/// # The worker owns the release, not the loop
///
/// The pad's sticks and held buttons are released by the worker through
/// [`worker::spawn_notify`]'s completion callback, so a panic inside the pad's own code releases them
/// too. A release written at the end of the worker's body is skipped by a panic, and a bind held by a pad
/// that crashed stays held until something else says it is not — with no way to clear it. That is the
/// worst outcome this subsystem has, and it is why the cleanup is attached to the spawn.
fn supervise() {
    let mut live: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>> =
        std::collections::HashMap::new();
    let mut next_scan = std::time::Instant::now();
    let mut last_skipped: Vec<String> = Vec::new();
    loop {
        if std::time::Instant::now() >= next_scan {
            next_scan = std::time::Instant::now() + RESCAN;
            let (found, skipped) = discover();
            // Log only on CHANGE: a permanently-attached unreadable/keys-only device would
            // otherwise re-print the same line every scan for the process's whole life.
            if !skipped.is_empty() && skipped != last_skipped {
                eprintln!("[pads] {}", skipped.join("; "));
            }
            last_skipped = skipped;
            // A worker that has ended stops being the owner of its pad, so its entry is dropped and the
            // next scan starts another one — which is what makes a pad that failed to open retry.
            live.retain(|_, alive| alive.load(std::sync::atomic::Ordering::SeqCst));
            let keys: Vec<String> = found.iter().map(|pad| pad.key.clone()).collect();
            for pad in found {
                if !wants_worker(&keys, &live).contains(&pad.key) {
                    continue;
                }
                let key = pad.key.clone();
                let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
                live.insert(key.clone(), alive.clone());
                let worker_alive = alive.clone();
                let release_key = key.clone();
                let started = worker::spawn_notify(
                    "neuron-pad",
                    move || listen(pad),
                    move |_| {
                        // Every exit, including a panic and a refusal to spawn: the pad is no longer
                        // ours, so nothing it held may stay held.
                        worker_alive.store(false, std::sync::atomic::Ordering::SeqCst);
                        release(&release_key);
                    },
                );
                if !started {
                    eprintln!("[pads] no thread for {key}");
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// One pad's worker: feed every event through [`Feed`], publish on change. Its own device read failing is
/// what an unplug looks like, and the completion callback above does the releasing.
fn listen(pad: Pad) {
    let Ok(mut node) = evdev::Device::open(&pad.node) else {
        // The common case on Linux: the pad enumerated but udev has not applied its rule yet. Say so once
        // and let the supervisor come back — the alternative is a pad invisible until the tray restarts.
        eprintln!("[pads] {} is not readable yet; looking again", pad.key);
        return;
    };
    let mut feed = Feed::new(pad.map);
    let mut analog = crate::analog::Devices::default();
    let mut last: Vec<(u16, u16)> = Vec::new();
    // Seat the sticks before the first event so the analog model can learn these axes are sticks.
    crate::analog::publish_sticks(&pad.key, analog.device(&pad.key).sticks());
    loop {
        let events = match node.fetch_events() {
            Ok(events) => events,
            Err(error) => {
                eprintln!("[pads] {} stopped reading: {error}", pad.key);
                break;
            }
        };
        let mut changed = false;
        for event in events {
            changed |= feed.apply(&event);
        }
        if !changed {
            continue;
        }
        let pad_state = feed.pad();
        let device = analog.device(&pad.key);
        let mut hits = pad_state.button_hits();
        hits.extend(device.observe(&pad_state.values(), now_ms()));
        crate::analog::publish_sticks(&pad.key, device.sticks());
        if last != hits {
            last.clone_from(&hits);
            crate::controls::inject_event(crate::controls::ControlEvent {
                // A gamepad node carries no pid: there is no process behind it to name, and a pad bind
                // is chosen by its button rather than by a product id. `None` says that honestly.
                // The STREAM is what carries this pad's identity (the pad key hashes to it, and the
                // key is display name + node, which two identical pads cannot collide on) — a shared
                // bucket let two pads cross-release each other's holds.
                pid: None,
                stream: crate::controls::Stream::Pad(crate::controls::pad_stream(&pad.key)),
                hits,
                raw: Vec::new(),
            });
        }
    }
}

/// Let go of everything a pad held: its sticks, its sensors, and any button it was holding down — the
/// last one matters because a bind stays held until something says it is not.
fn release(key: &str) {
    crate::sensors::forget(key);
    crate::analog::publish_sticks(key, Vec::new());
    crate::controls::inject_event(crate::controls::ControlEvent {
        pid: None,
        // The same stream id `listen` published, or the release would not match the pad's held entry
        // and a hold would outlive the pad.
        stream: crate::controls::Stream::Pad(crate::controls::pad_stream(key)),
        hits: Vec::new(),
        raw: Vec::new(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pad::button;

    /// One key event, the way evdev 0.13 carries them.
    fn key(code: K, down: bool) -> InputEvent {
        InputEvent::new(evdev::EventType::KEY.0, code.0, i32::from(down))
    }

    /// One absolute-axis event, likewise.
    fn axis(code: A, value: i32) -> InputEvent {
        InputEvent::new(evdev::EventType::ABSOLUTE.0, code.0, value)
    }

    /// The kernel's own defaults for the axes a pad reports, as `EVIOCGABS` gives them.
    fn xbox_axes() -> Vec<(A, Axis)> {
        vec![
            (A::ABS_X, Axis::spec(A::ABS_X, 0, 65535)),
            (A::ABS_Y, Axis::spec(A::ABS_Y, 0, 65535)),
            (A::ABS_RX, Axis::spec(A::ABS_RX, 0, 65535)),
            (A::ABS_RY, Axis::spec(A::ABS_RY, 0, 65535)),
            (A::ABS_Z, Axis::spec(A::ABS_Z, 0, 65535)),
            (A::ABS_RZ, Axis::spec(A::ABS_RZ, 0, 65535)),
        ]
    }

    fn xbox_keys() -> Vec<K> {
        Map::BUTTONS.iter().map(|(code, _)| *code).collect()
    }

    /// An axis's own range is the contract: a 0..65535 pad resting at its midpoint and a
    /// -32768..32767 pad resting at zero both come out centred, and neither halves a deflection.
    #[test]
    fn each_axis_normalises_through_its_own_range() {
        let wide = Axis::spec(A::ABS_X, 0, 65535);
        assert_eq!(wide.fraction(0), 0.0);
        assert_eq!(wide.fraction(65535), 1.0);
        assert_eq!(wide.centred(0), -1.0);
        // No integer is the exact middle of a 0..65535 range — the midpoint is 32767.5 — so the nearest
        // value reads as a deflection of about 1.5e-5, far below the model's `STILL` threshold. That
        // tiny offset is the reason the axis is normalised from its own range rather than compared
        // against a hard-coded centre.
        assert!((wide.centred(32768) - 0.0).abs() < 1e-3, "near enough to centre to rest");
        assert_eq!(wide.centred(65535), 1.0);

        let signed = Axis::spec(A::ABS_X, -32768, 32767);
        assert_eq!(signed.fraction(-32768), 0.0);
        assert!((signed.centred(0) - 0.0).abs() < 1e-3, "zero is the middle of a signed range");
        assert!(signed.centred(-32768) < -0.99 && signed.centred(32767) > 0.99);

        // A degenerate range must not divide by zero, and must read as fully low rather than NaN.
        let flat = Axis::spec(A::ABS_X, 5, 5);
        assert!(flat.fraction(5).is_finite());
    }

    /// The kernel's codes map to the W3C bits positionally, so any vendor's pad lands on the same
    /// controls. The names are what make this checkable: `BTN_NORTH` is the TOP button.
    #[test]
    fn the_kernel_button_codes_reach_the_standard_bits() {
        let map = Map::resolve(&xbox_axes(), &xbox_keys()).expect("a pad");
        let mut feed = Feed::new(map);
        for (code, bit) in [
            (K::BTN_SOUTH, button::SOUTH),
            (K::BTN_EAST, button::EAST),
            (K::BTN_WEST, button::WEST),
            (K::BTN_NORTH, button::NORTH),
            (K::BTN_TL, button::LEFT_SHOULDER),
            (K::BTN_TR, button::RIGHT_SHOULDER),
            (K::BTN_SELECT, button::BACK),
            (K::BTN_START, button::START),
            (K::BTN_THUMBL, button::LEFT_STICK),
            (K::BTN_THUMBR, button::RIGHT_STICK),
            (K::BTN_MODE, button::HOME),
            (K::BTN_DPAD_UP, button::DPAD_UP),
            (K::BTN_DPAD_DOWN, button::DPAD_DOWN),
            (K::BTN_DPAD_LEFT, button::DPAD_LEFT),
            (K::BTN_DPAD_RIGHT, button::DPAD_RIGHT),
        ] {
            assert!(feed.apply(&key(code, true)), "{code:?} press");
            assert_ne!(feed.pad().buttons & (1 << bit), 0, "{code:?} must set bit {bit}");
            feed.apply(&key(code, false));
            assert_eq!(feed.pad().buttons & (1 << bit), 0, "{code:?} must clear bit {bit}");
        }
    }

    /// A resting pad is two centred sticks and two low triggers, which is what the analog model needs
    /// to learn that these axes ARE sticks rather than something that only sometimes moves.
    #[test]
    fn a_resting_pad_is_centred_with_nothing_held() {
        let feed = Feed::new(Map::resolve(&xbox_axes(), &xbox_keys()).expect("a pad"));
        let pad = feed.pad();
        assert!(pad.buttons == 0, "nothing held");
        for value in [pad.left_x, pad.left_y, pad.right_x, pad.right_y] {
            assert!(value.abs() < 0.01, "a resting stick reads centred, got {value}");
        }
        assert!(pad.left_trigger < 0.01 && pad.right_trigger < 0.01, "triggers rest low");
        let mut device = Device::default();
        // The rest has to SETTLE before the model calls these sticks, which is the model's own rule
        // and the reason a pad that starts moving instantly is not treated as a stick.
        let mut now = 0u64;
        for _ in 0..400 {
            now += 8;
            device.observe(&feed.pad().values(), now);
        }
        assert_eq!(device.sticks().len(), 2, "left and right sticks pair up from a rest");
    }

    /// A full stick deflection reaches ±1 and a trigger a full pull reaches 1, through the shared
    /// shape — so a bind that fires on the HID path fires here too.
    #[test]
    fn full_deflections_reach_the_shared_shape() {
        let mut feed = Feed::new(Map::resolve(&xbox_axes(), &xbox_keys()).expect("a pad"));
        feed.apply(&axis(A::ABS_X, 65535));
        feed.apply(&axis(A::ABS_Y, 0));
        feed.apply(&axis(A::ABS_Z, 65535));
        let pad = feed.pad();
        assert!((pad.left_x - 1.0).abs() < 1e-6, "{}", pad.left_x);
        assert!((pad.left_y + 1.0).abs() < 1e-6, "{}", pad.left_y);
        assert!((pad.left_trigger - 1.0).abs() < 1e-6, "{}", pad.left_trigger);
    }

    /// Triggers on the automotive axis names — some pads and some fight sticks have no Z/RZ — still
    /// drive the same two triggers, because a pad without them should read as "no triggers yet" and
    /// not as "two triggers stuck at zero".
    #[test]
    fn triggers_on_the_automotive_axes_still_drive_the_shared_shape() {
        let axes = vec![
            (A::ABS_X, Axis::spec(A::ABS_X, 0, 65535)),
            (A::ABS_Y, Axis::spec(A::ABS_Y, 0, 65535)),
            (A::ABS_THROTTLE, Axis::spec(A::ABS_THROTTLE, 0, 255)),
            (A::ABS_BRAKE, Axis::spec(A::ABS_BRAKE, 0, 255)),
        ];
        let mut feed = Feed::new(Map::resolve(&axes, &xbox_keys()).expect("a pad"));
        assert!(feed.pad().left_trigger < 0.01, "a throttle axis rests low");
        feed.apply(&axis(A::ABS_THROTTLE, 255));
        assert!((feed.pad().left_trigger - 1.0).abs() < 1e-6, "{}", feed.pad().left_trigger);
        assert!(feed.map.right.is_none(), "no right stick was reported, so none is invented");
    }

    /// A pad with no triggers at all is still a pad: two triggers resting low, not two sticks.
    #[test]
    fn a_pad_with_no_triggers_is_still_a_pad() {
        let axes = vec![
            (A::ABS_X, Axis::spec(A::ABS_X, 0, 65535)),
            (A::ABS_Y, Axis::spec(A::ABS_Y, 0, 65535)),
        ];
        let map = Map::resolve(&axes, &xbox_keys()).expect("a pad with one stick");
        assert!(map.triggers.is_none());
        let feed = Feed::new(map);
        assert!(feed.pad().left_trigger < 0.01 && feed.pad().right_trigger < 0.01);
        assert!(feed.map.right.is_none());
    }

    /// A device with no absolute axes is not a pad. This is the rule that keeps a mouse, a touchpad and
    /// neuron's own virtual input nodes out of the gamepad source — and `None` is the answer, not an
    /// empty map that every event would then silently feed.
    #[test]
    fn a_device_with_no_absolute_axes_is_not_a_pad() {
        assert!(Map::resolve(&[], &xbox_keys()).is_none(), "a keyboard is not a pad");
        assert!(Map::resolve(&[], &[K::BTN_LEFT]).is_none());
    }

    /// Only the buttons a device reports are mapped, so a bind to a button this pad lacks does not
    /// appear to exist.
    #[test]
    fn only_reported_buttons_are_mapped() {
        let keys = vec![K::BTN_SOUTH, K::BTN_START];
        let map = Map::resolve(&xbox_axes(), &keys).expect("a pad");
        assert_eq!(map.buttons.len(), 2);
        let mut feed = Feed::new(map);
        assert!(!feed.apply(&key(K::BTN_NORTH, true)));
        assert_eq!(feed.pad().buttons, 0, "an unmapped button does not press anything");
    }

    /// The pad's key has to survive a round trip through a string, because it is what the supervisor
    /// hands a worker and what every shared slot is keyed by. Two identical pads on one desk differ
    /// only by node, so the node has to be part of the key.
    /// The supervisor's three cases, without a kernel: a pad appearing needs a worker, the same pad
    /// appearing again does not (which is what stops two workers publishing the same pad's state), and a
    /// pad whose worker has ENDED needs one again — the case that made an unreadable pad invisible for the
    /// rest of the session.
    #[test]
    fn a_pad_needs_a_worker_when_it_has_none_and_again_when_its_worker_ends() {
        let mut live: std::collections::HashMap<String, Arc<std::sync::atomic::AtomicBool>> =
            std::collections::HashMap::new();
        let found = vec!["pad a [/dev/input/event26]".to_string()];

        // Nothing live: the pad needs a worker.
        assert_eq!(wants_worker(&found, &live), found);

        // A live worker owns it: no second worker, or two would publish the same pad's state.
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        live.insert(found[0].clone(), alive.clone());
        assert!(wants_worker(&found, &live).is_empty(), "a live worker means no second one");

        // The worker ended — a panic, an unplug, a node that would not open: the pad is wanted again.
        alive.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(wants_worker(&found, &live), found, "a dead worker means a retry");

        // Two pads, one live: only the other one is wanted.
        let second = "pad b [/dev/input/event30]".to_string();
        live.insert(
            found[0].clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        assert_eq!(wants_worker(&[found[0].clone(), second.clone()], &live), vec![second]);
    }

    #[test]
    fn a_pad_key_round_trips_and_separates_identical_pads() {
        let one = format!("{} [{}]", "PowerA Xbox One wired controller", "/dev/input/event26");
        let two = format!("{} [{}]", "PowerA Xbox One wired controller", "/dev/input/event30");
        assert_eq!(Pad::node_of(&one), Some("/dev/input/event26"));
        assert_eq!(Pad::node_of(&two), Some("/dev/input/event30"));
        assert_ne!(one, two, "two of the same pad must not share one slot");
        assert_eq!(Pad::node_of("a name with no node"), None);
    }

    /// The d-pad travels as a hat, exactly as the HID path does, so a diagonal direction reads the
    /// same here as there.
    #[test]
    fn the_dpad_travels_as_a_hat() {
        let mut feed = Feed::new(Map::resolve(&xbox_axes(), &xbox_keys()).expect("a pad"));
        feed.apply(&key(K::BTN_DPAD_UP, true));
        feed.apply(&key(K::BTN_DPAD_RIGHT, true));
        let values = feed.pad().values();
        let hat = values
            .iter()
            .find(|(field, _)| field.page == 0x01 && field.usage == 0x39)
            .expect("a hat field")
            .1;
        assert_eq!(hat, 2, "up-right is hat 2, the HID convention's clockwise order");
        // And the d-pad is not ALSO a button press, or every direction would fire a bind.
        assert!(feed.pad().button_hits().is_empty(), "{:?}", feed.pad().button_hits());
    }
}
