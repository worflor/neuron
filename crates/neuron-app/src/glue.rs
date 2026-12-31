// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The glue — binds every `State` callback to a `Runtime` operation and pushes engine data back
//! into the view. One place wires the whole GUI<->engine contract; the panels stay declarative.
//!
//! Everything here runs on the UI thread (device I/O is fast getter/setter round-trips). The
//! exceptions — lighting animation, blocking gesture capture, macro compiles, and diagnostics —
//! run on worker threads that post results back via `slint::invoke_from_event_loop`.
//!
//! Two cross-cutting disciplines this layer owns:
//!   * STATE TRUTH — every mutation refreshes what it invalidated (rows after an apply, the rules
//!     list after a wedge commit, the live engine after any config write via
//!     `dispatch::request_reload`), and every readout is SEEDED from persisted/device truth at
//!     install (no compile-time default masquerading as a reading).
//!   * HONEST FEEDBACK — failures refuse loudly before writing; successes name what they did; an
//!     op that didn't happen (no endpoint, no device) never reports as if it did.

use crate::mic;
use crate::migrate;
use crate::runtime::{self, AppRuntime};
use crate::ui::{
    AppRuleRow, AppWindow, BadgeView, BeaconMacro, ChromaDeviceRow, ChromaStreamRow, SurfaceOwnerRow, CheckCell, CheckLine, ClipboardOperationRow, ClipboardVariable, DeviceRow, DiagRow, EffectParam,
    EffectRow, EffectTileMeta, GlyphChip, HapticDeviceRow, ImportLine, KnobRow, LightingLayerChoice, LightingPresetChoice, MacroBlock, MacroCard, MaterialCard, OrganRow,
    ParticleItem, PingKind, PocketCard, ProfileRow, RadialSector, RhythmBindRow, RuleRow, SpectrumFrame, GradientPreset, PairChip,
    SpectrumStop, LightingStackRow,
    DeviceActions, State, Theme,
};
use neuron::macros::{document_to_source, value_to_source, MacroDocument, MacroMode, MacroNode, Value};
use neuron::import::Imported;
use neuron::lighting::Rgb;
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// The "off" colour of an LED cell — what `clear` paints and what an unpainted grid shows.
const GRID_OFF: slint::Color = slint::Color::from_rgb_u8(0x0c, 0x0d, 0x10);

/// Display floor for LIVE frames: per-channel max against [`GRID_OFF`], so a black pixel renders
/// as the render's own "off" well instead of a pure-black hole. Without this, an idle reactive
/// effect (Typing Heat with nobody typing) painted the entire board DARKER than an empty grid —
/// the page's hero area reading as a failed render. Lit channels are far above the floor, so real
/// colours pass through untouched; this shifts nothing on the wire (display-only seam).
fn grid_display(r: u8, g: u8, b: u8) -> slint::Color {
    slint::Color::from_rgb_u8(r.max(0x0c), g.max(0x0d), b.max(0x10))
}

/// The inverse seam for anything read BACK off the grid model toward the wire: a pixel at (or
/// below) the display floor means "off", and off is `0,0,0` on the device — not the well colour.
/// This also closes a pre-existing leak: `erase` painted [`GRID_OFF`] into the model, so a
/// committed frame wrote `0c0d10` to erased LEDs — dim-glowing "off" cells on real hardware.
fn grid_wire(c: slint::Color) -> Rgb {
    if c.red() <= 0x0c && c.green() <= 0x0d && c.blue() <= 0x10 {
        Rgb::new(0, 0, 0)
    } else {
        Rgb::new(c.red(), c.green(), c.blue())
    }
}

/// Update the live LED model in place, creating it only when its shape is wrong.
/// Animated previews call this repeatedly; row writes preserve the rendered items.
fn update_grid_model(state: &State, px: Vec<slint::Color>) {
    let existing = state.get_grid_px();
    if let Some(model) = existing.as_any().downcast_ref::<VecModel<slint::Color>>() {
        if model.row_count() == px.len() {
            for (i, color) in px.into_iter().enumerate() {
                if model.row_data(i) != Some(color) {
                    model.set_row_data(i, color);
                }
            }
            return;
        }
    }
    state.set_grid_px(ModelRc::new(VecModel::from(px)));
}

/// Preserve rendered row identity while changing values; replace only a structural shape change.
fn update_value_model<T: Clone + PartialEq + 'static>(existing: ModelRc<T>, rows: Vec<T>, install: impl FnOnce(ModelRc<T>)) {
    if let Some(model) = existing.as_any().downcast_ref::<VecModel<T>>() {
        if model.row_count() == rows.len() {
            for (index, row) in rows.into_iter().enumerate() {
                if model.row_data(index).as_ref() != Some(&row) { model.set_row_data(index, row); }
            }
            return;
        }
    }
    install(ModelRc::new(VecModel::from(rows)));
}

thread_local! {
    static PARAM_TARGET: RefCell<Option<(crate::light_render::Target, neuron::pattern::LayerInstanceId)>> = const { RefCell::new(None) };
}

fn update_param_model(st: &State, mut rows: Vec<EffectParam>, target: Option<(crate::light_render::Target, neuron::pattern::LayerInstanceId)>) {
    let existing = st.get_light_params();
    let same_target = PARAM_TARGET.with(|previous| {
        let same = *previous.borrow() == target;
        *previous.borrow_mut() = target;
        same
    });
    let same_schema = same_target && existing.row_count() == rows.len() && rows.iter().enumerate().all(|(i, row)| {
        existing.row_data(i).is_some_and(|old| old.key == row.key && old.kind == row.kind)
    });
    if !same_schema {
        // An `only_when` param appearing or vanishing changes the row count; the rows that stay keep
        // their option previews so the picker thumbnails do not flash blank.
        let mut kept: Vec<String> = Vec::new();
        if same_target {
            for row in &mut rows {
                let old = (0..existing.row_count()).filter_map(|i| existing.row_data(i)).find(|old| {
                    old.key == row.key && old.kind == row.kind
                        && old.options.row_count() == row.options.row_count()
                        && (0..old.options.row_count()).all(|j| old.options.row_data(j) == row.options.row_data(j))
                });
                if let Some(old) = old {
                    row.options = old.options;
                    row.previews = old.previews;
                    kept.push(row.key.to_string());
                }
            }
        }
        forget_param_previews(&kept);
        st.set_light_params(ModelRc::new(VecModel::from(rows)));
        return;
    }
    let mut fresh = false;
    for (i, row) in rows.iter_mut().enumerate() {
        match existing.row_data(i) {
            Some(old) if old.options.row_count() == row.options.row_count()
                && (0..old.options.row_count()).all(|j| old.options.row_data(j) == row.options.row_data(j)) => {
                row.options = old.options;
                row.previews = old.previews;
            }
            _ => fresh = true,
        }
    }
    if fresh {
        forget_param_previews(&[]);
    }
    update_value_model(existing, rows, |model| st.set_light_params(model));
}

/// Blank preview images are about to replace the option previews on screen: forget which frames
/// they last showed, so the next frame of each option is drawn even when it matches the last one.
/// Options of the params in `keep` still hold their images and are left alone.
fn forget_param_previews(keep: &[String]) {
    LIGHT_PREVIEW.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.last_rgb.retain(|id, _| match id {
                crate::light_render::SurfaceId::ParamOption(key, _) => keep.contains(key),
                _ => true,
            });
        }
    });
}

/// The colour stops of the ColorPicker prism's horizontal gradient, evenly spaced; the twin of the
/// `@linear-gradient` stops on the prism in `ui/widgets/controls.slint`. Keep the two in step.
const PRISM_STOPS: [[u8; 3]; 8] = [
    [0xff, 0x3b, 0x5c], [0xff, 0x8f, 0x1f], [0xff, 0xd6, 0x0a], [0x34, 0xd6, 0x5a],
    [0x20, 0xc9, 0xd6], [0x2f, 0x7b, 0xff], [0x8a, 0x5c, 0xff], [0xff, 0x3b, 0x5c],
];

/// The hex (bare RRGGBB) of the prism pixel at `hue` across and `bright` up (both 0..1): the gradient
/// at x, darkened by the prism's brightness wash (clear down to 42% of the height, then to 60% black
/// at the bottom; the `#00000099` stop in `controls.slint`).
fn prism_hex(hue: f32, bright: f32) -> String {
    let x = hue.clamp(0.0, 1.0) * (PRISM_STOPS.len() - 1) as f32;
    let i = (x.floor() as usize).min(PRISM_STOPS.len() - 2);
    let f = x - i as f32;
    let down = 1.0 - bright.clamp(0.0, 1.0);
    let dark = 0.6 * ((down - 0.42) / 0.58).clamp(0.0, 1.0);
    let channel = |c: usize| {
        let base = f32::from(PRISM_STOPS[i][c]) * (1.0 - f) + f32::from(PRISM_STOPS[i + 1][c]) * f;
        (base * (1.0 - dark)).round().clamp(0.0, 255.0) as u8
    };
    format!("{:02x}{:02x}{:02x}", channel(0), channel(1), channel(2))
}

#[cfg(test)]
mod prism_tests {
    use super::{prism_hex, PRISM_STOPS};

    #[test]
    fn prism_picks_the_colour_it_draws() {
        for (i, stop) in PRISM_STOPS.iter().enumerate() {
            let hex = prism_hex(i as f32 / (PRISM_STOPS.len() - 1) as f32, 1.0);
            assert_eq!(hex, format!("{:02x}{:02x}{:02x}", stop[0], stop[1], stop[2]), "stop {i}");
        }
        // halfway between two stops, and the top 42% of the pad is not darkened
        assert_eq!(prism_hex(0.5 / 7.0, 1.0), "ff653e");
        assert_eq!(prism_hex(0.0, 0.58), "ff3b5c");
        // the bottom edge is the stop at 40% brightness
        assert_eq!(prism_hex(0.0, 0.0), "661825");
    }
}

/// The app's weak handle, installed ONCE at startup — the reach-back a non-UI subsystem
/// (`hidwatch`'s hardware-mute bridge, off a reader thread) needs to post onto the UI thread without
/// being threaded through as a parameter down through `hidwatch`/`decode`/`bridge_mic_mute`.
static UI: std::sync::OnceLock<slint::Weak<AppWindow>> = std::sync::OnceLock::new();
static UI_THREAD: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();
static LIGHTING_TARGET: std::sync::OnceLock<std::sync::Mutex<Option<(u16, String)>>> = std::sync::OnceLock::new();

/// Install the app's weak handle for [`notify_hardware_mute`] and any future non-UI caller. Call once,
/// as early as the weak handle exists (main.rs builds it before starting `hidwatch::start()`).
pub fn install_ui(weak: slint::Weak<AppWindow>) {
    let _ = UI.set(weak);
    let _ = UI_THREAD.set(std::thread::current().id());
}

fn lighting_target_snapshot() -> Option<(u16, String)> {
    LIGHTING_TARGET.get_or_init(|| std::sync::Mutex::new(None))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

fn publish_lighting_target(target: Option<(u16, String)>) {
    *LIGHTING_TARGET.get_or_init(|| std::sync::Mutex::new(None))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner) = target;
}

/// Has [`install_ui`] run yet? Startup-order contract probe for `hidwatch::start()`'s
/// `debug_assert` (main.rs installs the weak handle before arming hidwatch's reader threads).
pub fn ui_installed() -> bool {
    UI.get().is_some()
}

/// Is this audio endpoint's mute HARDWARE-owned — driven by a device that pushes a firmware tap-mute
/// event neuron bridges to the OS mute, rather than a plain software-only OS toggle? Two independent
/// ways an endpoint can qualify, either sufficing:
///   * `hidwatch::hardware_mute_products()` — the EMERGENT capability surface, populated from LIVE
///     dialect claiming (e.g. razer-audio's family-wide tap-mute vocabulary arming on the Seiren's
///     Consumer-Control pipe) — never from a def.
///   * a registry def that both declares a `MuteState` push (`[events]`) AND identifies this endpoint
///     by the def's `name`. Defs are the PER-DEVICE override layer, so this stays a live, additional
///     check alongside the emergent one — a curated def naming a device the dialect surface hasn't
///     (yet) armed still counts.
/// Both legs resolve identity through the ONE shared predicate
/// (`neuron::audio::endpoint_matches_product`) — the same one `hidwatch::bridge_mic_mute` resolves
/// the OS endpoint with and `notify_hardware_mute` matches the UI row with, so what this gate
/// declares hardware-owned and what the bridge can actually reach can never drift apart.
/// This is the CAPABILITY gate behind `State.device-mute-hardware`, replacing the old `kind == "mic"`
/// string policy: a mic with neither (BlackShark-class) is host-invisible for mute, so it must not
/// claim to be hardware-owned. Thin shim over the pure [`hardware_mute_gate`], where tests live.
fn endpoint_has_hardware_mute(endpoint_name: &str) -> bool {
    hardware_mute_gate(endpoint_name, &crate::hidwatch::hardware_mute_products(), Some(&neuron::registry::shared()))
}

/// The PURE core of [`endpoint_has_hardware_mute`]: same two-leg decision, with the emergent surface
/// and the registry INJECTED so tests exercise the real gate against minted inputs (no global
/// stores, no disk registry). Keep every policy change HERE — the shim above only fetches the live
/// inputs.
fn hardware_mute_gate(
    endpoint_name: &str,
    emergent_products: &[String],
    registry: Option<&neuron::registry::Registry>,
) -> bool {
    emergent_products
        .iter()
        .any(|p| neuron::audio::endpoint_matches_product(endpoint_name, p))
        || registry.is_some_and(|r| {
            r.devices.iter().any(|d| {
                d.has_event(neuron::registry::EventKind::MuteState)
                    && neuron::audio::endpoint_matches_product(endpoint_name, &d.name)
            })
        })
}

/// The WRITE facet: is this mic endpoint's mute backed by a PROVEN device setter? True only when
/// `hidwatch::mute_writable_products()` — the emergent surface, populated ONLY when an arming
/// dialect's `audio_mute_writable()` said yes — identifies this endpoint (the same shared predicate
/// as `endpoint_has_hardware_mute`). The Seiren (read-only, see `RazerAudioDialect::
/// audio_mute_writable`) never lands there, so its control stays a live indicator, never an
/// interactive toggle that would contradict the firmware LED.
fn endpoint_mute_writable(endpoint_name: &str) -> bool {
    crate::hidwatch::mute_writable_products()
        .iter()
        .any(|p| neuron::audio::endpoint_matches_product(endpoint_name, p))
}

/// Bridge a device-pushed hardware mute event (see `hidwatch::bridge_mic_mute`) onto the UI thread —
/// SOURCE-AWARE: `product` is the USB product string of the mic that pushed the tap. The device panel
/// updates ONLY when the SELECTED endpoint IS that same device, matched by
/// the SAME shared identity predicate (`neuron::audio::endpoint_matches_product`) `bridge_mic_mute`
/// resolves the OS endpoint with — one predicate on both sides, so the OS write and the UI mirror can
/// never disagree about which device an event belongs to (the predicate also refuses an empty
/// product, so a nameless event can never claim the selected row). Without the match, a tap on mic A
/// would flip mic B's panel + row detail when B is the selected hardware mic — a wrong-device UI
/// readout. This push IS how the panel learns of an out-of-band tap (there is no poll any more — see
/// the deleted `refresh_selected_audio_mute`). The global default-mic mute baseline stays owned
/// by the dispatch loop's Core-Audio mic-tap (device-correct for the default mic), so it isn't
/// force-set here from an arbitrary source.
pub fn notify_hardware_mute(product: &str, muted: bool) {
    // THE PILL: ungated on SELECTION (it used to require `selected_device_kind() == "mic"`, which is
    // ~never true at launch — a mouse/kbd auto-selects first — silently dropping hidwatch's own
    // launch-time correction; that was the bug). But still gated on device IDENTITY, which is a
    // DIFFERENT question: the pill speaks for the DEFAULT capture endpoint, so a hardware-mute push
    // from a SECONDARY mic must not publish its state as the default's (nor seed the tap baseline
    // with unrelated state). Selection must never decide truth; identity must.
    if neuron::audio::default_capture_matches_product(product) {
        publish_mic_state(muted);
    }
    let Some(weak) = UI.get() else { return };
    let product = product.to_string();
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(app) = weak.upgrade() else { return };
        let st = app.global::<State>();
        if st.get_selected_device_kind() != "mic" || !st.get_device_mute_hardware() {
            return;
        }
        // only the SELECTED endpoint that actually pushed this event.
        if selected_audio_name(&st)
            .is_some_and(|n| neuron::audio::endpoint_matches_product(&n, &product))
        {
            st.set_device_muted(muted);
            patch_selected_audio_detail(&st);
        }
    });
}

/// The dispatch mic-tap detector's edge baseline — SHARED (not a per-worker private field) so
/// EVERY [`publish_mic_state`] call, whatever thread it comes from, immediately becomes what
/// dispatch's next sample compares against. Without this, a correction that reaches the UI by a
/// path dispatch doesn't see (the launch reconcile unit's own read, a manual "refresh mic") could
/// still be misread, on dispatch's own NEXT poll, as a fresh external edge purely because
/// dispatch's own previous sample predates the correction — independent of the echo latch
/// (`neuron::mic_state`'s `note_self_mute_write`/`take_self_mute_write`), which instead
/// distinguishes a genuine echo of neuron's OWN OS-mute write from a real external one.
static MIC_TAP_BASELINE: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);

/// The dispatch mic-tap detector's current baseline (see [`MIC_TAP_BASELINE`]'s doc).
pub(crate) fn mic_tap_baseline() -> Option<bool> {
    *MIC_TAP_BASELINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// THE single authoritative recorder of the default mic's mute — every mic-state source (the launch
/// `mic_mute` reconcile unit, `hidwatch`'s hardware-mute bridge via [`notify_hardware_mute`], the
/// dispatch mic-tap poll, and a manual "refresh mic") funnels through here. No selection gate, no
/// delta gate — it always records the CURRENT truth.
///
/// Seeds [`MIC_TAP_BASELINE`] so THIS publish can never later read, on dispatch's own next
/// sample, as a phantom edge it must react to.
pub fn publish_mic_state(muted: bool) {
    // Idempotent: if the baseline already holds this exact value there is nothing to do — skip the
    // flight trace, so the dispatch poll (which calls this every ~50ms) can't spam the flight ring
    // with no-op republishes. Only a genuine change (or the first seed, when the baseline is still
    // None) falls through.
    {
        let mut base = MIC_TAP_BASELINE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *base == Some(muted) {
            return;
        }
        *base = Some(muted);
    }
    crate::flight::trace("reconcile", "mic published", u64::from(muted));
}

/// Register every reconcile unit this app owns + start the worker. Called once from `main`, after
/// every subsystem a unit's `Readiness` depends on has at least been ASKED to start (`hidwatch::
/// start`, `beacon::start`) — the units themselves are gated on their own `Readiness`/timeout, so
/// the exact call order relative to THIS function doesn't matter; it just needs to run before the
/// one `reconcile::request(Scope::All)` main fires at the end of startup.
pub fn reconcile_setup() {
    use crate::reconcile::{Readiness, ReconcileUnit, Truth};
    crate::reconcile::register(ReconcileUnit::new("mic_mute", &[Readiness::MicBridge], || {
        // RESOLVE: the default capture endpoint's real OS mute — the exact read `mic::refresh`
        // and `beacon::audio_cache` already use. No mic resolves (or no volume handle opens) →
        // `Truth::Unknown` — a bool pill has no "unknown" state to show, and the panel's own
        // "(no capture device)" readout already owns that story, so PUBLISH below simply skips.
        let truth: Truth<bool> = neuron::audio::resolve_capture(None)
            .and_then(|ep| neuron::audio::VolumeCtl::open(&ep.id))
            .map_or(Truth::Unknown, |ctl| Truth::Read(ctl.get_mute()));
        // RECORD: the one authoritative writer — never invents a value for `Unknown`.
        if let Truth::Read(m) = truth {
            publish_mic_state(m);
        }
    }));
    // CHUNK C — gaming-mode suppression policy is otherwise DEAD after every reboot: nothing else
    // re-applies the active profile's `GamingMode` at launch, so a gaming profile's Alt+Tab/Win/
    // Alt+F4 suppression silently does nothing until the user happens to re-apply a profile by hand.
    // Pure config -> process-local hook policy, no device I/O, so it needs no `Readiness` at all.
    crate::reconcile::register(ReconcileUnit::new("gaming_hook_policy", &[], || {
        // RESOLVE + RECORD in one call: `set_gaming_policy` is the SAME public entry point
        // `on_apply_gaming_mode`/`on_apply_profile` use (glue.rs), so this can never grow a second,
        // divergent hook-reconcile mechanism.
        crate::dispatch::set_gaming_policy(gaming_policy_for_active_profile());
    }));
    // CHUNK D — the HyperScroll active-stage editor showed a hardcoded "tactile/free" literal
    // forever (ui/state.slint): nothing persists a chosen scroll-stage/table anywhere (no Profile
    // field, no Prefs field, and the device's 0x15/0x80 getter reads only the ACTIVE stage, not the
    // mode table this editor edits), so
    // there is no honest value to assert. `Truth::Unknown` is the truthful answer; deps `&[]` because
    // no readiness would ever change that answer.
    crate::reconcile::register(ReconcileUnit::new("scroll_stage", &[], || {
        publish_scroll_stage(scroll_stage_truth());
    }));
    crate::reconcile::start();
}

/// CHUNK C's RESOLVE step, factored out so a test can drive it without the UI: the ACTIVE profile's
/// `GamingMode`, via the SAME derivation `Profile::apply`'s `ApplyReport.gaming_mode` uses
/// (`Profile::gaming_mode`) — never a second copy of the flag->policy mapping. No active profile this
/// process lifetime (`neuron::profile::active()` is `""`) or a name that no longer resolves to a
/// profile file both collapse to `GamingMode::default()` — the honest "no gaming profile" answer
/// (suppress nothing), not a skip.
pub(crate) fn gaming_policy_for_active_profile() -> neuron::writes::GamingMode {
    let name = neuron::profile::active();
    if name.is_empty() {
        return neuron::writes::GamingMode::default();
    }
    neuron::profile::Profile::load(&name)
        .map(|p| p.gaming_mode())
        .unwrap_or_default()
}

/// CHUNK D's RESOLVE step. See [`reconcile_setup`]'s doc: investigated every persistence surface
/// (Profile fields, Prefs, the device) and found no source that would make anything BUT
/// `Truth::Unknown` honest here. Kept as its own function (rather than inlined) so the "no fake
/// literal" contract stays independently testable.
fn scroll_stage_truth() -> crate::reconcile::Truth<String> {
    crate::reconcile::Truth::Unknown
}

/// CHUNK D's RECORD step: publish `truth` to the `HyperScroll` editor field the UI reads
/// (`State.scroll-stages`), replacing the old hardcoded `"tactile/free"` Slint default. `Unknown`
/// renders the same dash convention as `sniper-button`'s "unset" state, un-appliable (`valid` off,
/// so the apply key stays disabled until the user supplies a real value) but NOT `error` — unread
/// is blameless, never a red complaint. No fabricated "N modes ready" for a table nobody ever set.
fn publish_scroll_stage(truth: crate::reconcile::Truth<String>) {
    let Some(weak) = UI.get() else { return };
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            let st = app.global::<State>();
            match truth {
                crate::reconcile::Truth::Read(v) | crate::reconcile::Truth::Asserted(v) => {
                    st.set_scroll_stages(v.into());
                    sync_scroll_stage_editor(&st);
                }
                crate::reconcile::Truth::Unknown => {
                    st.set_scroll_stages(SCROLL_STAGE_UNKNOWN.into());
                    st.set_scroll_stages_valid(false);
                    st.set_scroll_stages_error(false); // unread is not a user error
                    st.set_scroll_stages_note(SCROLL_STAGE_UNKNOWN_NOTE.into());
                }
            }
        }
    });
}

const DPI_MIN: u16 = 100;
const DPI_MAX: u16 = 30_000;
const DPI_STAGE_CAPACITY: usize = 5;
const IDLE_MIN_SECS: u32 = 0;
const IDLE_MAX_SECS: u32 = u16::MAX as u32;

/// Shared GUI state: the runtime plus the parsed-but-unapplied import (held between Parse/Apply).
pub struct Shared {
    pub rt: AppRuntime,
    pub pending_import: Option<Imported>,
    /// The lighting COMPOSITOR stack — the Rust-side source of truth (regions live here). Each layer is
    /// a PATTERN (shape) × SPECTRUM (colour). The unified page + the spectrum editor are projections of
    /// this. `layers_rev` bumps on any change so the live preview rebuilds its cached `Compositor`
    /// (stateful patterns like fire keep their state across ticks otherwise).
    pub light_layers: Vec<neuron::pattern::LayerDef>,
    light_scene_set: bool,
    light_transition: neuron::pattern::TransitionHint,
    projected_scene: Vec<neuron::pattern::LayerDef>,
    lighting_id_highwater: u64,
    pub selected_layer: usize,
    /// Which FRAME of the selected layer's spectrum the editor is shaping (the timeline scrubber). 0
    /// for the common single-frame (non-sequenced) case; clamped to the active spectrum's length.
    pub active_frame: usize,
    pub layers_rev: u64,
    /// The macro constructor's whole working document. The typed tree owns the entry body while the
    /// preserved prefix/suffix carry imports, options, helpers and compiler metadata through canvas edits.
    pub macro_doc: MacroDocument,
}

pub type SharedRt = Rc<RefCell<Shared>>;

thread_local! {
    /// The UI-thread-local handle to the shared runtime. Lets a worker thread's result, posted
    /// back via `slint::invoke_from_event_loop` (whose closure must be `Send`), reach the !Send
    /// `Rc<RefCell<Shared>>` without capturing it — it's fetched here on the UI thread instead.
    static UI_SHARED: RefCell<Option<SharedRt>> = const { RefCell::new(None) };

    /// The last HID control captured by press-to-bind, held between the capture callback and the
    /// "Add binding" commit (UI-thread-local, like the shared runtime).
    static CAPTURED_CONTROL: RefCell<Option<crate::capture::CapturedControl>> = const { RefCell::new(None) };
}

/// Stand in for a press-to-bind capture.
#[cfg(test)]
pub(crate) fn set_captured_control(c: crate::capture::CapturedControl) {
    CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = Some(c));
}

/// Read the currently-selected action (palette id + parameter) from the State action picker.
fn current_action(st: &State) -> (String, String) {
    let idx = st.get_action_choice().max(0) as usize;
    let id = st
        .get_action_choices()
        .row_data(idx).map_or_else(|| "noop".into(), |c| c.id.to_string());
    (id, st.get_action_param().to_string())
}

/// Derive the LAUNCH mode (0 Manual · 1 Boot-to-tray · 2 Boot-with-window) from the two real truths:
/// the registry autostart entry + the start-minimized pref. The selector reads this, never a stored int.
fn launch_mode_now() -> i32 {
    if !crate::autostart::is_enabled() {
        0
    } else if crate::prefs::start_minimized() {
        1
    } else {
        2
    }
}

/// Populate the Action palette model from the editor's single source of truth, interleaving a
/// HEADER row whenever the group changes — the picker renders structure, not a flat dump. Headers
/// carry their entry count (the header's "· N" and the rail's hover label); entries carry their
/// group (the rail filters by it and lights the group the list is in) and their six-word blurb (the
/// row's second scanning line).
fn init_action_palette(app: &AppWindow) {
    let mut rows: Vec<crate::ui::ActionChoice> = Vec::new();
    let mut last_group = "";
    for (id, label, hint, group, required, tier) in crate::editor::ACTION_PALETTE {
        if *group != last_group && !group.is_empty() {
            let count = crate::editor::ACTION_PALETTE
                .iter()
                .filter(|(_, _, _, g, _, _)| g == group)
                .count();
            rows.push(crate::ui::ActionChoice {
                id: "".into(),
                label: (*group).into(),
                param_hint: "".into(),
                group: (*group).into(),
                blurb: "".into(),
                header: true,
                required: false,
                tier: 0,
                count: count as i32,
            });
            last_group = group;
        }
        rows.push(crate::ui::ActionChoice {
            id: (*id).into(),
            label: (*label).into(),
            param_hint: (*hint).into(),
            group: (*group).into(),
            blurb: crate::editor::action_blurb(id).into(),
            header: false,
            required: *required,
            tier: i32::from(*tier),
            count: 0,
        });
    }
    let st = app.global::<State>();
    st.set_action_choices(ModelRc::new(VecModel::from(rows)));
    // the default selection must be a real choice, never a header row.
    if st
        .get_action_choices()
        .row_data(st.get_action_choice().max(0) as usize)
        .is_none_or(|c| c.header)
    {
        st.set_action_choice(1); // the first entry under the first header
    }
}

/// Preset the shared `ActionPicker` to reflect an existing action — the edit-shows-current contract.
/// An unbound target presets to "nothing (unbind)" with a CLEARED param, so the previous editor's
/// leftovers can never be committed by accident.
fn preset_picker(st: &State, action: &neuron::action::Action) {
    let (id, param) = crate::editor::action_to_palette(action);
    let idx = st
        .get_action_choices()
        .iter()
        .position(|c| !c.header && c.id == id)
        .unwrap_or(1);
    st.set_action_choice(idx as i32);
    st.set_action_param(param.into());
    refresh_action_editor(st);
}

fn refresh_action_editor(state: &State) {
    refresh_clipboard_macro_choices(state);
    refresh_param_suggestions(state);
    state.set_lighting_edit_operation(0);
    state.set_lighting_edit_index("0".into());
    state.set_lighting_edit_destination("0".into());
    state.set_lighting_edit_preset(0);
    state.set_lighting_edit_stack(0);
    if let neuron::action::Action::LightingLayer { edit } = neuron::authoring::build_action(
        &current_action(state).0, &state.get_action_param(),
    ) {
        use neuron::action::LightingLayerOp;
        let (operation, index, destination, preset) = match edit {
            LightingLayerOp::Toggle { index } => (0, index, 0, None),
            LightingLayerOp::Enable { index } => (1, index, 0, None),
            LightingLayerOp::Disable { index } => (2, index, 0, None),
            LightingLayerOp::Push { preset: Some(preset), layer: None } => (3, 0, 0, Some(preset)),
            LightingLayerOp::Pop => (4, 0, 0, None),
            LightingLayerOp::Replace { index, preset: Some(preset), layer: None } => (5, index, 0, Some(preset)),
            LightingLayerOp::Move { from, to } => (6, from, to, None),
            _ => (7, 0, 0, None),
        };
        state.set_lighting_edit_operation(operation);
        state.set_lighting_edit_index(index.to_string().into());
        state.set_lighting_edit_destination(destination.to_string().into());
        if let Some(row) = state.get_lighting_layer_choices().iter().position(|choice| choice.index_text == index.to_string()) {
            state.set_lighting_edit_stack(row as i32);
        }
        if let Some(preset) = preset {
            if let Some(index) = state.get_lighting_preset_choices().iter().position(|choice| choice.slug == preset) {
                state.set_lighting_edit_preset(index as i32);
            } else {
                state.set_lighting_edit_operation(7);
            }
        }
    }
    state.set_clipboard_editing_index(-1);
    state.set_clipboard_pattern_input("".into());
    state.set_clipboard_replacement_input("${id}".into());
    state.set_clipboard_raw_mode(false);
    state.set_clipboard_variables(ModelRc::new(VecModel::<ClipboardVariable>::default()));
    state.set_clipboard_pattern("".into());
    state.set_clipboard_preview("".into());
    state.set_clipboard_preview_status("sample a pattern".into());
    let ops = if current_action(state).0 == "clipboard-transform" {
        parse_transform_ops(&state.get_action_param()).unwrap_or_default()
    } else { Vec::new() };
    refresh_clipboard_operations(state, &ops);
}

fn refresh_clipboard_macro_choices(state: &State) {
    let names = neuron::macros::macro_host::list_macros();
    let index = state.get_clipboard_macro_index().clamp(0, names.len().saturating_sub(1) as i32);
    state.set_clipboard_macro_index(index);
    state.set_clipboard_macros(ModelRc::new(VecModel::from(names.into_iter().map(Into::into).collect::<Vec<_>>())));
}

/// SUGGESTION CHIPS for the param field — live, clickable fills, by what the chosen action
/// actually accepts: glance → the windows open right now (specific titles, then broad exe
/// stems); profile → the saved profiles; macro → the registered macros. No typing blind.
fn refresh_param_suggestions(st: &State) {
    let (id, _) = current_action(st);
    let v: Vec<slint::SharedString> = match id.as_str() {
        // the windows open right now (summon brings, glance peeks) — specific then broad
        "glance" | "summon" => crate::glance::suggestions()
            .into_iter()
            .map(Into::into)
            .collect(),
        "profile" => neuron::profile::list()
            .into_iter()
            .map(Into::into)
            .collect(),
        "macro" => neuron::macros::macro_host::list_macros()
            .into_iter()
            .map(Into::into)
            .collect(),
        // the enum options ARE the chips — the picker doubles as an enum picker
        "banish" => ["focused", "hover", "behind"]
            .iter()
            .map(|s| (*s).into())
            .collect(),
        "pin" => ["focused", "hover"].iter().map(|s| (*s).into()).collect(),
        "kill" => ["focused", "hover"].iter().map(|s| (*s).into()).collect(),
        // tether takes just an optional stone name (one intuitive mode) — no fixed chips
        "ghost-paste" => ["instant", "borderline", "fast", "normal"]
            .iter()
            .map(|s| (*s).into())
            .collect(),
        "momentary-mic" => ["flip", "talk", "mute"]
            .iter()
            .map(|s| (*s).into())
            .collect(),
        "dial" => ["volume", "mic", "scroll-hover", "scroll-anchored"].iter().map(|s| (*s).into()).collect(),
        // the connected output devices — click to build the cycle set
        "output-flip" => neuron::audio::endpoints(neuron::audio::Flow::Render)
            .into_iter()
            .map(|e| e.name.into())
            .collect(),
        _ => Vec::new(),
    };
    st.set_param_suggestions(ModelRc::new(VecModel::from(v)));
}

/// Run `f` with the UI-thread-local shared runtime (no-op if not installed).
fn with_shared(f: impl FnOnce(&SharedRt)) {
    UI_SHARED.with(|s| {
        if let Some(sh) = s.borrow().as_ref() {
            f(sh);
        }
    });
}

/// Parse the current light-color hex into an `Rgb`. Falls back to the LAST-GOOD brush colour
/// (which `on_color_changed` maintains) — NEVER a hardcoded accent the user didn't choose.
fn brush(app: &AppWindow) -> Rgb {
    let st = app.global::<State>();
    if let Some(c) = Rgb::parse(&st.get_light_color()) { c } else {
        let b = st.get_brush_color();
        Rgb::new(b.red(), b.green(), b.blue())
    }
}

fn rgb_to_color(c: Rgb) -> slint::Color {
    slint::Color::from_rgb_u8(c.r, c.g, c.b)
}

/// Parse a user accent hex (bare or '#'-prefixed RRGGBB) to a Slint colour, falling back to the
/// stock phosphor so a junk value never leaves the UI un-tinted. Shared by the UI + weave accents.
fn accent_color(hex: &str) -> slint::Color {
    let clean = crate::prefs::normalize_hex(hex);
    rgb_to_color(Rgb::parse(&clean).unwrap_or(Rgb::new(0x4A, 0xF2, 0xB0)))
}

fn rel_lum(r: u8, g: u8, b: u8) -> f64 {
    let lin = |c: u8| {
        let s = f64::from(c) / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

fn sync_ui_accent_contrast(st: &State, hex: &str) {
    let clean = crate::prefs::normalize_hex(hex);
    let c = Rgb::parse(&clean).unwrap_or(Rgb::new(0x4A, 0xF2, 0xB0));
    let l1 = rel_lum(c.r, c.g, c.b);
    let l2 = rel_lum(4, 5, 6); // Theme.bg = #040506
    let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
    let ratio = ((hi + 0.05) / (lo + 0.05)) as f32;
    let rounded = (ratio * 10.0).round() / 10.0;
    st.set_ui_accent_contrast(rounded);
    st.set_ui_accent_contrast_low(rounded < 4.5);
}

/// Drive the live Directed-Intent material from the saved weave accent. Colour isn't pigment in that
/// material — the accent is the hue its spectral fire centres on (+ the rim tint) — so this sets the
/// material's accent, NOT a flat swatch. The stock phosphor (`4af2b0`) means "use the themed
/// material" (clear the override, so an `ichor.toml` accent still wins); any other colour overrides.
fn apply_weave_accent(hex: &str) {
    let clean = crate::prefs::normalize_hex(hex);
    if clean == "4af2b0" {
        crate::weave::clear_weave_accent();
    } else if let Ok(rgb) = u32::from_str_radix(&clean, 16) {
        crate::weave::set_weave_accent(rgb);
    }
}

/// The saved weave accent as a packed 0xRRGGBB (the gallery tints its previews with it).
fn weave_accent_u32() -> u32 {
    u32::from_str_radix(&crate::prefs::weave_accent(), 16).unwrap_or(0x4A_F2B0)
}

/// One gallery frame's INPUTS, resolved on the UI thread: each surface's
/// render-ready material — the LIVE material for the picked surface (so knob
/// edits show the instant they land) and the accent-tinted preset for the
/// rest. `Material` is `Copy`; the render worker receives values, never a
/// reference into UI state.
fn material_snapshot() -> Vec<crate::weave::Material> {
    use crate::weave::Surface;
    let accent = weave_accent_u32();
    let acc = (
        ((accent >> 16) & 0xFF) as f32 / 255.0,
        ((accent >> 8) & 0xFF) as f32 / 255.0,
        (accent & 0xFF) as f32 / 255.0,
    );
    let live = crate::weave::live_material();
    Surface::ALL
        .into_iter()
        .map(|s| if s == live.surface { live } else { crate::weave::preset(s).with_accent(acc) })
        .collect()
}

/// Render every gallery swatch — the HEAVY half, thread-agnostic (per-tick it
/// runs on the gallery worker; the sync init/accent path calls it inline).
fn render_material_bufs(
    mats: &[crate::weave::Material],
    t: f32,
) -> Vec<SharedPixelBuffer<Rgba8Pixel>> {
    // HALF-TIME for the gallery: the swatches ran the shaders on the raw cast clock and read as
    // agitated at tile size (the cast overlay keeps its own true 60fps clock — this only slows the
    // previews). Half speed also halves the per-tick motion, so the ~16fps gallery reads smoother.
    let t = t * 0.5;
    // HQ: render ABOVE the display size (tiles ~168px) so the swatch downsamples crisp, not blurry.
    let (w, h) = (220usize, 132usize); // 5:3 aspect
    crate::weave::material_previews_with(
        mats,
        w,
        h,
        t,
        || SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32),
        SharedPixelBuffer::make_mut_bytes,
    )
}

/// Upload rendered swatches into the gallery rows IN PLACE (UI thread). Row
/// writes (not model swaps) keep the cards — `TouchAreas`, hover — alive.
///
/// A/B CROSSFADE: each card carries two swatch slots. A fresh frame lands in
/// whichever slot is HIDDEN, then `material-show-alt` flips once for the
/// batch and the tiles GPU-fade to it over exactly one tick period — the
/// worker's ~10fps render reads as continuous display-rate motion. A rebuilt
/// model (first paint, card-count change) seeds BOTH slots with the same
/// frame so there's never a fade-from-nothing pop.
fn upload_material_cards(app: &AppWindow, bufs: Vec<SharedPixelBuffer<Rgba8Pixel>>) {
    use crate::weave::Surface;
    let state = app.global::<State>();
    let existing = state.get_material_cards();
    let n = bufs.len();
    match existing.as_any().downcast_ref::<VecModel<MaterialCard>>() {
        Some(vm) if vm.row_count() == n => {
            let showing_alt = state.get_material_show_alt();
            let same_pixels = |image: &Image, buf: &SharedPixelBuffer<Rgba8Pixel>| {
                image.to_rgba8().is_some_and(|current| {
                    current.width() == buf.width()
                        && current.height() == buf.height()
                        && current.as_bytes() == buf.as_bytes()
                })
            };
            // A static frame needs neither texture uploads nor another crossfade.
            let changed = bufs.iter().enumerate().any(|(i, buf)| {
                vm.row_data(i).is_none_or(|row| {
                    let shown = if showing_alt { &row.swatch_alt } else { &row.swatch };
                    !same_pixels(shown, buf)
                })
            });
            if !changed {
                return;
            }
            for (i, buf) in bufs.into_iter().enumerate() {
                if let Some(mut row) = vm.row_data(i) {
                    // write the slot the user is NOT looking at
                    if showing_alt {
                        if !same_pixels(&row.swatch, &buf) {
                            row.swatch = Image::from_rgba8(buf);
                            vm.set_row_data(i, row);
                        }
                    } else if !same_pixels(&row.swatch_alt, &buf) {
                        row.swatch_alt = Image::from_rgba8(buf);
                        vm.set_row_data(i, row);
                    }
                }
            }
            // one flip for the whole batch → every tile fades in step
            state.set_material_show_alt(!showing_alt);
        }
        _ => {
            let cards: Vec<MaterialCard> = Surface::ALL
                .into_iter()
                .zip(bufs)
                .map(|(s, buf)| {
                    let img = Image::from_rgba8(buf);
                    MaterialCard {
                        name: s.name().into(),
                        slug: s.slug().into(),
                        blurb: s.blurb().into(),
                        swatch: img.clone(),
                        swatch_alt: img,
                    }
                })
                .collect();
            state.set_material_cards(ModelRc::new(VecModel::from(cards)));
        }
    }
}

/// Synchronous gallery render — the two rare paths that want the swatches NOW
/// (startup seeding, an accent pick's instant retint). The per-tick animation
/// goes through [`schedule_material_cards`] instead.
fn render_material_cards(app: &AppWindow, t: f32) {
    upload_material_cards(app, render_material_bufs(&material_snapshot(), t));
}

/// The per-tick gallery path: snapshot the materials on the UI thread, render
/// OFF it. Six full-fidelity per-pixel shader tiles per tick was the SYSTEM
/// page's jank — the UI thread now pays only the row upload (a texture swap),
/// and the one worker self-throttles: the channel holds ONE job, so if a
/// render is still in flight the tick is simply dropped (no queue, no drift —
/// the next tick carries a fresher `t` anyway).
fn schedule_material_cards(app: &AppWindow) {
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::OnceLock;
    static TX: OnceLock<SyncSender<(Vec<crate::weave::Material>, f32)>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let weak = app.as_weak();
        let (tx, rx) = sync_channel::<(Vec<crate::weave::Material>, f32)>(1);
        // fire-and-forget: no latch, nothing waits on a result — a spawn refusal just means the
        // gallery never renders (the channel send below silently no-ops forever), same visible
        // effect as any other worker starvation.
        crate::worker::spawn_detached("neuron-weave-gallery", move || {
            while let Ok((mats, t)) = rx.recv() {
                let bufs = render_material_bufs(&mats, t);
                let _ = weak.upgrade_in_event_loop(move |app| {
                    upload_material_cards(&app, bufs);
                });
            }
        });
        tx
    });
    let _ = tx.try_send((material_snapshot(), crate::weave::seconds()));
}

/// The WHAT-EARNS-A-PING card copy — (icon, label, blurb) per confirmation kind. With
/// [`ping_rank`], the ONLY hand-authored parts of the notifications grid, and both are EXHAUSTIVE
/// matches over `confirm::Kind`: adding a kind without a card is a compile error, never a silently
/// missing tile. The icon usually equals the kind's slug; beacon wears its own glyph over the
/// "macro" gate.
fn ping_copy(k: neuron::confirm::Kind) -> (&'static str, &'static str, &'static str) {
    use neuron::confirm::Kind;
    match k {
        Kind::Dpi => ("dpi", "dpi", "pointer DPI"),
        Kind::Sniper => ("sniper", "sniper", "hold-to-precision"),
        Kind::Scroll => ("scroll", "sensitivity", "scroll modes"),
        Kind::Polling => ("polling", "polling", "report rate"),
        Kind::Brightness => ("brightness", "brightness", "LED level"),
        Kind::Battery => ("battery", "battery", "charge"),
        Kind::SidePlate => ("side_plate", "side plate", "swap detect"),
        Kind::Profile => ("profile", "profile", "active"),
        Kind::Layer => ("layer", "layer", "HyperShift"),
        Kind::Macro => ("beacon", "beacon", "macro notify"),
        Kind::Game => ("game", "game", "scene alerts"),
        Kind::Update => ("update", "update", "new release"),
    }
}

/// The ping grid's DOMAIN + order-within-domain — (domain 0..3, rank). Domains render as captioned
/// full-width rows (POINTER · HARDWARE · SESSION), each row exactly its domain's members stretched
/// to the width — so the layout structurally CANNOT grow a dangling odd card: a new kind joins its
/// domain's row and that row just gets denser. Exhaustive: a new kind MUST pick its slot here or
/// the build fails.
fn ping_slot(k: neuron::confirm::Kind) -> (u8, u8) {
    use neuron::confirm::Kind;
    match k {
        // domain 0 — POINTER (aim & report)
        Kind::Dpi => (0, 0),
        Kind::Sniper => (0, 1),
        Kind::Scroll => (0, 2),
        Kind::Polling => (0, 3),
        // domain 1 — HARDWARE (the physical device)
        Kind::Brightness => (1, 0),
        Kind::Battery => (1, 1),
        Kind::SidePlate => (1, 2),
        // domain 2 — SESSION (software state)
        Kind::Profile => (2, 0),
        Kind::Layer => (2, 1),
        Kind::Macro => (2, 2),
        Kind::Game => (2, 3),
        Kind::Update => (2, 4),
    }
}

/// (Re)build the WHAT-EARNS-A-PING models from `Kind::ALL` + the live pref gates, one model per
/// domain row. Rows update IN PLACE once a model exists (hover survives a toggle); a model is only
/// rebuilt when its kind count changes (a new build with a new kind).
fn refresh_ping_kinds(app: &AppWindow) {
    let prefs = crate::prefs::Prefs::load_cached();
    let mut kinds = neuron::confirm::Kind::ALL;
    kinds.sort_by_key(|k| ping_slot(*k));
    let mut domains: [Vec<PingKind>; 3] = Default::default();
    for k in kinds {
        let (icon, label, desc) = ping_copy(k);
        let (domain, _) = ping_slot(k);
        domains[(domain as usize).min(domains.len() - 1)].push(PingKind {
            slug: k.slug().into(),
            icon: icon.into(),
            label: label.into(),
            desc: desc.into(),
            on: prefs.notif_kind_on(k),
        });
    }
    let state = app.global::<State>();
    let upload = |existing: slint::ModelRc<PingKind>, rows: Vec<PingKind>| -> Option<slint::ModelRc<PingKind>> {
        match existing.as_any().downcast_ref::<VecModel<PingKind>>() {
            Some(vm) if vm.row_count() == rows.len() => {
                for (i, row) in rows.into_iter().enumerate() {
                    vm.set_row_data(i, row);
                }
                None // updated in place
            }
            _ => Some(ModelRc::new(VecModel::from(rows))),
        }
    };
    let [pointer, hardware, session] = domains;
    if let Some(m) = upload(state.get_ping_pointer(), pointer) {
        state.set_ping_pointer(m);
    }
    if let Some(m) = upload(state.get_ping_hardware(), hardware) {
        state.set_ping_hardware(m);
    }
    if let Some(m) = upload(state.get_ping_session(), session) {
        state.set_ping_session(m);
    }
}

/// Push the live material's surfaced KNOBS into the UI (a slider per knob). Re-read after a surface
/// switch (the knob set changes) and after each edit (to reflect the clamped value).
fn refresh_weave_knobs(app: &AppWindow) {
    let rows: Vec<KnobRow> = crate::weave::weave_knobs()
        .into_iter()
        .map(|(label, value, min, max)| KnobRow {
            label: label.into(),
            value,
            min,
            max,
        })
        .collect();
    app.global::<State>()
        .set_weave_knobs(ModelRc::new(VecModel::from(rows)));
}

/// First line of a multi-line error (a Python traceback's last line carries the message, but the
/// first is the most compact for a one-line status). Trimmed.
fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).trim().to_string()
}

/// A node's KIND tag — the stable string the flat model + the edit-ops key on (matches `MacroBlock`'s
/// `kind` field). One mapping so the canvas, the add-defaults, and the flatten never drift.
fn macro_kind(node: &MacroNode) -> &'static str {
    match node {
        MacroNode::Type { .. } => "type",
        MacroNode::Press { .. } => "press",
        MacroNode::KeyPress { .. } => "key_press",
        MacroNode::Click { .. } => "click",
        MacroNode::Scroll { .. } => "scroll",
        MacroNode::MoveTo { .. } => "move_to",
        MacroNode::Copy { .. } => "copy",
        MacroNode::Paste => "paste",
        MacroNode::Open { .. } => "open",
        MacroNode::Focus { .. } => "focus",
        MacroNode::Wait { .. } => "wait",
        MacroNode::Notify { .. } => "notify",
        MacroNode::Ask { .. } => "ask",
        MacroNode::If { .. } => "if",
        MacroNode::RepeatN { .. } => "repeat_n",
        MacroNode::RepeatWhile { .. } => "repeat_while",
        MacroNode::ForEach { .. } => "for_each",
        MacroNode::SetVar { .. } => "set_var",
        MacroNode::Stop => "stop",
        MacroNode::Try { .. } => "try",
        MacroNode::Raw { .. } => "raw",
    }
}

/// The PLAIN-LANGUAGE verb shown on a step card — the macro reads like a sentence ("type ⟨hi⟩",
/// "press ⟨ctrl+c⟩", "open ⟨notepad⟩"). Kept beside `macro_kind` so the two stay in lockstep.
fn macro_verb(kind: &str) -> &'static str {
    match kind {
        "type" => "type",
        "press" => "press",
        "key_press" => "key",
        "click" => "click",
        "scroll" => "scroll",
        "move_to" => "move",
        "copy" => "copy",
        "paste" => "paste",
        "open" => "open",
        "focus" => "focus",
        "wait" => "wait",
        "notify" => "notify",
        "ask" => "ask",
        "if" => "if",
        "repeat_n" => "repeat",
        "repeat_while" => "while",
        "for_each" => "for each",
        "set_var" => "set",
        "stop" => "stop",
        "try" => "try",
        "raw" => "code",
        _ => "",
    }
}

/// The editable PARAM string a step shows in its inline field — the human bit, rendered through
/// [`value_to_source`] so a Value param shows as the Python expression the user edits (`"hi"`,
/// `ctx.selection.upper()`, `"got " + ctx.app`). Non-Value params (key chords, button, var names)
/// show their plain form. Parameter-less nodes (paste/stop) show nothing.
fn macro_value(node: &MacroNode) -> String {
    match node {
        MacroNode::Type { text, .. }
        | MacroNode::Copy { text }
        | MacroNode::Notify { text } => value_to_source(text),
        MacroNode::Scroll { amount } => value_to_source(amount),
        MacroNode::Wait { ms } => value_to_source(ms),
        MacroNode::Focus { window } => value_to_source(window),
        MacroNode::Open { command, .. } => value_to_source(command),
        MacroNode::MoveTo { x, y } => format!("{}, {}", value_to_source(x), value_to_source(y)),
        MacroNode::Press { keys } => keys.join("+"),
        MacroNode::KeyPress { name } => name.clone(),
        MacroNode::Click { button } => button.clone(),
        MacroNode::Paste | MacroNode::Stop | MacroNode::Try { .. } => String::new(),
        MacroNode::Ask { question, .. } => value_to_source(question),
        MacroNode::If { cond, .. } | MacroNode::RepeatWhile { cond, .. } => value_to_source(cond),
        MacroNode::RepeatN { count, .. } => value_to_source(count),
        MacroNode::ForEach { var, source, .. } => {
            format!("{var} in {}", value_to_source(source))
        }
        MacroNode::SetVar { name, value } => format!("{name} = {}", value_to_source(value)),
        MacroNode::Raw { code } => code.clone(),
    }
}

/// FLATTEN the working tree into the flat `MacroBlock` model the constructor canvas renders (Slint
/// can't draw a recursive tree). Emits, in order: each step row (carrying its PATH back into the
/// tree); for an `Ask` → the ask step, then a YES lane row, its children (depth+1) recursed, a YES
/// add-row, then a NO lane row, its children, a NO add-row; and after the whole root body, a final
/// root add-row. So every body/branch ends with its own +add insert-point. `prefix` is the path of
/// the body being flattened ("" at root, "1.yes" inside an ask arm); `depth` drives the indent. Pure
/// + instant (no I/O) — it runs synchronously after every edit so the canvas updates immediately.
fn flatten_macro(nodes: &[MacroNode], depth: i32, prefix: &str, out: &mut Vec<MacroBlock>) {
    emit_body(nodes, depth, prefix, out);
    // the TOP-LEVEL body ends with its own +add insert-point (path = the root context). A branch
    // sub-body's add-point is emitted by `emit_body` right after its arm, so only the root adds here.
    out.push(add_row(prefix, depth));
}

/// One +add insert-point row for the body at `ctx` (the path to append into).
fn add_row(ctx: &str, depth: i32) -> MacroBlock {
    MacroBlock {
        row: "add".into(),
        path: ctx.into(),
        depth,
        kind: "".into(),
        verb: "".into(),
        value: "".into(),
        first: false,
        last: false,
    }
}

/// The LANES a flow node exposes on the canvas: `(lane_label, arm_segment, body)`. The `arm_segment`
/// is the path token that descends into that body (`yes`/`no`, `then`/`else`, `body`, `error`) — it
/// MUST match what [`parent_body_and_index`] / [`body_at_context`] descend through. A non-flow node
/// returns an empty list (a plain step, no lanes). Generalizing the per-node lane set here is what
/// lets `emit_body` flatten every flow kind through one loop.
fn node_lanes(node: &MacroNode) -> Vec<(&'static str, &'static str, &[MacroNode])> {
    match node {
        MacroNode::Ask { yes, no, .. } => vec![("yes", "yes", yes), ("no", "no", no)],
        MacroNode::If { then_, else_, .. } => {
            vec![("then", "then", then_), ("else", "else", else_)]
        }
        MacroNode::RepeatN { body, .. }
        | MacroNode::RepeatWhile { body, .. }
        | MacroNode::ForEach { body, .. } => vec![("body", "body", body)],
        MacroNode::Try { body, except_ } => vec![("body", "body", body), ("error", "error", except_)],
        _ => Vec::new(),
    }
}

/// Emit the step (+ lane) rows for one body — WITHOUT a trailing root add-point. Each FLOW node's
/// lanes are emitted inline here (a lane header, the recursed sub-body one level in, then the lane's
/// own +add), so a sub-body's insert-point is owned by its lane, not by a recursive trailing add.
/// Generalized over [`node_lanes`], so Ask/If/RepeatN/RepeatWhile/ForEach/Try all flatten identically.
fn emit_body(nodes: &[MacroNode], depth: i32, prefix: &str, out: &mut Vec<MacroBlock>) {
    let join = |i: usize| -> String {
        if prefix.is_empty() {
            i.to_string()
        } else {
            format!("{prefix}.{i}")
        }
    };
    let last_idx = nodes.len().saturating_sub(1);
    for (i, node) in nodes.iter().enumerate() {
        let path = join(i);
        let kind = macro_kind(node);
        out.push(MacroBlock {
            row: "step".into(),
            path: path.clone().into(),
            depth,
            kind: kind.into(),
            verb: macro_verb(kind).into(),
            value: macro_value(node).into(),
            first: i == 0,
            last: i == last_idx,
        });
        for (label, arm, body) in node_lanes(node) {
            // a lane header, the recursed sub-body one level deeper, then the lane's own +add.
            let lane_ctx = format!("{path}.{arm}");
            out.push(MacroBlock {
                row: "lane".into(),
                path: path.clone().into(),
                depth: depth + 1,
                kind: label.into(),
                verb: "".into(),
                value: "".into(),
                first: false,
                last: false,
            });
            emit_body(body, depth + 2, &lane_ctx, out);
            out.push(add_row(&lane_ctx, depth + 2));
        }
    }
}

/// Descend one ARM of a flow node — the mutable sub-body the path segment `arm` names. The arm tokens
/// match [`node_lanes`]: `yes`/`no` (Ask), `then`/`else` (If), `body` (RepeatN/RepeatWhile/ForEach or
/// a Try's guarded body), `error` (a Try's except). Returns `None` if the node isn't a flow node with
/// that arm. ONE place owns the arm→sub-body mapping, so the flatten + both path resolvers agree.
fn node_arm_body<'a>(node: &'a mut MacroNode, arm: &str) -> Option<&'a mut Vec<MacroNode>> {
    match node {
        MacroNode::Ask { yes, no, .. } => match arm {
            "yes" => Some(yes),
            "no" => Some(no),
            _ => None,
        },
        MacroNode::If { then_, else_, .. } => match arm {
            "then" => Some(then_),
            "else" => Some(else_),
            _ => None,
        },
        MacroNode::RepeatN { body, .. }
        | MacroNode::RepeatWhile { body, .. }
        | MacroNode::ForEach { body, .. } => match arm {
            "body" => Some(body),
            _ => None,
        },
        MacroNode::Try { body, except_ } => match arm {
            "body" => Some(body),
            "error" => Some(except_),
            _ => None,
        },
        _ => None,
    }
}

/// Resolve a PATH to a mutable reference to the body Vec that DIRECTLY contains the addressed node,
/// plus the node's index within it. The path is dot-separated: a numeric segment indexes the current
/// body; an arm segment (`yes`/`no`/`then`/`else`/`body`/`error`) descends into the preceding flow
/// node's sub-body. Returns `None` if any segment is out of range or the path is malformed (e.g. an
/// arm step into a node without that arm). This is the one resolver every edit-op uses — index into
/// the returned body to read/replace/remove the node.
fn parent_body_and_index<'a>(
    tree: &'a mut Vec<MacroNode>,
    path: &str,
) -> Option<(&'a mut Vec<MacroNode>, usize)> {
    let segs: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let mut body = tree;
    let mut i = 0;
    while i < segs.len() {
        let idx: usize = segs[i].parse().ok()?;
        // the LAST segment must be a numeric index — it names the node in the current body.
        if i + 1 == segs.len() {
            if idx >= body.len() {
                return None;
            }
            return Some((body, idx));
        }
        // otherwise the next segment is a flow arm descending into this node's sub-body.
        let arm = segs[i + 1];
        let node = body.get_mut(idx)?;
        body = node_arm_body(node, arm)?;
        i += 2;
    }
    None
}

/// Resolve a PATH to a mutable reference to the addressed node itself (for `edit-step`). Thin wrapper
/// over [`parent_body_and_index`].
fn node_at_path<'a>(tree: &'a mut Vec<MacroNode>, path: &str) -> Option<&'a mut MacroNode> {
    let (body, idx) = parent_body_and_index(tree, path)?;
    body.get_mut(idx)
}

/// Resolve an INSERT-CONTEXT path (the body to append into) to a mutable reference to that body. An
/// empty path is the root body; otherwise the path ends in a flow arm (`yes`/`no`/`then`/`else`/
/// `body`/`error`) of a flow node. Returns `None` if the context doesn't resolve to such an arm.
fn body_at_context<'a>(
    tree: &'a mut Vec<MacroNode>,
    ctx: &str,
) -> Option<&'a mut Vec<MacroNode>> {
    let segs: Vec<&str> = ctx.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return Some(tree);
    }
    let mut body = tree;
    let mut i = 0;
    while i < segs.len() {
        let idx: usize = segs[i].parse().ok()?;
        let arm = segs.get(i + 1)?;
        let node = body.get_mut(idx)?;
        body = node_arm_body(node, arm)?;
        i += 2;
    }
    Some(body)
}

/// A fresh default node for `kind` — what `add-step` drops in (empty, ready to edit in place). Value
/// params default to an empty string literal (text-ish) or a sensible literal (counts/coords →
/// integers, conditions → `True`); flow bodies start empty (their lanes show their own +add). Returns
/// `None` for an unknown kind, so `add-step` never panics on a stray kind string.
fn default_node(kind: &str) -> Option<MacroNode> {
    Some(match kind {
        "type" => MacroNode::Type {
            text: Value::empty_str(),
            ghost: false,
            speed: None,
        },
        "press" => MacroNode::Press { keys: Vec::new() },
        "key_press" => MacroNode::KeyPress { name: String::new() },
        "click" => MacroNode::Click {
            button: "left".into(),
        },
        "scroll" => MacroNode::Scroll {
            amount: Value::Int { n: 1 },
        },
        "move_to" => MacroNode::MoveTo {
            x: Value::Int { n: 0 },
            y: Value::Int { n: 0 },
        },
        "copy" => MacroNode::Copy {
            text: Value::empty_str(),
        },
        "paste" => MacroNode::Paste,
        "open" => MacroNode::Open {
            command: Value::empty_str(),
            capture: None,
        },
        "focus" => MacroNode::Focus {
            window: Value::empty_str(),
        },
        "wait" => MacroNode::Wait {
            ms: Value::Int { n: 500 },
        },
        "notify" => MacroNode::Notify {
            text: Value::empty_str(),
        },
        "ask" => MacroNode::Ask {
            question: Value::empty_str(),
            description: Value::empty_str(),
            yes: Vec::new(),
            no: Vec::new(),
        },
        "if" => MacroNode::If {
            cond: Value::Bool { b: true },
            then_: Vec::new(),
            else_: Vec::new(),
        },
        "repeat_n" => MacroNode::RepeatN {
            count: Value::Int { n: 1 },
            body: Vec::new(),
        },
        "repeat_while" => MacroNode::RepeatWhile {
            cond: Value::Bool { b: true },
            body: Vec::new(),
        },
        "for_each" => MacroNode::ForEach {
            var: "item".into(),
            source: Value::empty_str(),
            body: Vec::new(),
        },
        "set_var" => MacroNode::SetVar {
            name: "x".into(),
            value: Value::empty_str(),
        },
        "stop" => MacroNode::Stop,
        "try" => MacroNode::Try {
            body: Vec::new(),
            except_: Vec::new(),
        },
        "raw" => MacroNode::Raw { code: String::new() },
        _ => return None,
    })
}

/// Split a chord/key spec into lowercased key names (the press-keys setter): on `+`, `,`, or space.
fn split_keys(v: &str) -> Vec<String> {
    v.split(['+', ',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Apply an EDIT-STEP value to a node in place. Text-ish Value params become a `Str` literal (the
/// field is the literal string); expression Value params become a `Raw` verbatim (the user typed an
/// expr — the next code-parse normalizes it to a typed Value). Compound-display flow params
/// (move "x, y", for-each "var in src", set "name = expr") are split back into their parts on the
/// display separator; an un-splittable edit lands the whole thing in the first/expr slot so no data
/// is lost. Non-Value params (press keys, click button, key name, raw code) keep their plain setters.
fn edit_node_value(node: &mut MacroNode, v: String) {
    match node {
        // text-ish Value params → a Str literal (the field IS the string).
        MacroNode::Type { text, .. }
        | MacroNode::Copy { text }
        | MacroNode::Notify { text } => *text = Value::Str { s: v },
        MacroNode::Open { command, .. } => *command = Value::Str { s: v },
        MacroNode::Focus { window } => *window = Value::Str { s: v },
        // expression Value params → a Raw verbatim (power users type an expr).
        MacroNode::Scroll { amount } => *amount = Value::raw(v.trim()),
        MacroNode::Wait { ms } => *ms = Value::raw(v.trim()),
        MacroNode::Ask { question, .. } => *question = Value::Str { s: v },
        MacroNode::If { cond, .. } | MacroNode::RepeatWhile { cond, .. } => {
            *cond = Value::raw(v.trim());
        }
        MacroNode::RepeatN { count, .. } => *count = Value::raw(v.trim()),
        // compound flow displays → split on the display separator.
        MacroNode::MoveTo { x, y } => {
            if let Some((a, b)) = v.split_once(',') {
                *x = Value::raw(a.trim());
                *y = Value::raw(b.trim());
            } else {
                *x = Value::raw(v.trim());
            }
        }
        MacroNode::ForEach { var, source, .. } => {
            if let Some((name, src)) = v.split_once(" in ") {
                *var = name.trim().to_string();
                *source = Value::raw(src.trim());
            } else {
                *source = Value::raw(v.trim());
            }
        }
        MacroNode::SetVar { name, value } => {
            if let Some((n, expr)) = v.split_once('=') {
                *name = n.trim().to_string();
                *value = Value::raw(expr.trim());
            } else {
                *value = Value::raw(v.trim());
            }
        }
        // non-Value params.
        MacroNode::Press { keys } => *keys = split_keys(&v),
        MacroNode::KeyPress { name } => *name = v.trim().to_lowercase(),
        MacroNode::Click { button } => *button = v.trim().to_lowercase(),
        MacroNode::Raw { code } => *code = v,
        // parameter-less nodes carry no inline field; ignore an edit.
        MacroNode::Paste | MacroNode::Stop | MacroNode::Try { .. } => {}
    }
}

/// After a structural canvas mutation, rebuild the module from the whole document and re-flatten
/// its body. Module-level source and the execution-mode directive survive unchanged.
fn regenerate_from_document(st: &State, doc: &MacroDocument) {
    let source = document_to_source(doc);
    st.set_macro_has_ask(source.contains("neuron.ask"));
    st.set_macro_raw(doc.mode == MacroMode::Raw);
    if st.get_macro_code_view() {
        st.set_macro_source_dirty(true);
    }
    st.set_macro_source(source.into());
    let mut blocks = Vec::new();
    flatten_macro(&doc.body, 0, "", &mut blocks);
    st.set_macro_blocks(ModelRc::new(VecModel::from(blocks)));
}

/// A value-only edit changes source but not row structure, so keep the current flat model mounted
/// to preserve field focus/caret and rebuild only the module source.
fn regenerate_source_only(st: &State, doc: &MacroDocument) {
    let source = document_to_source(doc);
    st.set_macro_has_ask(source.contains("neuron.ask"));
    st.set_macro_raw(doc.mode == MacroMode::Raw);
    if st.get_macro_code_view() {
        st.set_macro_source_dirty(true);
    }
    st.set_macro_source(source.into());
}

fn parse_transform_ops(source: &str) -> Option<Vec<neuron::clipboard_transform::TransformOp>> {
    if source.trim().is_empty() { return Some(Vec::new()); }
    serde_json::from_str(source).ok().or_else(|| toml::from_str(source).ok())
}

fn refresh_clipboard_operations(state: &State, ops: &[neuron::clipboard_transform::TransformOp]) {
    let rows = ops.iter().filter_map(|op| {
        let encoded = serde_json::to_value(op).ok()?;
        let label = encoded.get("op")?.as_str()?;
        Some(ClipboardOperationRow {
            label: match op {
                neuron::clipboard_transform::TransformOp::Regex { pattern, .. } => format!("regex /{pattern}/").into(),
                neuron::clipboard_transform::TransformOp::Macro { id } => format!("macro · {id}").into(),
                _ => label.to_string().into(),
            },
            editable: matches!(op, neuron::clipboard_transform::TransformOp::Regex { .. }),
        })
    }).collect::<Vec<_>>();
    state.set_clipboard_operations(slint::ModelRc::new(slint::VecModel::from(rows.iter().map(|row| row.label.clone()).collect::<Vec<_>>())));
    state.set_clipboard_operation_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    refresh_clipboard_pipeline_preview(state, ops);
}

fn refresh_clipboard_pipeline_preview(state: &State, ops: &[neuron::clipboard_transform::TransformOp]) {
    if current_action(state).0 != "clipboard-transform" || ops.is_empty() {
        state.set_clipboard_pipeline_preview("".into());
        state.set_clipboard_pipeline_status("".into());
        return;
    }
    let sample = state.get_clipboard_sample();
    let mut macro_note = false;
    match neuron::clipboard_transform::apply_with(sample.as_str(), ops, |id, cur| {
        macro_note = true;
        Ok(format!("[macro:{id} · {} chars]", cur.chars().count()))
    }) {
        Ok(out) => {
            let capped = if out.chars().count() > 240 {
                let s: String = out.chars().take(240).collect();
                format!("{s}\u{2026}")
            } else {
                out
            };
            state.set_clipboard_pipeline_preview(capped.into());
            state.set_clipboard_pipeline_status(
                if macro_note {
                    format!("{} steps · macro simulated", ops.len())
                } else {
                    format!("{} step{} live", ops.len(), if ops.len() == 1 { "" } else { "s" })
                }
                .into(),
            );
        }
        Err(err) => {
            state.set_clipboard_pipeline_preview("".into());
            state.set_clipboard_pipeline_status(err.to_string().into());
        }
    }
}

pub fn refresh_undo_state(app: &AppWindow) {
    let st = app.global::<State>();
    let label = match neuron::session_undo::peek().map(|r| r.entry) {
        Some(neuron::session_undo::Entry::Profile { .. }) => "profile",
        Some(neuron::session_undo::Entry::Lighting { .. }) => "lighting",
        Some(neuron::session_undo::Entry::Audio { .. }) => "audio",
        None => "",
    };
    let avail = !label.is_empty();
    if st.get_undo_available() != avail {
        st.set_undo_available(avail);
    }
    if st.get_undo_label() != label {
        st.set_undo_label(label.into());
    }
}

fn clipboard_selections(state: &State) -> Vec<neuron::clipboard_transform::VariableSelection> {
    let model = state.get_clipboard_variables();
    (0..model.row_count()).filter_map(|index| model.row_data(index)).map(|variable| {
        neuron::clipboard_transform::VariableSelection {
            start_byte: variable.start_byte.max(0) as usize,
            end_byte: variable.end_byte.max(0) as usize,
            name: variable.name.to_string(),
            kind: variable.kind.to_string(),
            delimiter: variable.delimiter.to_string(),
        }
    }).collect()
}

fn preview_clipboard_example(state: &State, sample: &str, raw_pattern: &str, replacement: &str, raw_mode: bool) {
    let ops = parse_transform_ops(&state.get_action_param()).unwrap_or_default();
    refresh_clipboard_pipeline_preview(state, &ops);
    let pattern = if raw_mode {
        raw_pattern.to_string()
    } else {
        match neuron::clipboard_transform::pattern_from_selections(sample, &clipboard_selections(state)) {
            Ok(pattern) => pattern,
            Err(error) => {
                state.set_clipboard_pattern(String::new().into());
                state.set_clipboard_preview(String::new().into());
                state.set_clipboard_preview_status(error.to_string().into());
                return;
            }
        }
    };
    state.set_clipboard_pattern(pattern.clone().into());
    match neuron::clipboard_transform::preview_regex(sample, &pattern, replacement) {
        Ok((matched, output)) => {
            state.set_clipboard_preview(output.into());
            state.set_clipboard_preview_status(if matched { "match" } else { "no match" }.into());
        }
        Err(error) => {
            state.set_clipboard_preview(String::new().into());
            state.set_clipboard_preview_status(error.to_string().into());
        }
    }
}

/// Install every callback + initial data. Returns the shared runtime so main/tray can reach it.
pub fn install(app: &AppWindow) -> SharedRt {
    crate::binding_list::install(app);
    app.set_mark(slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(&crate::mark::rgba(64), 64, 64)));
    let shared: SharedRt = Rc::new(RefCell::new(Shared {
        rt: AppRuntime::load(),
        pending_import: None,
        // NO seed — an empty stack. Seeding a default layer was a lie: the render is a preview of
        // NEURON's composite, not a read-back of the device, so a seeded mint wash falsely claimed
        // the keyboard was mint when another app (Synapse) actually owned its lighting. Empty = the
        // honest "Neuron isn't driving this device yet" until the user builds a composite.
        light_layers: Vec::new(),
        light_scene_set: false,
        light_transition: neuron::pattern::TransitionHint::Edit,
        projected_scene: Vec::new(),
        lighting_id_highwater: 0,
        selected_layer: 0,
        active_frame: 0,
        layers_rev: 0,
        // Fresh authoring starts BOUND; loading/parsing source replaces this whole document.
        macro_doc: MacroDocument {
            mode: MacroMode::Bound,
            prefix: String::new(),
            header: "def macro(ctx):\n".into(),
            body: Vec::new(),
            suffix: String::new(),
        },
    }));
    UI_SHARED.with(|s| *s.borrow_mut() = Some(shared.clone()));
    let st = app.global::<State>();
    neuron::screenshot::install_region_selector(crate::overlay::select_screenshot_region);
    {
        let weak = app.as_weak();
        neuron::pocket::install_persist_failure_sink(move |message| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.global::<State>().set_status_line(message.into());
                }
            });
        });
    }
    {
        let weak = app.as_weak();
        neuron::screenshot::install_completion_sink(move |message| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.global::<State>().set_status_line(message.into());
                }
            });
        });
    }
    {
        let weak = app.as_weak();
        neuron::pocket::install_transform_completion_sink(move |message| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    app.global::<State>().set_status_line(message.into());
                }
            });
        });
    }

    st.on_append_clipboard_operation({
        let w = app.as_weak();
        move |operation, pattern, replacement| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            if current_action(&state).0 != "clipboard-transform" {
                state.set_clipboard_preview_status("select clipboard transform first".into());
                return;
            }
            let current = state.get_action_param().to_string();
            let mut ops: Vec<neuron::clipboard_transform::TransformOp> = if current.trim().is_empty() {
                Vec::new()
            } else if let Ok(ops) = serde_json::from_str(&current) {
                ops
            } else if let Ok(ops) = toml::from_str(&current) {
                ops
            } else {
                state.set_clipboard_preview_status("operation list must be a JSON/TOML array".into());
                return;
            };
            if ops.len() >= neuron::clipboard_transform::MAX_OPERATIONS {
                state.set_clipboard_preview_status("operation limit reached (32)".into());
                return;
            }
            let Some(op) = (match operation.as_str() {
                "uppercase" => Some(neuron::clipboard_transform::TransformOp::Uppercase),
                "lowercase" => Some(neuron::clipboard_transform::TransformOp::Lowercase),
                "titlecase" => Some(neuron::clipboard_transform::TransformOp::Titlecase),
                "trim" => Some(neuron::clipboard_transform::TransformOp::Trim),
                "trim-lines" => Some(neuron::clipboard_transform::TransformOp::TrimLines),
                "lines-reverse" => Some(neuron::clipboard_transform::TransformOp::LinesReverse),
                "lines-sort" => Some(neuron::clipboard_transform::TransformOp::LinesSort),
                "lines-unique" => Some(neuron::clipboard_transform::TransformOp::LinesUnique),
                "json-pretty" => Some(neuron::clipboard_transform::TransformOp::JsonPretty),
                "json-compact" => Some(neuron::clipboard_transform::TransformOp::JsonCompact),
                "csv-to-json" => Some(neuron::clipboard_transform::TransformOp::CsvToJson),
                "json-to-csv" => Some(neuron::clipboard_transform::TransformOp::JsonToCsv),
                "base64-encode" => Some(neuron::clipboard_transform::TransformOp::Base64Encode),
                "base64-decode" => Some(neuron::clipboard_transform::TransformOp::Base64Decode),
                "url-encode" => Some(neuron::clipboard_transform::TransformOp::UrlEncode),
                "url-decode" => Some(neuron::clipboard_transform::TransformOp::UrlDecode),
                "regex" => Some(neuron::clipboard_transform::TransformOp::Regex { pattern: pattern.to_string(), replace: replacement.to_string() }),
                "macro" => Some(neuron::clipboard_transform::TransformOp::Macro { id: pattern.to_string() }),
                _ => None,
            }) else {
                state.set_clipboard_preview_status("unknown transform operation".into());
                return;
            };
            if let neuron::clipboard_transform::TransformOp::Regex { pattern, replace } = &op {
                if let Err(error) = neuron::clipboard_transform::validate_regex(pattern, replace) {
                    state.set_clipboard_preview_status(error.to_string().into());
                    return;
                }
            }
            ops.push(op);
            if let Err(error) = neuron::clipboard_transform::validate_ops(&ops) {
                ops.pop();
                state.set_clipboard_preview_status(error.to_string().into());
                return;
            }
            if let Ok(encoded) = serde_json::to_string(&ops) {
                state.set_action_param(encoded.into());
                refresh_clipboard_operations(&state, &ops);
                state.set_clipboard_preview_status(format!("{} operation(s)", ops.len()).into());
            }
        }
    });
    st.on_edit_clipboard_operation({
        let w = app.as_weak();
        move |index| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            if current_action(&state).0 != "clipboard-transform" { return; }
            let Some(ops) = parse_transform_ops(&state.get_action_param()) else { return; };
            let Some(neuron::clipboard_transform::TransformOp::Regex { pattern, replace }) = ops.get(index.max(0) as usize) else { return; };
            state.set_clipboard_editing_index(index);
            state.set_clipboard_pattern_input(pattern.clone().into());
            state.set_clipboard_replacement_input(replace.clone().into());
            state.set_clipboard_raw_mode(true);
            state.set_clipboard_variables(ModelRc::new(VecModel::<ClipboardVariable>::default()));
            preview_clipboard_example(&state, "order 7391 shipped", pattern, replace, true);
        }
    });
    st.on_save_clipboard_operation({
        let w = app.as_weak();
        move |index, pattern, replacement| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            if current_action(&state).0 != "clipboard-transform" {
                state.set_clipboard_preview_status("select clipboard transform first".into());
                return;
            }
            if let Err(error) = neuron::clipboard_transform::validate_regex(&pattern, &replacement) {
                state.set_clipboard_preview_status(error.to_string().into());
                return;
            }
            let Some(mut ops) = parse_transform_ops(&state.get_action_param()) else {
                state.set_clipboard_preview_status("operation list must be a JSON/TOML array".into());
                return;
            };
            let regex = neuron::clipboard_transform::TransformOp::Regex { pattern: pattern.to_string(), replace: replacement.to_string() };
            if index >= 0 {
                let Some(slot @ neuron::clipboard_transform::TransformOp::Regex { .. }) = ops.get_mut(index as usize) else {
                    state.set_clipboard_preview_status("regex operation changed; reopen it before saving".into());
                    return;
                };
                *slot = regex;
            } else {
                if ops.len() >= neuron::clipboard_transform::MAX_OPERATIONS {
                    state.set_clipboard_preview_status("operation limit reached (32)".into());
                    return;
                }
                ops.push(regex);
            }
            if let Ok(encoded) = serde_json::to_string(&ops) {
                state.set_action_param(encoded.into());
                state.set_clipboard_editing_index(-1);
                refresh_clipboard_operations(&state, &ops);
                state.set_clipboard_preview_status(format!("{} operation(s)", ops.len()).into());
            }
        }
    });
    st.on_move_clipboard_operation({
        let w = app.as_weak();
        move |index, delta| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            let Some(mut ops) = parse_transform_ops(&state.get_action_param()) else { return; };
            let from = index.max(0) as usize;
            let to = from as isize + delta as isize;
            if from >= ops.len() || to < 0 || to >= ops.len() as isize { return; }
            let editing = state.get_clipboard_editing_index();
            if editing >= 0 {
                let editing = editing as usize;
                let adjusted = if editing == from { to as usize }
                    else if to < from as isize && editing >= to as usize && editing < from { editing + 1 }
                    else if to > from as isize && editing > from && editing <= to as usize { editing - 1 }
                    else { editing };
                state.set_clipboard_editing_index(adjusted as i32);
            }
            let op = ops.remove(from);
            ops.insert(to as usize, op);
            if let Ok(encoded) = serde_json::to_string(&ops) {
                state.set_action_param(encoded.into());
                refresh_clipboard_operations(&state, &ops);
            }
        }
    });
    st.on_remove_clipboard_operation({
        let w = app.as_weak();
        move |index| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            let Some(mut ops) = parse_transform_ops(&state.get_action_param()) else { return; };
            let index = index.max(0) as usize;
            if index >= ops.len() { return; }
            ops.remove(index);
            let editing = state.get_clipboard_editing_index();
            if editing >= 0 {
                let editing = editing as usize;
                state.set_clipboard_editing_index(match editing.cmp(&index) {
                    std::cmp::Ordering::Equal => -1,
                    std::cmp::Ordering::Greater => (editing - 1) as i32,
                    std::cmp::Ordering::Less => editing as i32,
                });
            }
            if let Ok(encoded) = serde_json::to_string(&ops) {
                state.set_action_param(encoded.into());
                refresh_clipboard_operations(&state, &ops);
            }
        }
    });
    st.on_mark_clipboard_variable({
        let w = app.as_weak();
        move |sample, start, end, name, kind, delimiter, replacement, raw_pattern, raw_mode| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            let mut variables = clipboard_selections(&state);
            variables.push(neuron::clipboard_transform::VariableSelection {
                start_byte: start.max(0) as usize,
                end_byte: end.max(0) as usize,
                name: name.to_string(),
                kind: kind.to_string(),
                delimiter: delimiter.to_string(),
            });
            variables.sort_by_key(|variable| variable.start_byte);
            match neuron::clipboard_transform::pattern_from_selections(&sample, &variables) {
                Ok(_) => {
                    let model = variables.into_iter().map(|variable| ClipboardVariable {
                        start_byte: variable.start_byte as i32,
                        end_byte: variable.end_byte as i32,
                        name: variable.name.into(),
                        kind: variable.kind.into(),
                        delimiter: variable.delimiter.into(),
                    }).collect::<Vec<_>>();
                    state.set_clipboard_variables(ModelRc::new(VecModel::from(model)));
                    preview_clipboard_example(&state, &sample, &raw_pattern, &replacement, raw_mode);
                }
                Err(error) => state.set_clipboard_preview_status(error.to_string().into()),
            }
        }
    });
    st.on_remove_clipboard_variable({
        let w = app.as_weak();
        move |index, sample, raw_pattern, replacement, raw_mode| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            let mut variables = clipboard_selections(&state);
            let index = index.max(0) as usize;
            if index < variables.len() { variables.remove(index); }
            state.set_clipboard_variables(ModelRc::new(VecModel::from(variables.iter().map(|variable| ClipboardVariable {
                start_byte: variable.start_byte as i32, end_byte: variable.end_byte as i32,
                name: variable.name.clone().into(), kind: variable.kind.clone().into(), delimiter: variable.delimiter.clone().into(),
            }).collect::<Vec<_>>())));
            preview_clipboard_example(&state, &sample, &raw_pattern, &replacement, raw_mode);
        }
    });
    st.on_clear_clipboard_variables({
        let w = app.as_weak();
        move || {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            state.set_clipboard_variables(ModelRc::new(VecModel::<ClipboardVariable>::default()));
            state.set_clipboard_preview_status("sample a pattern".into());
            state.set_clipboard_pattern("".into());
            state.set_clipboard_preview("".into());
        }
    });
    st.on_preview_clipboard_example({
        let w = app.as_weak();
        move |sample, raw_pattern, replacement, raw_mode| {
            let Some(app) = w.upgrade() else { return; };
            preview_clipboard_example(&app.global::<State>(), &sample, &raw_pattern, &replacement, raw_mode);
        }
    });
    st.on_paste_clipboard_sample({
        let w = app.as_weak();
        move || {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            match neuron::pocket::clipboard_text() {
                Some(text) => {
                    let capped: String = if text.chars().count() > 4000 {
                        text.chars().take(4000).collect()
                    } else {
                        text
                    };
                    state.set_clipboard_sample(capped.into());
                    let sample = state.get_clipboard_sample();
                    let raw_pattern = state.get_clipboard_pattern_input();
                    let replacement = state.get_clipboard_replacement_input();
                    let raw_mode = state.get_clipboard_raw_mode();
                    preview_clipboard_example(
                        &state,
                        sample.as_str(),
                        raw_pattern.as_str(),
                        replacement.as_str(),
                        raw_mode,
                    );
                }
                None => {
                    state.set_status_line("clipboard has no plain text to sample".into());
                }
            }
        }
    });
    st.on_forget_pocket({
        let w = app.as_weak();
        move |name| {
            let Some(app) = w.upgrade() else { return; };
            match neuron::pocket::delete(&name) {
                Ok(true) => {
                    refresh_pockets(&app);
                    let st = app.global::<State>();
                    if st.get_pocket_inspect_open() && st.get_pocket_inspect_name() == name {
                        st.set_pocket_inspect_open(false);
                    }
                    st.set_status_line(format!("forgot pocket {}", if name.is_empty() { "(default)" } else { name.as_str() }).into());
                }
                Ok(false) => app.global::<State>().set_status_line("pocket already gone".into()),
                Err(error) => app.global::<State>().set_status_line(format!("pocket not forgotten: {error}").into()),
            }
        }
    });
    st.on_inspect_pocket({
        let w = app.as_weak();
        move |name| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            if state.get_pocket_inspect_open() && state.get_pocket_inspect_name() == name {
                state.set_pocket_inspect_open(false);
                return;
            }
            show_pocket(&state, &name);
            state.set_pocket_inspect_open(true);
        }
    });
    st.on_copy_pocket_text({
        let w = app.as_weak();
        move |name| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            match neuron::pocket::slot_text(&name) {
                Some(text) if neuron::pocket::copy_text(&text) => {
                    state.set_status_line(
                        format!(
                            "copied text from pocket {}",
                            if name.is_empty() { "(default)" } else { name.as_str() }
                        )
                        .into(),
                    );
                }
                Some(_) => state.set_status_line("could not write to clipboard".into()),
                None => state.set_status_line("pocket has no text to copy".into()),
            }
        }
    });
    st.on_bind_macro({
        let w = app.as_weak();
        move |name| {
            let Some(app) = w.upgrade() else { return; };
            let state = app.global::<State>();
            state.set_editing_rule(-1);
            state.set_bind_hypershift(false);
            state.set_input_layer_request(0);
            if let Some(idx) = state
                .get_action_choices()
                .iter()
                .position(|c| !c.header && c.id == "macro")
            {
                state.set_action_choice(idx as i32);
            }
            state.set_action_param(name.clone());
            refresh_action_editor(&state);
            state.set_macro_bind_request(name);
        }
    });
    st.on_undo_last({
        let w = app.as_weak();
        move || {
            let Some(app) = w.upgrade() else { return; };
            let st = app.global::<State>();
            let Some(record) = neuron::session_undo::peek() else {
                refresh_undo_state(&app);
                st.set_status_line("nothing reversible to undo".into());
                return;
            };
            if !neuron::safety::input_armed() {
                st.set_status_line("undo is disarmed".into());
                return;
            }
            if crate::dispatch::request_undo() {
                st.set_status_line("undoing\u{2026}".into());
                return;
            }
            let res = match &record.entry {
                crate::undo::Entry::Audio { .. } => crate::undo::undo_audio(&record.entry),
                crate::undo::Entry::Lighting { pid, unit, before, applied } => {
                    restore_selected_lighting(*pid, unit, applied, before.clone())
                }
                crate::undo::Entry::Profile { .. } => Err("profile undo requires live dispatch".into()),
            };
            match res {
                Ok(()) => {
                    neuron::session_undo::complete(record.id);
                    st.set_status_line("undid last reversible change".into());
                }
                Err(e) => st.set_status_line(format!("undo refused: {e}").into()),
            }
            refresh_undo_state(&app);
        }
    });
    st.on_jump_to_fired_rule({
        let w = app.as_weak();
        move || {
            let Some(app) = w.upgrade() else { return; };
            let st = app.global::<State>();
            let trig = st.get_live_last_trigger().to_string();
            let needle = if trig == "\u{2014}" || trig.is_empty() { String::new() } else { trig };
            let needle_lc = needle.to_lowercase();
            let matches_row = |r: &RuleRow| {
                !needle_lc.is_empty()
                    && (r.trigger.to_lowercase().contains(&needle_lc)
                        || r.control.to_lowercase().contains(&needle_lc))
            };
            let hyper = st.get_hypershift_rules().iter().any(|r| matches_row(&r));
            let base = st.get_rules().iter().any(|r| matches_row(&r));
            let target_hyper = hyper && !base;
            st.set_input_layer_request(i32::from(target_hyper));
            // a rule left open in its editor would make the filter stand down
            st.set_editing_rule(-1);
            st.invoke_filter_rules(needle.into(), target_hyper);
            st.set_input_view(0);
            st.set_page(2);
        }
    });

    // the ABOUT nameplate — version (compile-time) + where the config/run dir lives.
    // run_root(), NOT current_dir: the CWD is the user's shell/scheduler directory and no
    // config lives there — showing it would point users at the wrong folder.
    st.set_app_version(env!("CARGO_PKG_VERSION").into());
    st.set_run_dir(
        neuron::runroot::run_root()
            .display()
            .to_string()
            .into(),
    );
    crate::updater::install(app);
    crate::tour::install(app);

    // initial population — every readout seeded from persisted/device truth.
    refresh_devices(app, &shared);
    // While an unknown device is being LEARNED (background auto-adoption), poll lightly and
    // re-render the device list so its "learning…" row resolves into the real row the moment
    // the probe lands — the list otherwise only refreshes on demand, which left the transient
    // row stale forever. This tick is ALSO the retry cadence's only driver: a failed first probe
    // (a deep-asleep wireless mouse, silent until user input) leaves a due-retry marker in
    // `synth_attempted` that `adoption_pending` reports, so the tick's rescan re-probes it — and
    // the device really does adopt within ~a minute of waking with no user action. Gating on
    // `adoption_pending` (not `adoption_active`) is what keeps the driver alive across that gap;
    // idle cost is a per-second in-memory flag check whenever nothing is pending.
    //
    // UI-THREAD STALL FIX (pre-release wiring audit, 2026-07-09): this tick used to call
    // `refresh_devices` straight through, and `refresh_devices` -> `scan_devices` runs real HID
    // I/O (`transport::enumerate()` + `Device::open_path` on every resolved unit) SYNCHRONOUSLY —
    // once a second, for as long as anything is unadopted. A sleepy wireless device's open can
    // block for hundreds of ms, which froze the whole window — and the organ-stall watchdog can't
    // see it, because the UI TICK ITSELF is the stall. Now the tick does no enumeration and no
    // device opens: it only kicks (at most one, guarded by `scan_bg_try_start`) a background
    // hardware scan (`runtime::scan_hardware`, which loads its own registry + enumerates + opens
    // devices off-thread) and applies a FINISHED result once `slint::invoke_from_event_loop` hops
    // it back — mirroring the `synth_inflight`/`pump_vitals` one-shot-worker pattern already used
    // for adoption probes and vitals reads. `with_shared` (not a captured `sh`) is what lets the
    // hop-back closure reach `AppRuntime` without moving the (`!Send`) `Rc<RefCell<Shared>>`
    // through the spawned thread.
    {
        let w = app.as_weak();
        let sh = shared.clone();
        ADOPT_WATCH_TIMER.with(|t| {
            t.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_secs(1),
                move || {
                    // Just a liveness check here — the window handle itself is only needed once
                    // the background scan lands, where the spawn's hop upgrades it fresh.
                    if w.upgrade().is_none() {
                        return;
                    }
                    if !sh.borrow().rt.adoption_pending() {
                        return;
                    }
                    spawn_background_scan(&w);
                },
            );
        });
    }
    // Badges learned in the background (a device's own name and kind) land here: redraw when any
    // badge changes. Idle cost is one atomic load a second.
    {
        let w = app.as_weak();
        let sh = shared.clone();
        let seen = Cell::new(neuron::badge::generation());
        BADGE_TIMER.with(|t| {
            t.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
                let now = neuron::badge::generation();
                if seen.replace(now) != now {
                    if let Some(app) = w.upgrade() {
                        refresh_badges(&app, &sh);
                    }
                }
            });
        });
    }
    st.set_emblems(ModelRc::new(VecModel::from(
        neuron::badge::Emblem::ALL.iter().map(|e| SharedString::from(e.key())).collect::<Vec<_>>(),
    )));
    refresh_rules(app, &shared);
    refresh_pockets(app);
    // a truly-fresh install gets the bundled exemplar macro before the registry first reads disk.
    neuron::macros::macro_host::seed_default_macros();
    refresh_beacon_macros(app);
    // The WORKSHOP catalog parses macros through Python; build it when the user opens BINDINGS.
    // seed the macro constructor's canvas so its root +add exists from FIRST paint. The editor opens
    // in BLOCKS mode, but `refresh-macro-blocks` only fires on a toggle-to-blocks — so without this an
    // empty canvas had no +add and the very first step was unreachable until a code-view round-trip
    // ran a parse. `flatten([])` emits exactly the root +add invitation ("add your first step").
    {
        let mut blocks = Vec::new();
        flatten_macro(&[], 0, "", &mut blocks);
        st.set_macro_blocks(ModelRc::new(VecModel::from(blocks)));
    }
    refresh_profiles(app, &shared);
    refresh_app_rules(app, &shared);
    refresh_gestures(app, &shared);
    refresh_rhythms(app, &shared);
    refresh_radial(app, &shared);
    refresh_effects(app, &shared);
    refresh_layers(app, &shared);
    init_grid(app, &shared);
    init_action_palette(app);
    init_perf_controls(app);
    // startup's auto-selected device gets the same async live-readout sweep a click gets
    // (no lighting resume — restore_lighting owns the first stream).
    seed_perf_async(app, &shared, false);
    mic::refresh();
    st.set_brush_color(rgb_to_color(brush(app)));
    // the cast hold-trigger label comes from cast.toml — never a hardcoded button name.
    sync_cast_trigger(&st, shared.borrow().rt.cast.trigger);
    // the activation rhythm + HyperShift stance come from persisted config too.
    sync_activation_view(&st, &shared.borrow().rt.cast.activation);
    {
        let feel = neuron::feel::FeelConfig::load();
        st.set_hypershift_mode(feel.hypershift.describe().into());
        // the FEEL timing windows seed from the same persisted config as every other setting.
        st.set_feel_hold_ms(feel.hold_ms as i32);
        st.set_feel_gap_ms(feel.gap_ms as i32);
        st.set_feel_coyote_ms(feel.coyote_ms as i32);
    }

    // ── Device ───────────────────────────────────────────────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let _sh = sh.clone();
        app.global::<State>().on_refresh_devices(move || {
            if let Some(app) = w.upgrade() {
                // status first, so a "selected device disconnected — switched" notice from the
                // reconcile inside refresh_devices isn't clobbered.
                app.global::<State>()
                    .set_status_line("devices re-scanned".into());
                spawn_background_scan(&app.as_weak());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_select_device(move |idx| {
            if let Some(app) = w.upgrade() {
                // close any open inline rule editor: its row index is meaningful only against the
                // bindings list as it was, and switching the selected device is a context change — an
                // editor left open could otherwise commit against a wrong/missing row. (Done in the
                // user-initiated callback, NOT select_device_at, so a background device-list refresh
                // never yanks the editor shut.)
                app.global::<State>().set_editing_rule(-1);
                // ONE selection path: set the kind (which gates the panel) + seed the per-kind
                // controls. HID points the runtime at the pid; mic/output loads its volume + mute.
                select_device_at(&app, &sh, idx);
            }
        });
    });
    // audio endpoint volume/mute for the SELECTED mic/output — acts on that endpoint by id, not the
    // system default (so picking "Razer Seiren" and dragging only moves the Seiren).
    enum AudioCtlCmd {
        SetVolume { gen: u64, id: String, vol: f32 },
        ToggleMute { id: String, is_mic_kind: bool, back: slint::Weak<AppWindow> },
    }
    static AUDIO_CTL_SVC: crate::worker::Service<AudioCtlCmd> = crate::worker::Service::new();
    static AUDIO_VOL_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn audio_ctl_tx() -> Option<std::sync::mpsc::Sender<AudioCtlCmd>> {
        crate::worker::service_sender(&AUDIO_CTL_SVC, "neuron-audio-ctl", |rx| {
            crate::worker::drain(rx, "neuron-audio-ctl", |cmd| match cmd {
                AudioCtlCmd::SetVolume { gen, id, vol } => {
                    if AUDIO_VOL_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    if let Some(ctl) = neuron::audio::VolumeCtl::open(&id) {
                        ctl.set_volume(vol);
                    }
                }
                AudioCtlCmd::ToggleMute { id, is_mic_kind, back } => {
                    let Some(ctl) = neuron::audio::VolumeCtl::open(&id) else { return };
                    let is_default_mic = is_mic_kind
                        && neuron::audio::resolve_capture(None).is_some_and(|e| e.id == id);
                    let muted = ctl.toggle_mute();
                    if is_default_mic {
                        neuron::mic_state::note_self_mute_write();
                        publish_mic_state(muted);
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            if selected_audio_id(&st).as_deref() == Some(id.as_str()) {
                                st.set_device_muted(muted);
                                patch_selected_audio_detail(&st);
                            }
                            st.set_status_line(
                                if muted { "endpoint muted" } else { "endpoint unmuted" }.into(),
                            );
                        }
                    });
                }
            });
        })
    }
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_device_volume(move |v| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if let Some(id) = selected_audio_id(&st) {
                    st.set_device_volume(v);
                    patch_selected_audio_detail(&st);
                    let gen = AUDIO_VOL_GEN
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                        .wrapping_add(1);
                    if let Some(tx) = audio_ctl_tx() { let _ = tx.send(AudioCtlCmd::SetVolume {
                        gen,
                        id,
                        vol: (v / 100.0).clamp(0.0, 1.0),
                    }); }
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_toggle_device_mute(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if let Some(id) = selected_audio_id(&st) {
                    let is_mic_kind = st.get_selected_device_kind() == "mic";
                    st.set_status_line("toggling mute…".into());
                    if let Some(tx) = audio_ctl_tx() { let _ = tx.send(AudioCtlCmd::ToggleMute {
                        id,
                        is_mic_kind,
                        back: app.as_weak(),
                    }); }
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        // the row hands over its UNIT id (`DeviceRow.id`), so backing up one of two identical
        // devices snapshots exactly the board whose button was clicked.
        app.global::<State>().on_backup_device(move |unit| {
            let Some(_app) = w.upgrade() else { return };
            let unit = unit.to_string();
            let w2 = w.clone();
            if let Err(e) = runtime::submit_device_io(
                move || runtime::backup_unit(&unit),
                move |result| {
                    if let Some(app) = w2.upgrade() {
                        let msg = result.unwrap_or_else(str::to_string);
                        app.global::<State>().set_status_line(msg.into());
                    }
                },
            ) {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_status_line(e.into());
                }
            }
        });
    });
    // the ONE write path into the runtime's persist flag (was smuggled through open-config-dir).
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_persist(move |v| {
            if w.upgrade().is_some() {
                sh.borrow_mut().rt.persist = v;
            }
        });
    });

    // ── Performance ──────────────────────────────────────────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_dpi(move |v| {
            submit_status_io(
                &w,
                &sh,
                Some(runtime::OpKind::Dpi),
                move |t| runtime::apply_dpi_target(&t, v as u16),
                |_app, _sh, _target, msg| msg,
            );
        });
    });
    // polling gets its own handler: the device returns the SNAPPED rate, and the control settles
    // onto that real detent instead of keeping the requested value.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_polling(move |v| {
            submit_status_io(
                &w,
                &sh,
                Some(runtime::OpKind::Polling),
                move |t| runtime::apply_polling_target(&t, v as u32),
                move |app, sh, target, (msg, actual)| {
                    let st = app.global::<State>();
                    if let Some(hz) = actual.filter(|_| target.is_selected_in(&sh.borrow().rt)
                        && st.get_polling_hz() as u32 == v as u32)
                    {
                        st.set_polling_hz(hz as f32);
                    }
                    msg
                },
            );
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_brightness(move |v| {
            submit_status_io(
                &w,
                &sh,
                Some(runtime::OpKind::Brightness),
                move |t| runtime::apply_brightness_target(&t, v as u8),
                |_app, _sh, _target, msg| msg,
            );
        });
    });

    // ── the EVERYDAY DECK's global apply + reload ────────────────────────
    // apply-feel: commit every everyday device-write the SELECTED device supports in one gesture —
    // dpi / polling / brightness / dpi-stages, each only when its capability is present (and the
    // stages list parses). Honours writes-paused (a no-op, like the per-control handlers used to be),
    // mirrors the result on the status line, and re-seeds the channel rows from the device after.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_feel(move || {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            if st.get_writes_paused() || neuron::writes::writes_paused() {
                st.set_status_line("writes paused".into());
                return;
            }
            // snapshot the draft State the deck has been editing.
            let can_dpi = st.get_sel_can_dpi();
            let can_poll = st.get_sel_can_poll();
            // The fader rides SetBrightness (the WRITE), not cap_light (a lighting block).
            // Synthesis only emits a brightness write after its matching getter answers.
            let can_bright_set = st.get_sel_can_bright_set();
            let can_store = st.get_sel_can_store();
            let dpi = st.get_dpi() as u16;
            let hz = st.get_polling_hz() as u32;
            let pct = st.get_brightness() as u8;
            let stages = st.get_dpi_stages().to_string();
            let dpi_stages = if can_dpi && st.get_dpi_stages_valid() {
                resolve_dpi_stages_for_apply(
                    stages.as_str(),
                    st.get_dpi_active_stage(),
                    dpi,
                )
            } else {
                None
            };
            let req = runtime::FeelApplyRequest {
                dpi: can_dpi.then_some(dpi),
                polling_hz: can_poll.then_some(hz),
                brightness: can_bright_set.then_some(pct),
                dpi_stages,
            };
            if req.dpi.is_none()
                && req.polling_hz.is_none()
                && req.brightness.is_none()
                && req.dpi_stages.is_none()
            {
                st.set_status_line("nothing to apply".into());
                spawn_background_scan(&w);
                return;
            }
            let persist = can_store && st.get_persist_to_onboard();
            let target = {
                let mut s = sh.borrow_mut();
                s.rt.persist = persist;
                s.rt.target()
            };
            let applied = target.clone();
            let profile_name = sh.borrow().rt.active_profile.clone();
            let profile_stages = req.dpi_stages.clone();
            let key = target.io_key(runtime::OpKind::ApplyFeel);
            let w2 = w.clone();
            if let Err(e) = runtime::submit_device_io_keyed(
                Some(key),
                move || {
                    let mut res = runtime::apply_feel_target(&target, req);
                    let mut profile_saved = false;
                    if res.dpi_stages_applied {
                        if let Some((stages, active)) = profile_stages {
                            let note = runtime::save_dpi_stages_to_profile(&profile_name, &stages, active);
                            profile_saved = note.starts_with("saved ");
                            if !note.is_empty() {
                                res.summary.push_str(" · ");
                                res.summary.push_str(&note);
                            }
                        }
                    }
                    (res, profile_saved)
                },
                move |result| {
                    if let Some(app) = w2.upgrade() {
                        let st = app.global::<State>();
                        let (res, profile_saved) = match result {
                            Ok(res) => res,
                            Err(e) => { st.set_status_line(e.into()); return; }
                        };
                        if let Some(a) = res.actual_polling.filter(|_| {
                            st.get_polling_hz() as u32 == hz && UI_SHARED.with(|s| s.borrow()
                                .as_ref().is_some_and(|sh| applied.is_selected_in(&sh.borrow().rt)))
                        }) {
                            st.set_polling_hz(a as f32);
                        }
                        st.set_status_line(res.summary.into());
                        if profile_saved {
                            if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                                sh.borrow_mut().rt.reload_profiles();
                                refresh_profiles(&app, &sh);
                            }
                        }
                        // re-seed the rows from the device so the readouts match what was just committed.
                        spawn_background_scan(&w2);
                    }
                },
            ) {
                st.set_status_line(e.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_open_config_dir(move || {
            if let Some(app) = w.upgrade() {
                open_config_dir();
                app.global::<State>()
                    .set_status_line("opened config folder".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_open_repo(move || {
            open_external("https://github.com/worflor/neuron");
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_status_line("opened neuron on GitHub".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_report_device(move |name, mode| {
            // What Neuron learned about the device, kept beside its generated file.
            let evidence = neuron::report::DeviceEvidence::for_name(&name);
            open_external(&neuron::report::device_report_url_with(&name, &mode, env!("CARGO_PKG_VERSION"), &evidence));
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_status_line(format!("opened a device report for {name}").into());
            }
        });
    });

    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_check_device(move |id, dialect, pid, name| {
            if let Some(app) = w.upgrade() {
                start_device_check(&app, &id, &dialect, &pid, &name);
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<DeviceActions>().on_retry_adoption(move |dialect, pid_hex| {
            let Some(app) = w.upgrade() else { return };
            let Ok(pid) = u16::from_str_radix(pid_hex.as_str(), 16) else { return };
            sh.borrow_mut().rt.retry_adoption(dialect.as_str(), pid);
            app.global::<State>().set_status_line("asking it again".into());
            request_device_scan();
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_check_copy(move || {
            let Some(app) = w.upgrade() else { return };
            let text = open_check(&app.global::<State>()).map(|(_, _, c)| c.text);
            let said = match text {
                Some(t) if !cfg!(test) && neuron::pocket::copy_text(&t) => "copied",
                Some(_) => "the clipboard was busy",
                None => "nothing to copy yet",
            };
            app.global::<State>().set_check_said(said.into());
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_check_report(move |name, mode| {
            let Some(app) = w.upgrade() else { return };
            let evidence = open_check(&app.global::<State>()).map_or_else(
                || neuron::report::DeviceEvidence::for_name(&name),
                |(dialect, pid, c)| c.evidence(&dialect, pid),
            );
            open_external(&neuron::report::device_report_url_with(&name, &mode, env!("CARGO_PKG_VERSION"), &evidence));
            app.global::<State>().set_check_said("opened a report with this check".into());
        });
    });

    // PURGE SYNAPSE — stop Razer's respawning services then terminate every Synapse process. Razer
    // services run as SYSTEM, so an unelevated app relaunches itself via UAC; either way we report
    // what happened to the dedicated status line under the button.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_purge_synapse(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_host_wyvrn_preview_missing() {
                    let msg = "preview mode — exit preview to stop real Razer software";
                    st.set_purge_status(msg.into());
                    st.set_status_line(msg.into());
                    return;
                }
                #[cfg(windows)]
                {
                    use crate::purge::Outcome;
                    let msg = match crate::purge::request() {
                        Outcome::Done { killed, stopped, demoted }
                            if killed == 0 && stopped == 0 && demoted == 0 =>
                        {
                            crate::host::request_synapse_recheck();
                            "no Synapse left — already clean".to_string()
                        }
                        Outcome::Done { killed, stopped, demoted } => {
                            crate::host::request_synapse_recheck();
                            format!("purged Synapse — set {demoted} service(s) to manual + stopped {stopped}, killed {killed} process(es)")
                        }
                        Outcome::Elevating => {
                            crate::host::request_synapse_recheck();
                            "requesting admin to purge SYSTEM services… (approve the UAC prompt)".to_string()
                        }
                        Outcome::Failed(why) => why.to_string(),
                    };
                    st.set_purge_status(msg.clone().into());
                    st.set_status_line(msg.into());
                }
                #[cfg(not(windows))]
                {
                    st.set_purge_status("Synapse purge is Windows-only".into());
                }
            }
        });
    });

    // ── Lighting ─────────────────────────────────────────────────────────
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_color_changed(move |hex| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                match Rgb::parse(hex.as_str()) {
                    Some(c) => {
                        st.set_light_color_valid(true);
                        st.set_brush_color(rgb_to_color(c));
                        // live colour: if THIS effect is on the device and takes a colour,
                        // re-apply so the edit is the readout (no silent stale device colour).
                        let sel = st.get_selected_effect();
                        let applied = st.get_applied_effect();
                        if sel >= 0
                            && sel == applied
                            && !st.get_writes_paused()
                        {
                            let uses = st
                                .get_effects()
                                .row_data(sel as usize)
                                .is_some_and(|e| e.uses_color);
                            if uses {
                                st.invoke_apply_effect(sel);
                            }
                        }
                    }
                    None => st.set_light_color_valid(false),
                }
            }
        });
    });
    bind(app, &shared, |app, sh| {
        type EffectGenKey = (u16, String, String);

        struct PendingEffectWait {
            target: runtime::DeviceTarget,
            name: String,
            col: neuron::lighting::Rgb,
            idx: i32,
            tokens: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>,
            deadline: std::time::Instant,
            w: slint::Weak<AppWindow>,
            gen: u64,
        }

        struct EffectWaitState {
            pending: std::collections::HashMap<EffectGenKey, PendingEffectWait>,
            started: bool,
        }

        static EFFECT_GENS: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<EffectGenKey, u64>>,
        > = std::sync::OnceLock::new();
        static EFFECT_WAITER: std::sync::OnceLock<(
            std::sync::Mutex<EffectWaitState>,
            std::sync::Condvar,
        )> = std::sync::OnceLock::new();

        fn is_latest_effect(k: &EffectGenKey, g: u64) -> bool {
            EFFECT_GENS.get().is_some_and(|m| {
                m.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(k)
                    .copied()
                    == Some(g)
            })
        }

        fn submit_effect_now(
            target: runtime::DeviceTarget,
            name: String,
            col: neuron::lighting::Rgb,
            idx: i32,
            w_done: slint::Weak<AppWindow>,
            gen_key: EffectGenKey,
            gen: u64,
        ) -> Result<(), String> {
            let applied = target.clone();
            let io_key = target.io_key(runtime::OpKind::ApplyEffect);
            runtime::submit_device_io_keyed(
                Some(io_key),
                move || runtime::apply_effect_target(&target, &name, col),
                move |result| {
                    if !is_latest_effect(&gen_key, gen) {
                        return;
                    }
                    if let Some(app) = w_done.upgrade() {
                        let st = app.global::<State>();
                        let (msg, ok) = result.unwrap_or_else(|e| (e.into(), false));
                        // the accent marks what the device is ACTUALLY running — only on success.
                        if ok
                            && UI_SHARED.with(|s| {
                                s.borrow()
                                    .as_ref()
                                    .is_some_and(|sh| applied.is_selected_in(&sh.borrow().rt))
                            })
                        {
                            st.set_applied_effect(idx);
                        }
                        st.set_status_line(msg.into());
                    }
                },
            )
        }

        // Single persistent coalescing waiter thread for slow-path lighting handoffs: rapid effect
        // clicks overwrite the board's pending entry in place so live thread count is bounded to 1.
        fn effect_wait_loop() {
            let Some((lock, cv)) = EFFECT_WAITER.get() else { return };
            loop {
                let mut ready: Vec<(EffectGenKey, PendingEffectWait)> = Vec::new();
                let mut timed_out: Vec<(EffectGenKey, PendingEffectWait)> = Vec::new();
                let has_remaining = {
                    let mut st = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    while st.pending.is_empty() {
                        st = cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    let now = std::time::Instant::now();
                    let keys: Vec<EffectGenKey> = st.pending.keys().cloned().collect();
                    for k in keys {
                        let state = st.pending.get(&k).map(|p| {
                            let done = p
                                .tokens
                                .iter()
                                .all(|d| d.load(std::sync::atomic::Ordering::Acquire));
                            (done, now >= p.deadline)
                        });
                        match state {
                            Some((true, _)) => {
                                if let Some(p) = st.pending.remove(&k) {
                                    ready.push((k, p));
                                }
                            }
                            Some((false, true)) => {
                                if let Some(p) = st.pending.remove(&k) {
                                    timed_out.push((k, p));
                                }
                            }
                            _ => {}
                        }
                    }
                    !st.pending.is_empty()
                };

                for (k, p) in ready {
                    if !is_latest_effect(&k, p.gen) {
                        continue;
                    }
                    if let Err(e) = submit_effect_now(
                        p.target,
                        p.name,
                        p.col,
                        p.idx,
                        p.w.clone(),
                        k.clone(),
                        p.gen,
                    ) {
                        if is_latest_effect(&k, p.gen) {
                            let w_err = p.w;
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = w_err.upgrade() {
                                    app.global::<State>().set_status_line(e.into());
                                }
                            });
                        }
                    }
                }

                for (k, p) in timed_out {
                    if is_latest_effect(&k, p.gen) {
                        let w_err = p.w;
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = w_err.upgrade() {
                                app.global::<State>().set_status_line(
                                    "timed out waiting for previous lighting animation to stop"
                                        .into(),
                                );
                            }
                        });
                    }
                }

                if has_remaining {
                    let st = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !st.pending.is_empty() {
                        let _ = cv.wait_timeout(st, std::time::Duration::from_millis(5));
                    }
                }
            }
        }

        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_effect(move |idx| {
            let Some(app) = w.upgrade() else { return };
            use slint::Model;
            let st = app.global::<State>();
            // the global write kill-switch gates effect application too (it was a partial lie —
            // animate/push were gated but selecting a chip still wrote to the device).
            if st.get_writes_paused() || neuron::writes::writes_paused() {
                st.set_status_line("writes paused — effect not applied".into());
                return;
            }
            if !st.get_light_color_valid() {
                st.set_status_line(
                    "colour must be hex like 4af2b0 — using last valid swatch".into(),
                );
            }
            let col = brush(&app);
            let persist = st.get_persist_to_onboard();
            let model_name = usize::try_from(idx)
                .ok()
                .and_then(|i| st.get_effects().row_data(i))
                .map(|e| e.name.to_string());
            let (target, name, tokens) = {
                let mut s = sh.borrow_mut();
                s.rt.persist = persist;
                let name = model_name
                    .or_else(|| s.rt.effects().get(idx as usize).map(|e| e.0.clone()));
                let target = s.rt.target();
                let tokens = if name.is_some() {
                    s.rt.stop_animation(target.pid, &target.unit);
                    s.rt.lighting_stop_tokens_for(&target.unit)
                } else {
                    Vec::new()
                };
                (target, name, tokens)
            };
            let Some(name) = name else {
                st.set_status_line("no effect".into());
                return;
            };
            let gen_key: EffectGenKey = (target.pid, target.unit.clone(), target.dialect.clone());
            let gen = {
                let mut map = EFFECT_GENS
                    .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if map.len() >= 64 && !map.contains_key(&gen_key) {
                    map.clear();
                }
                let next = map.get(&gen_key).copied().unwrap_or(0).wrapping_add(1);
                map.insert(gen_key.clone(), next);
                next
            };
            // Fast path: no active retiring animation thread — submit directly without stalling or spawning.
            if tokens
                .iter()
                .all(|done| done.load(std::sync::atomic::Ordering::Acquire))
            {
                if let Err(e) = submit_effect_now(target, name, col, idx, w.clone(), gen_key, gen) {
                    st.set_status_line(e.into());
                }
                return;
            }
            // Slow path: hand off to the single persistent `neuron-effect-wait` thread so rapid
            // clicks coalesce per board without spawning extra threads or stalling `neuron-device-io`.
            let (lock, cv) = EFFECT_WAITER.get_or_init(|| {
                (
                    std::sync::Mutex::new(EffectWaitState {
                        pending: std::collections::HashMap::new(),
                        started: false,
                    }),
                    std::sync::Condvar::new(),
                )
            });
            let mut wait_st = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !wait_st.started {
                if crate::worker::spawn_detached("neuron-effect-wait", effect_wait_loop) {
                    wait_st.started = true;
                } else {
                    drop(wait_st);
                    st.set_status_line("couldn't start lighting handoff worker".into());
                    return;
                }
            }
            if wait_st.pending.len() >= 64 && !wait_st.pending.contains_key(&gen_key) {
                wait_st.pending.clear();
            }
            wait_st.pending.insert(
                gen_key,
                PendingEffectWait {
                    target,
                    name,
                    col,
                    idx,
                    tokens,
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(3),
                    w: w.clone(),
                    gen,
                },
            );
            cv.notify_one();
        });
    });
    bind(app, &shared, |app, sh| {
        static FAN_RPM_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_fan_rpm(move |rpm| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let target_rpm = (rpm.round() as i32).clamp(500, 3200) as u16;
            let target = sh.borrow().rt.target();
            let target_check = target.clone();
            let gen = FAN_RPM_GEN
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                .wrapping_add(1);
            let key = target.io_key(runtime::OpKind::Fan);
            let w2 = w.clone();
            if let Err(e) = runtime::submit_device_io_keyed(
                Some(key),
                move || runtime::apply_fan_rpm_target(&target, target_rpm),
                move |res| {
                    if FAN_RPM_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    if let Some(app) = w2.upgrade() {
                        if !with_shared_ret(|sh| target_check.is_selected_in(&sh.borrow().rt)).unwrap_or(false) {
                            return;
                        }
                        let st = app.global::<State>();
                        let (msg, applied) = res.unwrap_or_else(|e| (e.into(), None));
                        if let Some(v) = applied {
                            st.set_fan_rpm(f32::from(v));
                        }
                        st.set_fan_status(msg.clone().into());
                        st.set_status_line(msg.into());
                    }
                },
            ) {
                st.set_fan_status(e.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_fan_off(move || {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let target = sh.borrow().rt.target();
            let key = target.io_key(runtime::OpKind::Fan);
            let w2 = w.clone();
            if let Err(e) = runtime::submit_device_io_keyed(
                Some(key),
                move || runtime::apply_fan_off_target(&target),
                move |res| {
                    if let Some(app) = w2.upgrade() {
                        let st = app.global::<State>();
                        let msg = res.unwrap_or_else(Into::into);
                        st.set_fan_status(msg.clone().into());
                        st.set_status_line(msg.into());
                    }
                },
            ) {
                st.set_fan_status(e.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_stop_animation(move || {
            if let Some(app) = w.upgrade() {
                let (pid, unit) = {
                    let s = sh.borrow();
                    (s.rt.selected_pid, s.rt.selected_unit.clone())
                };
                sh.borrow_mut().rt.stop_animation(pid, &unit);
                let st = app.global::<State>();
                st.set_applied_effect(-1);
                st.set_status_line("animation stopped".into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_preview_tick(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let (rows, cols) = (st.get_grid_rows(), st.get_grid_cols());
                // the BRUSH owns the grid (the per-LED editor) — don't fight it.
                if st.get_light_brush_on() || rows <= 0 || cols <= 0 {
                    return;
                }
                refresh_live_base(&app, &sh);
                request_light_render(&app, &sh);
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_paint_cell(move |idx| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let model = st.get_grid_px();
                if let Some(vm) = model.as_any().downcast_ref::<VecModel<slint::Color>>() {
                    if (idx as usize) < vm.row_count() {
                        vm.set_row_data(idx as usize, st.get_brush_color());
                    }
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_erase_cell(move |idx| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let model = st.get_grid_px();
                if let Some(vm) = model.as_any().downcast_ref::<VecModel<slint::Color>>() {
                    if (idx as usize) < vm.row_count() {
                        vm.set_row_data(idx as usize, GRID_OFF);
                    }
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_clear_grid(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let n = st.get_grid_px().row_count();
                st.set_grid_px(ModelRc::new(VecModel::from(vec![GRID_OFF; n])));
                st.set_status_line("frame cleared".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_fill_grid(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let n = st.get_grid_px().row_count();
                let c = st.get_brush_color();
                st.set_grid_px(ModelRc::new(VecModel::from(vec![c; n])));
                st.set_status_line("frame filled with the brush colour".into());
            }
        });
    });
    // ── Lighting COMPOSITOR — fps / import (the layer stack is edited via the unified surface + the
    // spectrum editor below, and AUTO-STREAMS on every edit: `refresh_layers` → `schedule_lighting_apply`
    // debounce-restreams the current stack, so there is no manual apply/stop transport. Auto-apply
    // supersedes the old "apply live"/"restart" button; the global writes-pause gate is the one deliberate
    // "stop writing" (a page-local stop would just be undone by the next edit). fps stays special — it
    // re-paces the RUNNING stream in place, no restart, so it doesn't route through auto-apply, below) ──
    bind(app, &shared, |app, sh| {
        {
            let w = app.as_weak();
            let sh = sh.clone();
            // STREAM RATE: re-pace the live effect AND its on-screen preview together off ONE source —
            // the shared `light_fps` atomic. Writing it reaches a RUNNING worker (it re-reads fps each
            // frame) so a streaming composite re-paces immediately (no restart), AND it's the value the
            // preview loop reads, so the mirror keeps pace too. The Slint property is only a DISPLAY echo
            // (reflecting the 1–30 clamp back to the slider), never a source. Vitals now streams like any
            // effect, so the rate applies to it as well. Clamped to the slider's 1–30 (= `animate`'s).
            app.global::<State>().on_set_light_fps(move |v| {
                if let Some(app) = w.upgrade() {
                    let fps = (v.round() as i64).clamp(1, 30) as u32;
                    {
                        let s = sh.borrow();
                        // the single in-memory source of truth: the preview reads it, new streams seed it.
                        s.rt
                            .light_fps
                            .store(fps, std::sync::atomic::Ordering::Relaxed);
                        // re-pace ONLY the selected board's live stream — others keep their own fps.
                        let (pid, unit) = (s.rt.selected_pid, s.rt.selected_unit.clone());
                        s.rt.set_anim_fps(pid, &unit, fps);
                    }
                    // display echo only — reflect the clamped value back to the slider.
                    app.global::<State>().set_light_fps(fps as f32);
                    // persist the user's fps pick for this board (debounced; restored on relaunch).
                    save_lighting(&sh);
                }
            });
        }
        // import a Synapse .ChromaEffects / .synapse3 export straight into the studio: a lossless
        // per-LED static frame lands on the PAINT canvas (push to apply); a basic named effect lands
        // as a compositor layer. We HAVE Synapse's format — so loading the user's own theme is one click.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_import_light_file(move || {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_status_line("opening file picker…".into());
                    let sh = sh.clone();
                    crate::filedlg::pick_synapse_export(&app, move |app, path| {
                        if path.is_empty() {
                            app.global::<State>().set_status_line("no file selected".into());
                            return;
                        }
                        import_lighting_file(app, &sh, path);
                    });
                }
            });
        }
        // SAVE the live stack as a USER EFFECT — the same stack `neuron light effect save` persists,
        // through the same store, so a GUI-built look and a CLI-built one are indistinguishable on disk.
        // A failure is reported as one: the status line never claims a save that did not land.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_save_user_effect(move |name| {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    let name = name.trim().to_string();
                    if name.is_empty() {
                        st.set_status_line("name the effect before saving it".into());
                        return;
                    }
                    let stack = sh.borrow().light_layers.clone();
                    if stack.is_empty() {
                        st.set_status_line("nothing to save — pick an effect first".into());
                        return;
                    }
                    // Refuse a stack that wouldn't render, the same gate `neuron light effect save`
                    // applies — a saved effect is a look you'd want back exactly as it was.
                    let issues = neuron::layers::check_stack(&stack);
                    if neuron::authoring::has_errors(&issues) {
                        st.set_status_line(
                            issues.iter().map(|i| i.message.as_str()).collect::<Vec<_>>().join("; ").into(),
                        );
                        return;
                    }
                    let weak = app.as_weak();
                    let layers = stack.len();
                    let saved_name = name.clone();
                    let target = (sh.borrow().rt.selected_pid, sh.borrow().rt.selected_unit.clone(), sh.borrow().layers_rev);
                    let accepted = crate::light_metadata::submit(
                        move || neuron::user_effects::save(&saved_name, &[], &stack)
                            .map(|saved| (saved, crate::light_metadata::catalog_fresh())),
                        move |result| {
                            let Some(app) = weak.upgrade() else { return; };
                            let st = app.global::<State>();
                            match result {
                                Ok((saved, catalog)) => {
                                    install_saved_catalog(&app, catalog);
                                    UI_SHARED.with(|s| {
                                        if let Some(sh) = s.borrow().as_ref() {
                                            let current = sh.borrow();
                                            if (current.rt.selected_pid, current.rt.selected_unit.clone(), current.layers_rev) == target {
                                                st.set_light_user_effect(saved.slug.clone().into());
                                                st.set_light_effect_name(name.clone().into());
                                            }
                                        }
                                    });
                                    st.set_status_line(if saved.replaced {
                                        format!("replaced '{name}' ({layers} layers)").into()
                                    } else { format!("saved '{name}' as {} ({layers} layers)", saved.slug).into() });
                                }
                                Err(e) => st.set_status_line(format!("save failed: {e}").into()),
                            }
                        },
                    );
                    if let Err(e) = accepted { st.set_status_line(format!("save not accepted: {e}").into()); }
                }
            });
        }
        // DELETE a saved effect by slug. Refuses nothing here: the ✕ is a deliberate act on one tile.
        {
            let w = app.as_weak();
            app.global::<State>().on_delete_user_effect(move |slug| {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    let weak = app.as_weak();
                    // the shelf's tiles carry their slug behind USER_TILE_PREFIX
                    let slug = slug.trim();
                    let slug = slug.strip_prefix(USER_TILE_PREFIX).unwrap_or(slug).to_string();
                    let deleting = slug.clone();
                    let accepted = crate::light_metadata::submit(
                        move || neuron::user_effects::delete(&deleting)
                            .map(|()| crate::light_metadata::catalog_fresh()),
                        move |result| {
                            let Some(app) = weak.upgrade() else { return; };
                            let st = app.global::<State>();
                            match result {
                                Ok(catalog) => {
                                    install_saved_catalog(&app, catalog);
                                    if st.get_light_user_effect().as_str() == slug { st.set_light_user_effect("".into()); }
                                    st.set_status_line(format!("deleted {slug}").into());
                                }
                                Err(e) => st.set_status_line(format!("delete failed: {e}").into()),
                            }
                        },
                    );
                    if let Err(e) = accepted { st.set_status_line(format!("delete not accepted: {e}").into()); }
                }
            });
        }
        // SHARE a saved effect: a link goes on the clipboard, ready to paste into a chat.
        {
            let w = app.as_weak();
            app.global::<State>().on_share_user_effect(move |tile| {
                let Some(app) = w.upgrade() else { return };
                let slug = tile.trim();
                let slug = slug.strip_prefix(USER_TILE_PREFIX).unwrap_or(slug);
                match neuron::user_effects::load(slug) {
                    Ok(effect) => {
                        let copied = library::copy_share(&app, &neuron::share::Share {
                            creation: neuron::share::Creation::Effect(effect),
                            credit: None,
                            note: None,
                        }, true);
                        if copied {
                            // the tile answers where it was clicked
                            app.global::<State>().set_share_copied(tile.clone());
                        }
                    }
                    Err(e) => app.global::<State>().set_status_line(format!("couldn't share: {e}").into()),
                }
            });
        }
        // PASTE a share: read clipboard + decode + plan off the UI thread.
        {
            let w = app.as_weak();
            app.global::<State>().on_paste_share(move || {
                let Some(app) = w.upgrade() else { return };
                let weak = app.as_weak();
                let accepted = crate::light_metadata::submit(
                    || {
                        let Some(text) = neuron::pocket::clipboard_text_within(SHARE_CLIPBOARD_BYTES) else {
                            return Ok(None);
                        };
                        let share = neuron::share::decode(&text).map_err(|e| e.to_string())?;
                        Ok(Some(prepare_received_share(share)))
                    },
                    move |result: Result<Option<PreparedShare>, String>| {
                        let Some(app) = weak.upgrade() else { return };
                        let st = app.global::<State>();
                        match result {
                            Ok(Some(prepared)) => {
                                st.invoke_goto_page(1);
                                show_prepared_share(&app, prepared);
                            }
                            Ok(None) => {
                                st.set_status_line("the clipboard has no text: copy a share code first".into());
                            }
                            Err(e) => st.set_status_line(e.into()),
                        }
                    },
                );
                if let Err(e) = accepted {
                    app.global::<State>().set_status_line(format!("paste not accepted: {e}").into());
                }
            });
        }
        // OPEN a share file: the same strip as a pasted code. Read off the UI thread, bounded.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_open_share_file(move || {
                let Some(app) = w.upgrade() else { return };
                let sh = sh.clone();
                crate::filedlg::pick_share_file(&app, move |app, path| {
                    let st = app.global::<State>();
                    if path.is_empty() {
                        return;
                    }
                    // a Synapse/Chroma export is a look coming in too: it goes to the import
                    let ext = std::path::Path::new(&path).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                    if ext == "chromaeffects" || ext == "synapse3" {
                        import_lighting_file(app, &sh, path);
                        return;
                    }
                    let weak = app.as_weak();
                    let accepted = crate::light_metadata::submit(
                        move || {
                            let file = std::fs::File::open(&path).map_err(|e| format!("{path}: {e}"))?;
                            let text = neuron::share::read_text(file).map_err(|e| format!("{path}: {e}"))?;
                            let share = neuron::share::decode(&text).map_err(|e| e.to_string())?;
                            Ok::<_, String>(prepare_received_share(share))
                        },
                        move |result| {
                            let Some(app) = weak.upgrade() else { return };
                            let st = app.global::<State>();
                            match result {
                                Ok(prepared) => show_prepared_share(&app, prepared),
                                Err(e) => st.set_status_line(e.into()),
                            }
                        },
                    );
                    if let Err(e) = accepted { st.set_status_line(format!("open not accepted: {e}").into()); }
                });
            });
        }
        // KEEP the received effect: a new saved effect, never on top of one (see neuron::share::keep).
        {
            let w = app.as_weak();
            app.global::<State>().on_keep_received_share(move || {
                let Some(app) = w.upgrade() else { return };
                let st = app.global::<State>();
                let Some(ReceivedShare { id, share }) = RECEIVED_SHARE.with(|r| r.borrow().clone()) else { return };
                let effect = matches!(share.creation, neuron::share::Creation::Effect(_));
                let weak = app.as_weak();
                let accepted = crate::light_metadata::submit(
                    move || neuron::share::keep(&share, None)
                        .map_err(|e| e.to_string())
                        .map(|kept| (kept, crate::light_metadata::catalog_fresh())),
                    move |result| {
                        let Some(app) = weak.upgrade() else { return; };
                        let st = app.global::<State>();
                        match result {
                            Ok((kept, catalog)) => {
                                install_saved_catalog(&app, catalog);
                                library::refresh_palettes(&app);
                                let line = match kept {
                                    neuron::share::Kept::Saved { name, .. } => format!("kept '{name}'"),
                                    neuron::share::Kept::AlreadySaved { slug } if effect => format!("already kept, as '{}'", saved_name(&slug)),
                                    neuron::share::Kept::AlreadySaved { slug } => format!("already kept, as '{slug}'"),
                                };
                                // the strip may have moved on to another share, or closed, meanwhile
                                let still = st.get_share_received()
                                    && RECEIVED_SHARE.with(|r| r.borrow().as_ref().is_some_and(|s| s.id == id));
                                if still {
                                    // kept while trying: the look stays on the board, it's yours now
                                    library::settle_try(&app);
                                    // the tried look is the saved one now
                                    if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                                        save_lighting(&sh);
                                    }
                                    st.set_share_received_kept(true);
                                    st.set_share_received_plan(line.clone().into());
                                }
                                st.set_status_line(line.into());
                            }
                            Err(e) => st.set_status_line(e.into()),
                        }
                    },
                );
                if let Err(e) = accepted { st.set_status_line(format!("keep not accepted: {e}").into()); }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_dismiss_received_share(move || {
                RECEIVED_SHARE.with(|r| *r.borrow_mut() = None);
                if let Some(app) = w.upgrade() {
                    // a look still on trial goes back; anything changed since stays
                    library::end_try(&app, &sh);
                    app.global::<State>().set_share_received(false);
                }
            });
        }
    });

    // ── Lighting UNIFIED SURFACE — tile pick · auto-rendered params · stack · brush ──
    bind(app, &shared, |app, sh| {
        // pick-tile(slug): the ONE gesture for every tile — effects AND the vitals readout alike, now
        // that vitals is just a preset. A tile becomes the one active effect (replacing the selected
        // layer when a stack exists, else a fresh single layer), landing in the SAME stack path.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_pick_tile(move |slug| {
                if let Some(app) = w.upgrade() {
                    sh.borrow_mut().light_transition = neuron::pattern::TransitionHint::Switch;
                    let slug = slug.to_string();
                    // A SAVED EFFECT is a whole look, not a re-skin: picking one replaces the ENTIRE
                    // stack with the layers it was saved with (that's what "the effect I made" means),
                    // and names the loaded effect so its tile lights. A built-in preset keeps the
                    // re-skin path below unchanged.
                    if let Some(effect_slug) = slug.strip_prefix(USER_TILE_PREFIX) {
                        match LIGHT_PREVIEW.with(|p| p.borrow().saved.iter().find(|(slug, _)| slug == effect_slug)
                            .map(|(_, effect)| effect.clone()).ok_or_else(|| "saved effect is no longer in the catalog".to_string())) {
                            Ok(effect) => {
                                {
                                    let mut s = sh.borrow_mut();
                                    if !neuron::pattern::same_scene_contents(&s.light_layers, &effect.layers) {
                                        match neuron::layers::instantiate(&s.light_layers, &effect.layers) {
                                            Ok(layers) => s.light_layers = layers,
                                            Err(error) => { app.global::<State>().set_status_line(error.into()); return; }
                                        }
                                    }
                                    s.selected_layer = s.light_layers.len().saturating_sub(1);
                                    s.active_frame = 0;
                                    s.layers_rev += 1;
                                }
                                refresh_layers(&app, &sh);
                                refresh_user_effect_tiles(&app, &sh);
                                flush_lighting_save();
                                app.global::<State>().set_light_user_effect(effect_slug.into());
                                app.global::<State>().set_light_effect_name(effect.name.clone().into());
                                app.global::<State>()
                                    .set_status_line(format!("lighting → {}", effect.name).into());
                            }
                            Err(e) => app
                                .global::<State>()
                                .set_status_line(format!("no saved effect '{effect_slug}': {e}").into()),
                        }
                        return;
                    }
                    app.global::<State>().set_light_user_effect("".into());
                    // build the layer this PRESET describes (pattern + its params + spectrum) and pour it
                    // into the stack. Vitals is just another preset now — no data-mode fork.
                    let readout = {
                        let mut s = sh.borrow_mut();
                        let layer = PAIR_PICK
                            .take()
                            .and_then(|i| {
                                let p = neuron::pairing::pairings_for(&slug).into_iter().nth(i)?;
                                neuron::pairing::pairing_layer(&slug, &p)
                            })
                            .unwrap_or_else(|| preset_layer(&slug));
                        if s.light_layers.is_empty() {
                            // single-effect default — no layer ceremony.
                            s.light_layers.push(layer);
                            s.selected_layer = 0;
                        } else {
                            // replace the ACTIVE (selected) layer's pattern/params/spectrum, keeping its
                            // spatial REGION + enabled (the look changes, the placement stays — picking a
                            // tile re-skins the layer you're editing). BLEND is normally preserved too, but
                            // a READOUT (vitals, on-air) overlay DEPENDS on its Cut blend to show the effect
                            // through its idle cells — so a readout pick adopts the PRESET's blend instead
                            // of the layer's old one (a non-readout pick keeps preserving the current blend).
                            let sel = s.selected_layer.min(s.light_layers.len() - 1);
                            let region = s.light_layers[sel].region.clone();
                            let enabled = s.light_layers[sel].enabled;
                            let blend = if neuron::pattern::pattern_is_readout(&layer.pattern) {
                                layer.blend
                            } else {
                                s.light_layers[sel].blend
                            };
                            s.light_layers[sel] = neuron::pattern::LayerDef {
                                id: s.light_layers[sel].id,
                                opacity: s.light_layers[sel].opacity,
                                region,
                                blend,
                                enabled,
                                ..layer
                            };
                            s.selected_layer = sel;
                        }
                        s.active_frame = 0;
                        s.layers_rev += 1;
                        let sel = s.selected_layer;
                        s.light_layers
                            .get(sel)
                            .is_some_and(|l| neuron::pattern::pattern_is_readout(&l.pattern))
                    };
                    // a READOUT (vitals) layer needs live source data to show anything — kick a prompt,
                    // forced publish so the preview lights at once instead of waiting for the heartbeat.
                    if readout {
                        sh.borrow().rt.pump_vitals(true);
                    }
                    refresh_layers(&app, &sh);
                    // structural change (a tile pick) — persist NOW, not 400ms later, so it survives an
                    // immediate quit-and-relaunch (the debounce alone could strand it).
                    flush_lighting_save();
                    app.global::<State>()
                        .set_status_line(format!("lighting → {slug}").into());
                }
            });
        }
        // pick-pair(slug, gradient): the tile pick, with the gradient swapped in — same path, same stack.
        {
            let w = app.as_weak();
            app.global::<State>().on_pick_pair(move |slug, pair| {
                if let Some(app) = w.upgrade() {
                    PAIR_PICK.set(Some(pair.max(0) as usize));
                    app.global::<State>().invoke_pick_tile(slug);
                    PAIR_PICK.set(None);
                }
            });
        }
        // a RANGE knob (speed/density/fade) → write the matching layer field on the active layer
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_param_range(move |key, v| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            // a continuous knob writes straight into the pattern's param bag (keyed by the
                            // schema's stable key — speed/density/fade/sensitivity/…); the pattern clamps.
                            d.params.set(key.as_str(), v);
                        }
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        // an ENUM knob (direction/mode/source/flow) → write the matching layer field as its numeric
        // index. A fresh apply rebuilds the compositor; the meter's new source flows to the shared
        // `audio_spectrum` analyser (and its `audio_level` fallback), which re-points to the new
        // endpoint on the next `ensure` (no stale per-generator handle — the generator holds no
        // audio handle of its own).
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_param_enum(move |key, i| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            // an enum knob stores its chosen INDEX (direction/mode/source/…) in the param
                            // bag as a whole number; the pattern reads it back with `Params::u8`.
                            d.params.set(key.as_str(), i.max(0) as f32);
                        }
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        // a TOGGLE knob → write the matching bool field on the active layer. Today the only Toggle in
        // the schema is reactive's `glow` (light a pressed key's neighbour ring); the dispatch is keyed
        // so adding another toggle is pure data — a new `key` arm here + a `LayerDef` bool field.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_param_toggle(move |key, on| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            // a toggle writes 0/1 into the param bag (e.g. ignite's `glow`); the pattern
                            // reads it back with `Params::bool`.
                            d.params.set(key.as_str(), if on { 1.0 } else { 0.0 });
                        }
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_boost_param_preview(move |key, active| {
                let changed = LIGHT_PREVIEW.with(|p| {
                    let mut p = p.borrow_mut();
                    if active { p.boosted_params.insert(key.to_string()) } else { p.boosted_params.remove(key.as_str()) }
                });
                if changed {
                    if let Some(app) = w.upgrade() {
                        request_light_render(&app, &sh);
                    }
                }
            });
        }
        // ── SPECTRUM editor: the active layer's COLOUR program (gradient stops + motion + sequence) ──
        // Every callback mutates the active layer's spectrum (its ACTIVE frame's palette), then
        // `refresh_layers` re-projects it back into the State surface (so the strip/motion/timeline
        // stay in lockstep) + persists. The gradient strip:
        {
            let w = app.as_weak();
            let sh = sh.clone();
            colorsense::install(app, &sh);
            stacksense::install(app, &sh);
            library::install(app, &sh);
            app.global::<State>().on_set_stop_color(move |idx, hex| {
                if let (Some(app), Some(c)) = (w.upgrade(), Rgb::parse(hex.as_str())) {
                    colorsense::note_edit(&app, &sh, idx.max(0) as usize);
                    edit_active_palette(&app, &sh, |pal| pal.set_stop_color(idx.max(0) as usize, c));
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_add_stop(move |at| {
                if let Some(app) = w.upgrade() {
                    // insert RELATIVE to the current selection, NOT blindly at the `at` the (dumb) call
                    // site passes: the midpoint between the selected stop and its RIGHT neighbour (or its
                    // LEFT neighbour when the selection is last). Blindly inserting at 0.5 stacked
                    // duplicate stops that became unreachable by the nearest-handle hit-test; a relative
                    // midpoint means repeated adds always yield a distinct, grabbable handle.
                    let target = {
                        let s = sh.borrow();
                        let sel = s.selected_layer;
                        let fr = s.active_frame;
                        let sel_stop = app.global::<State>().get_light_sel_stop().max(0) as usize;
                        s.light_layers
                            .get(sel)
                            .and_then(|d| {
                                let fr = fr.min(d.spectrum.seq.len().saturating_sub(1));
                                d.spectrum.seq.get(fr).map(|frame| {
                                    let stops = &frame.palette.stops;
                                    if stops.is_empty() {
                                        return at.clamp(0.0, 1.0);
                                    }
                                    let p = stops[sel_stop.min(stops.len() - 1)].at;
                                    // nearest neighbour on each side, by POSITION (order-independent)
                                    let right = stops
                                        .iter()
                                        .map(|s| s.at)
                                        .filter(|&a| a > p)
                                        .fold(f32::INFINITY, f32::min);
                                    let left = stops
                                        .iter()
                                        .map(|s| s.at)
                                        .filter(|&a| a < p)
                                        .fold(f32::NEG_INFINITY, f32::max);
                                    let t = if right.is_finite() {
                                        f32::midpoint(p, right)
                                    } else if left.is_finite() {
                                        f32::midpoint(p, left)
                                    } else if p <= 0.5 {
                                        f32::midpoint(p, 1.0) // a lone stop: open room toward the right end
                                    } else {
                                        p / 2.0 // …or toward the left when it sits past centre
                                    };
                                    t.clamp(0.0, 1.0)
                                })
                            })
                            .unwrap_or_else(|| at.clamp(0.0, 1.0))
                    };
                    // insert the stop, capturing the index it sorted into…
                    let mut inserted = 0usize;
                    edit_active_palette(&app, &sh, |pal| {
                        inserted = pal.add_stop(target);
                    });
                    // …then SELECT it (after refresh_layers rebuilt light-stops), delivering the
                    // documented "add a stop, select it" contract: the prism now edits the NEW stop,
                    // not whatever was selected before the insert sorted into the gradient.
                    app.global::<State>().set_light_sel_stop(inserted as i32);
                    colorsense::note_added(&app, &sh, inserted);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_remove_stop(move |idx| {
                if let Some(app) = w.upgrade() {
                    edit_active_palette(&app, &sh, |pal| pal.remove_stop(idx.max(0) as usize));
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_move_stop(move |idx, at| {
                if let Some(app) = w.upgrade() {
                    let mut moved = idx.max(0) as usize;
                    edit_active_palette(&app, &sh, |pal| {
                        moved = pal.move_stop(idx.max(0) as usize, at);
                    });
                    // keep the cursor ON the dragged stop across the re-sort — without this, a drag
                    // that crossed a neighbour silently swapped which stop the gesture (and the
                    // prism) was editing.
                    app.global::<State>().set_light_sel_stop(moved as i32);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            // The strip's PRESS gesture — grab-or-add, hit-tested HERE rather than by per-handle
            // touch areas in Slint: every stop edit rebuilds the stops model, and a touch area
            // living inside that rebuilt `for` dies mid-drag (the old one-millimetre-per-grab
            // jank). The strip's single touch area survives every rebuild; this decides what the
            // press meant. Grabbing an existing stop is a pure SELECT (no layer write, no save
            // debounce); pressing open track inserts a stop there — and either way the stop is
            // selected, so the drag that follows slides it smoothly full-width.
            app.global::<State>().on_strip_press(move |at| {
                if let Some(app) = w.upgrade() {
                    // grab radius ≈ the handle's own visual half-width on the rendered strip
                    const GRAB: f32 = 0.04;
                    let at = at.clamp(0.0, 1.0);
                    let hit: Option<usize> = {
                        let s = sh.borrow();
                        let sel = s.selected_layer;
                        let fr = s.active_frame;
                        s.light_layers.get(sel).and_then(|d| {
                            let fr = fr.min(d.spectrum.seq.len().saturating_sub(1));
                            d.spectrum.seq.get(fr).and_then(|frame| {
                                frame
                                    .palette
                                    .stops
                                    .iter()
                                    .enumerate()
                                    .map(|(i, st)| (i, (st.at - at).abs()))
                                    .min_by(|a, b| a.1.total_cmp(&b.1))
                                    .filter(|&(_, d)| d <= GRAB)
                                    .map(|(i, _)| i)
                            })
                        })
                    };
                    let idx = if let Some(i) = hit { i } else {
                        let mut inserted = 0usize;
                        edit_active_palette(&app, &sh, |pal| inserted = pal.add_stop(at));
                        inserted
                    };
                    app.global::<State>().set_light_sel_stop(idx as i32);
                }
            });
        }
        // the MOTION row — each control writes its State property then rebuilds the active palette's
        // Motion from all four (kind/speed/depth/chaos), so a switch keeps the other knobs.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_motion(move |kind| {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_light_motion(kind);
                    rebuild_motion(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_motion_speed(move |v| {
                if !v.is_finite() { return; }
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_light_motion_speed(v.abs());
                    rebuild_motion(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_reverse_motion(move || {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    if !matches!(st.get_light_motion().as_str(), "drift" | "cycle" | "breathe" | "flow") { return; }
                    st.set_light_motion_reversed(!st.get_light_motion_reversed());
                    rebuild_motion(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_motion_depth(move |v| {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_light_motion_depth(v);
                    rebuild_motion(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_motion_chaos(move |v| {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_light_motion_chaos(v);
                    rebuild_motion(&app, &sh);
                }
            });
        }
        // the INTERPOLATION toggle — set the active palette's gradient colour space (rgb | hsv).
        {
            let presets: Vec<GradientPreset> = (0..neuron::spectrum::GRADIENT_PRESETS.len())
                .filter_map(|i| {
                    neuron::spectrum::gradient_preset(i).map(|p| GradientPreset {
                        name: neuron::spectrum::GRADIENT_PRESETS[i].0.into(),
                        swatch: palette_strip_image(&p),
                    })
                })
                .collect();
            app.global::<State>().set_gradient_presets(ModelRc::new(VecModel::from(presets)));
            let w = app.as_weak();
            let sh = sh.clone();
            let (w_d, sh_d) = (w.clone(), sh.clone());
            app.global::<State>().on_apply_default_chip(move || {
                if let Some(app) = w_d.upgrade() {
                    let slug = selected_layer_pattern(&sh_d);
                    if let Some(p) = default_palette_for(&slug) {
                        edit_active_palette(&app, &sh_d, |pal| pal.stops = p.stops);
                        app.global::<State>().set_light_sel_stop(0);
                    }
                }
            });
            app.global::<State>().on_apply_gradient(move |idx| {
                if let (Some(app), Some(p)) = (w.upgrade(), neuron::spectrum::gradient_preset(idx.max(0) as usize)) {
                    let pattern = {
                        let s = sh.borrow();
                        s.light_layers.get(s.selected_layer).map(|l| l.pattern.clone()).unwrap_or_default()
                    };
                    let p = neuron::pairing::palette_for_pattern(&pattern, p);
                    edit_active_palette(&app, &sh, |pal| pal.stops = p.stops);
                    app.global::<State>().set_light_sel_stop(0);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_interp(move |which| {
                if let Some(app) = w.upgrade() {
                    let interp = neuron::spectrum::Interp::from_str(which.as_str());
                    edit_active_palette(&app, &sh, |pal| pal.interp = interp);
                }
            });
        }
        // the TIMELINE / sequencer — add/remove/move/select frames + per-frame timing + loop policy.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_add_frame(move || {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        let fr = s.active_frame;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            let fr = fr.min(d.spectrum.seq.len().saturating_sub(1));
                            if let Some(clone) = d.spectrum.seq.get(fr).cloned() {
                                d.spectrum.seq.insert(fr + 1, clone);
                            }
                        }
                        let len = s.light_layers.get(sel).map_or(1, |d| d.spectrum.seq.len());
                        s.active_frame = (s.active_frame + 1).min(len.saturating_sub(1));
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_remove_frame(move |idx| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            let i = idx.max(0) as usize;
                            if d.spectrum.seq.len() > 1 && i < d.spectrum.seq.len() {
                                d.spectrum.seq.remove(i);
                            }
                        }
                        let len = s.light_layers.get(sel).map_or(1, |d| d.spectrum.seq.len());
                        s.active_frame = s.active_frame.min(len.saturating_sub(1));
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_move_frame(move |idx, dir| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        let i = idx.max(0) as usize;
                        if let Some(d) = s.light_layers.get_mut(sel) {
                            let j = if dir < 0 { i.checked_sub(1) } else { Some(i + 1) };
                            if let Some(j) = j {
                                if i < d.spectrum.seq.len() && j < d.spectrum.seq.len() {
                                    d.spectrum.seq.swap(i, j);
                                    s.active_frame = j;
                                }
                            }
                        }
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_select_frame(move |idx| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        let len = s.light_layers.get(sel).map_or(1, |d| d.spectrum.seq.len());
                        s.active_frame = (idx.max(0) as usize).min(len.saturating_sub(1));
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_frame_hold(move |idx, v| {
                if let Some(app) = w.upgrade() {
                    edit_active_spectrum(&app, &sh, |sp, _| {
                        if let Some(f) = sp.seq.get_mut(idx.max(0) as usize) {
                            f.hold = v.max(0.0);
                        }
                    });
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_frame_fade(move |idx, v| {
                if let Some(app) = w.upgrade() {
                    edit_active_spectrum(&app, &sh, |sp, _| {
                        if let Some(f) = sp.seq.get_mut(idx.max(0) as usize) {
                            f.fade = v.max(0.0);
                        }
                    });
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_frame_ease(move |idx, ease| {
                if let Some(app) = w.upgrade() {
                    edit_active_spectrum(&app, &sh, |sp, _| {
                        if let Some(f) = sp.seq.get_mut(idx.max(0) as usize) {
                            f.ease = neuron::spectrum::Ease::from_str(ease.as_str());
                        }
                    });
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_loop(move |which| {
                if let Some(app) = w.upgrade() {
                    edit_active_spectrum(&app, &sh, |sp, _| {
                        sp.play = neuron::spectrum::Loop::from_str(which.as_str());
                    });
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_stack_tile(move |slug, above| {
                let Some(app) = w.upgrade() else { return; };
                let slug = slug.as_str();
                let incoming = if let Some(saved) = slug.strip_prefix(USER_TILE_PREFIX) {
                    LIGHT_PREVIEW.with(|p| p.borrow().saved.iter().find(|(name, _)| name == saved)
                        .map(|(_, effect)| effect.layers.to_vec()))
                } else { neuron::pattern::preset_layer(slug).map(|layer| vec![layer]) };
                let Some(mut incoming) = incoming.filter(|layers| !layers.is_empty()) else { return; };
                for layer in &mut incoming { layer.id = None; }
                // the look's own default blend (a readout's cutout) is where placement starts from; a
                // saved effect keeps the presentation it was saved with
                let preferred = incoming[0].blend;
                let placed = incoming.len() == 1 && !slug.starts_with(USER_TILE_PREFIX);
                let (position, defs) = {
                    let mut s = sh.borrow_mut();
                    let position = if s.light_layers.is_empty() { 0 } else {
                        s.selected_layer.min(s.light_layers.len() - 1) + usize::from(above)
                    };
                    s.selected_layer = position + incoming.len() - 1;
                    s.light_layers.splice(position..position, incoming);
                    s.active_frame = 0;
                    s.layers_rev = s.layers_rev.wrapping_add(1);
                    (position, s.light_layers.clone())
                };
                // layering is the person's call; how the new layer lands on the rest is neuron's
                if placed && defs.len() >= 2 {
                    let look = stacksense::place(&app, &defs, position, preferred);
                    if let Some(layer) = sh.borrow_mut().light_layers.get_mut(position) {
                        layer.blend = look.blend;
                        layer.opacity = look.opacity;
                        layer.duck = look.duck;
                    }
                }
                app.global::<State>().set_light_user_effect("".into());
                app.global::<State>().set_light_sel_stop(0);
                refresh_layers(&app, &sh);
                flush_lighting_save();
            });
        }
        // A duplicate keeps authored presentation settings but receives an independent identity.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_stack_current(move || {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        // never stack onto an empty stack (there's nothing to duplicate on top).
                        if !s.light_layers.is_empty() {
                            let sel = s.selected_layer.min(s.light_layers.len() - 1);
                            let mut d = s.light_layers[sel].clone();
                            d.id = None;
                            s.light_layers.push(d);
                            s.selected_layer = s.light_layers.len() - 1;
                            s.layers_rev += 1;
                        }
                    }
                    refresh_layers(&app, &sh);
                    flush_lighting_save(); // a new layer is structural — persist it immediately
                }
            });
        }
        // select a stack cell → that layer becomes the active one (its effect lights the grid + knobs)
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_select_stack(move |i| {
                if let Some(app) = w.upgrade() {
                    let changed = {
                        let mut s = sh.borrow_mut();
                        let i = i as usize;
                        if i < s.light_layers.len() && i != s.selected_layer {
                            s.selected_layer = i;
                            // the new layer has its OWN sequence + stops — start at the top of THAT
                            // layer so the timeline scrubber + the prism never point at a stale frame /
                            // stop carried over from the layer we just left (both indices are per-layer).
                            s.active_frame = 0;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        app.global::<State>().set_light_sel_stop(0);
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        // drop a stack cell
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_remove_stack(move |i| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let i = i as usize;
                        if i < s.light_layers.len() {
                            s.light_layers.remove(i);
                            // removing a layer BELOW the selection shifts it down one; removing the
                            // selection (or above) only needs a clamp. The pure helper does both — and
                            // returns 0 for an emptied stack — so the tracked selection can't drift one
                            // layer too high (the old bare clamp missed the below-the-selection case).
                            s.selected_layer = neuron::pattern::selection_after_remove(
                                i,
                                s.selected_layer,
                                s.light_layers.len(),
                            );
                        }
                        s.layers_rev += 1;
                    }
                    refresh_layers(&app, &sh);
                    flush_lighting_save(); // removing a layer is structural — persist it immediately
                }
            });
        }
        // reorder a stack layer — swap it with its neighbour (dir -1 down / +1 later up the stack) and
        // keep the selection ON the moved layer, mirroring the TIMELINE frame reorder. Structural →
        // persist immediately.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_move_stack(move |i, dir| {
                if let Some(app) = w.upgrade() {
                    let moved = {
                        let mut s = sh.borrow_mut();
                        let i = i.max(0) as usize;
                        let j = if dir < 0 { i.checked_sub(1) } else { Some(i + 1) };
                        match j {
                            Some(j) if i < s.light_layers.len() && j < s.light_layers.len() => {
                                s.light_layers.swap(i, j);
                                s.selected_layer = j;
                                s.layers_rev += 1;
                                true
                            }
                            _ => false,
                        }
                    };
                    // A boundary press (top moved up / bottom moved down) is a no-op —
                    // don't rebuild the model or write the config for a move that didn't happen.
                    if moved {
                        refresh_layers(&app, &sh);
                        flush_lighting_save(); // reordering layers is structural — persist it immediately
                    }
                }
            });
        }
        {
            let w = app.as_weak(); let sh = sh.clone();
            app.global::<State>().on_set_layer_blend(move |index| {
                let modes = [neuron::effects::Blend::Normal, neuron::effects::Blend::Screen,
                    neuron::effects::Blend::Add, neuron::effects::Blend::Multiply, neuron::effects::Blend::Cut];
                if let (Some(app), Some(&mode)) = (w.upgrade(), modes.get(index as usize)) {
                    {
                        let mut s = sh.borrow_mut(); let sel = s.selected_layer;
                        if let Some(layer) = s.light_layers.get_mut(sel) {
                            if layer.blend == mode { return; }
                            layer.blend = mode; s.layers_rev += 1;
                            stacksense::hand_set(&s, s.light_layers[sel].id, stacksense::Setting::Blend);
                        }
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak(); let sh = sh.clone();
            app.global::<State>().on_set_layer_opacity(move |percent| {
                if !percent.is_finite() { return; }
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut(); let sel = s.selected_layer;
                        if let Some(layer) = s.light_layers.get_mut(sel) {
                            let opacity = percent.clamp(0.0, 100.0) / 100.0;
                            if layer.opacity.to_bits() == opacity.to_bits() { return; }
                            layer.opacity = opacity; s.layers_rev += 1;
                            stacksense::hand_set(&s, s.light_layers[sel].id, stacksense::Setting::Opacity);
                        }
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak(); let sh = sh.clone();
            app.global::<State>().on_set_layer_duck(move |index, on| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        let Some(layer) = usize::try_from(index).ok().and_then(|i| s.light_layers.get_mut(i)) else { return; };
                        if layer.duck == on { return; }
                        layer.duck = on;
                        let id = layer.id;
                        s.layers_rev += 1;
                        stacksense::hand_set(&s, id, stacksense::Setting::Duck);
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        {
            let w = app.as_weak(); let sh = sh.clone();
            app.global::<State>().on_toggle_stack(move |index| {
                if let Some(app) = w.upgrade() {
                    {
                        let mut s = sh.borrow_mut();
                        if let Some(layer) = s.light_layers.get_mut(index as usize) {
                            layer.enabled = !layer.enabled; s.layers_rev += 1;
                        } else { return; }
                    }
                    refresh_layers(&app, &sh);
                }
            });
        }
        // toggle the PAINT brush — picking it up snapshots the current frame so painting starts from
        // what's lit (not a blank board); putting it down returns to the effect preview.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_toggle_brush(move || {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    let on = !st.get_light_brush_on();
                    st.set_light_brush_on(on);
                    LIGHT_PREVIEW.with(|preview| { preview.borrow_mut().last_rgb.remove(&crate::light_render::SurfaceId::Hero); });
                    request_light_render(&app, &sh);
                    // the brush and the PLACE gesture are exclusive render modes — picking up one drops
                    // the other so the render never has two live pointer gestures fighting.
                    if on {
                        st.set_light_place_on(false);
                    }
                    st.set_status_line(
                        if on {
                            "brush picked up — paint on the render"
                        } else {
                            "brush down — back to the effect preview"
                        }
                        .into(),
                    );
                }
            });
        }
        // toggle the PLACE gesture — a sibling to the brush (mutually exclusive). On = a drag on the
        // render defines the selected layer's region; off = normal. Entering place drops the brush.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_toggle_place(move || {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    let on = !st.get_light_place_on();
                    st.set_light_place_on(on);
                    if on {
                        st.set_light_brush_on(false);
                        LIGHT_PREVIEW.with(|preview| { preview.borrow_mut().last_rgb.remove(&crate::light_render::SurfaceId::Hero); });
                        request_light_render(&app, &sh);
                    }
                    st.set_status_line(
                        if on {
                            "place mode — drag a rectangle to set this layer's area"
                        } else {
                            "done placing"
                        }
                        .into(),
                    );
                }
            });
        }
        // set-layer-region(r0,c0,r1,c1): the PLACE gesture's commit — the dragged rectangle (inclusive
        // corner cells, already normalised by the render) becomes the SELECTED layer's region. Compute the
        // row-major indices the compositor masks by, write them onto the layer, then re-project + persist
        // so the placement composites live, shows in the STACK badge, and survives relaunch. A rect that
        // covers the WHOLE board stores an EMPTY region — the canonical "full board" the compositor treats
        // as region-less — so a full-board drag and a Reset converge honestly.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_set_layer_region(move |r0, c0, r1, c1| {
                if let Some(app) = w.upgrade() {
                    let committed = {
                        let mut s = sh.borrow_mut();
                        let (rows, cols) = ui_grid_dims(&app.global::<State>());
                        let sel = s.selected_layer;
                        if rows == 0 || cols == 0 || sel >= s.light_layers.len() {
                            None
                        } else {
                            // the pure core does the clamp + order + whole-board→empty math; an empty
                            // result is the canonical full-board (region-less) placement.
                            let region = neuron::pattern::region_from_rect(r0, c0, r1, c1, rows, cols);
                            let full = region.is_empty();
                            // the placed block's extent for the status readout is the region's bbox (the
                            // whole board when the region is empty / full-board).
                            let bbox = neuron::pattern::Bounds::from_region(&region, rows, cols);
                            s.light_layers[sel].region = region;
                            s.layers_rev += 1;
                            Some((i32::from(bbox.rows), i32::from(bbox.cols), full))
                        }
                    };
                    if let Some((rext, cext, full)) = committed {
                        refresh_layers(&app, &sh);
                        flush_lighting_save(); // placement is structural — persist immediately
                        app.global::<State>().set_status_line(
                            if full {
                                "layer placed on the full board".to_string()
                            } else {
                                format!("layer placed · {rext}×{cext} block")
                            }
                            .into(),
                        );
                    }
                }
            });
        }
        // reset-layer-region: clear the SELECTED layer's region → it fills the whole board again.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_reset_layer_region(move || {
                if let Some(app) = w.upgrade() {
                    let cleared = {
                        let mut s = sh.borrow_mut();
                        let sel = s.selected_layer;
                        // clear only when there IS a layer AND it currently has a region (else no-op).
                        let should = s
                            .light_layers
                            .get(sel)
                            .is_some_and(|d| !d.region.is_empty());
                        if should {
                            s.light_layers[sel].region.clear();
                            s.layers_rev += 1;
                        }
                        should
                    };
                    if cleared {
                        refresh_layers(&app, &sh);
                        flush_lighting_save();
                        app.global::<State>()
                            .set_status_line("placement reset — full board".into());
                    }
                }
            });
        }
        // "push" the painted frame — a pure COMMIT now, not a device write. The painted grid becomes the
        // one `custom` layer; auto-apply (refresh_layers → schedule_lighting_apply) streams it to the board
        // as a StaticFrame — the identical pixels — so the old one-shot `rt.push_frame` write AND the
        // explicit stop_animation it needed are gone (the stream renders the committed frame; nothing to
        // race against). Kept: the user-facing "committed" feedback + clearing any stale effect accent.
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_push_painted(move || {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    if st.get_sel_native_only() {
                        st.set_status_line("native firmware effects only — pick a native effect below".into());
                        return;
                    }
                    let model = st.get_grid_px();
                    let mut frame = Vec::with_capacity(model.row_count());
                    for c in model.iter() {
                        frame.push(grid_wire(c));
                    }
                    // the painted frame is a first-class `custom` layer (survives relaunch, rides a captured
                    // profile); committing COLLAPSES the stack to it (a full opaque frame occludes beneath).
                    commit_custom_layer(&sh, &frame);
                    st.set_applied_effect(-1); // the board now shows the custom frame, not an indexed effect
                    // re-project (gallery drops any stale tile highlight, STACK reads "single") — and the
                    // auto-apply hooked in refresh_layers streams the committed frame live to the device.
                    refresh_layers(&app, &sh);
                    st.set_status_line("frame committed — streaming to the board".into());
                }
            });
        }
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_tile_demand(move |shelf, start, end, warm_start, warm_end| {
                let changed = LIGHT_PREVIEW.with(|p| {
                    let mut p = p.borrow_mut();
                    if let Some(range) = p.desired.demand.get_mut(shelf.max(0) as usize) {
                        let next = crate::light_render::DemandRange {
                            start: start.max(0) as usize, end: end.max(0) as usize,
                            warm_start: warm_start.max(0) as usize, warm_end: warm_end.max(0) as usize,
                        };
                        if *range != next {
                            *range = next;
                            p.desired.layout_generation = p.desired.layout_generation.wrapping_add(1);
                            return true;
                        }
                    }
                    false
                });
                if changed {
                    if let Some(app) = w.upgrade() { request_light_render(&app, &sh); }
                }
            });
        }
        // re-render the live tile grid each tick (the MATERIAL-card animation, applied to lighting)
        {
            let w = app.as_weak();
            let sh = sh.clone();
            app.global::<State>().on_tile_preview_tick(move || {
                if let Some(app) = w.upgrade() {
                    refresh_light_owner(&app, &sh);
                    refresh_live_base(&app, &sh);
                    request_light_render(&app, &sh);
                    poll_saved_effects(&app, &sh, false);
                }
            });
        }
    });

    // ── Bindings ─────────────────────────────────────────────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_reload_bindings(move || {
            if let Some(app) = w.upgrade() {
                {
                    let mut s = sh.borrow_mut();
                    s.rt.bindings = neuron::bindings::Bindings::load();
                    s.rt.cast = neuron::cast::CastConfig::load();
                }
                refresh_rules(&app, &sh);
                // cast.toml feeds the wheel + trigger label too — one reload, one world.
                refresh_radial(&app, &sh);
                let st = app.global::<State>();
                sync_cast_trigger(&st, sh.borrow().rt.cast.trigger);
                sync_activation_view(&st, &sh.borrow().rt.cast.activation);
                st.set_editing_sector(-1); // drop any in-flight wedge edit targeting the old config
                // …and any OPEN inline rule editor: a reload rebuilds the rules model from disk and
                // can reindex the rows, so a surviving `editing-rule` would make the next commit write
                // into the wrong slot. Closing it (–1) makes a stale commit a safe no-op.
                st.set_editing_rule(-1);
                // the live engine reloads from the same disk truth.
                crate::dispatch::request_reload();
                let rules = sh.borrow().rt.live_rules();
                let n = neuron::engine::Engine::new(rules).to_rules().len();
                st.set_status_line(format!("bindings reloaded ({n} spine rules)").into());
            }
        });
    });
    // REMOVE a GUI-authored BASE rule. The editable rows are the LAST `editable_count` rows of the
    // base list; the row index maps to the n-th GUI base-tier rule.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_remove_rule(move |row| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let Some(gui_idx) = gui_row_index(&st, row, false) else {
                    st.set_status_line(PROVENANCE_ROW_NOTE.into());
                    return;
                };
                let (store, n) = bind_target(gui_idx, false);
                match crate::editor::remove_rule_in(&store, n, false) {
                    Ok(()) => {
                        // removing a row shifts the editable tail — close the inline editor so a stale
                        // `editing-rule` can't commit into the wrong slot after the reindex.
                        st.set_editing_rule(-1);
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_status_line("binding removed".into());
                    }
                    Err(e) => st.set_status_line(format!("remove failed: {e}").into()),
                }
            }
        });
    });
    // REMOVE a GUI-authored HYPERSHIFT rule. Same display->tier mapping as the base verb: the hyper
    // list can ALSO lead with read-only provenance rows (a hypershift rule hand-authored in any
    // non-gui sidecar), so the leading count must be subtracted — see `gui_row_index`, which this
    // used to bypass and thereby delete the wrong binding.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_remove_hyper_rule(move |row| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let Some(gui_idx) = gui_row_index(&st, row, true) else {
                    st.set_status_line(PROVENANCE_ROW_NOTE.into());
                    return;
                };
                let (store, n) = bind_target(gui_idx, true);
                match crate::editor::remove_rule_in(&store, n, true) {
                    Ok(()) => {
                        st.set_editing_rule(-1); // close the inline editor — the hyper list reindexed
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_status_line("binding removed".into());
                    }
                    Err(e) => st.set_status_line(format!("remove failed: {e}").into()),
                }
            }
        });
    });
    // REORDER a GUI-authored BASE rule up/down. Same display→tier mapping as remove: the editable
    // rows are the LAST `editable_count` of the base list, so subtract the read-only provenance count.
    // Provenance (toml/cast) rows aren't reorderable — they stay anchored above the editable tail.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_move_rule(move |row, dir| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let Some(gui_idx) = gui_row_index(&st, row, false) else {
                    return; // a provenance row — not reorderable here
                };
                let (store, n) = bind_target(gui_idx, false);
                match crate::editor::move_rule_in(&store, n, false, dir) {
                    Ok(()) => {
                        st.set_editing_rule(-1); // reordering shifts indices — close the inline editor
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                    }
                    Err(e) => st.set_status_line(format!("reorder failed: {e}").into()),
                }
            }
        });
    });
    // REORDER a GUI-authored HYPERSHIFT rule. Same provenance offset as every other verb (see
    // `gui_row_index`) — a hyper list that leads with hand-authored sidecar rules would otherwise
    // reorder the wrong binding.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_move_hyper_rule(move |row, dir| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let Some(gui_idx) = gui_row_index(&st, row, true) else {
                    return; // a provenance row — not reorderable here
                };
                let (store, n) = bind_target(gui_idx, true);
                match crate::editor::move_rule_in(&store, n, true, dir) {
                    Ok(()) => {
                        st.set_editing_rule(-1); // reordering shifts indices — close the inline editor
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                    }
                    Err(e) => st.set_status_line(format!("reorder failed: {e}").into()),
                }
            }
        });
    });
    // PAD FEEL: the radial knob's strength, persisted with the cast config it belongs to.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_pad_feel(move |pct| {
            let Some(app) = w.upgrade() else { return };
            let pct = pct.clamp(0, (neuron::knob::MAX_INTENSITY * 100.0) as i32);
            let saved = {
                let mut s = sh.borrow_mut();
                s.rt.cast.haptics = f64::from(pct) / 100.0;
                neuron::knob::set_intensity(s.rt.cast.haptics);
                crate::editor::save_cast(&s.rt.cast)
            };
            let st = app.global::<State>();
            st.set_pad_feel(pct);
            st.set_status_line(
                match (saved, pct) {
                    (Err(e), _) => format!("pad feel not saved: {e}"),
                    (Ok(()), 0) => "pad feel off".to_string(),
                    (Ok(()), p) => format!("pad feel {p}%"),
                }
                .into(),
            );
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_feel_pad(move || {
            let Some(app) = w.upgrade() else { return };
            app.global::<State>().set_status_line("sending haptics pulse…".into());
            let back = app.as_weak();
            crate::host::request_test_haptics_pulse(None, Box::new(move |msg| {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = back.upgrade() {
                        app.global::<State>().set_status_line(msg.into());
                    }
                });
            }));
        });
    });
    // A DEVICE BADGE edit: set (or return to automatic) a device's emblem and name; every surface
    // that names the device redraws.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_badge_set(move |pid, emblem, name| {
            let Some(app) = w.upgrade() else { return };
            let Ok(raw) = u16::from_str_radix(pid.as_str(), 16) else { return };
            let emblem = neuron::badge::Emblem::parse(emblem.as_str());
            let name = (!name.trim().is_empty()).then(|| name.to_string());
            let w2 = w.clone();
            if let Err(e) = crate::light_metadata::submit(
                move || neuron::badge::set(neuron::registry::CanonicalPid::of(raw), emblem, name.as_deref()),
                move |res| {
                    let Some(app) = w2.upgrade() else { return };
                    match res {
                        Ok(()) => {
                            if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                                refresh_badges(&app, &sh);
                            }
                        }
                        Err(e) => app
                            .global::<State>()
                            .set_status_line(format!("couldn't save the device badge: {e}").into()),
                    }
                },
            ) {
                app.global::<State>()
                    .set_status_line(format!("couldn't save the device badge: {e}").into());
            }
        });
    });
    // PRESS-TO-BIND a trigger: capture the HID control the user presses (no hardcoded button).
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_capture_trigger(move || {
            if let Some(app) = w.upgrade() {
                let sh = sh.clone();
                let st = app.global::<State>();
                let allow_left = if st.get_editing_rule() >= 0 {
                    st.get_editing_rule_hyper()
                } else {
                    st.get_bind_hypershift()
                };
                crate::capture::begin_control_with(&app, allow_left, move |app, captured| {
                    let st = app.global::<State>();
                    if let Some(c) = captured {
                        // stash the captured (page,usage,pid) for add-binding, show its name.
                        CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = Some(c));
                        // a friendly, layout-independent control name ("F13", "Button 4",
                        // "Left Ctrl"); WHICH device's control it is rides beside it as the
                        // device's badge.
                        let (label, _, _) = control_badge(neuron::controls::ControlRef {
                            page: c.page,
                            usage: c.usage,
                            pid: c.pid,
                        });
                        st.set_bind_trigger_label(label.into());
                        st.set_bind_trigger_badge(badge_view(c.pid));
                        let hyper = if st.get_editing_rule() >= 0 {
                            st.get_editing_rule_hyper()
                        } else {
                            st.get_bind_hypershift()
                        };
                        st.set_bind_can_pass(crate::editor::rule_can_pass_through(
                            &neuron::engine::Trigger::Input {
                                page: c.page,
                                usage: c.usage,
                                pid: c.pid,
                            },
                            hyper,
                        ));
                        st.set_bind_trigger_ready(true);
                        // DUPLICATE-TRIGGER honesty: if another rule on the SAME target layer
                        // already claims this control, say so. The live executor RESOLVES + RUNS
                        // every matching rule (not first-wins), so a second bind replaces nothing
                        // — both fire. Skipped while EDITING (a rebind would match its own rule).
                        if st.get_editing_rule() >= 0 {
                            st.set_dup_trigger_note("".into());
                        } else {
                            let trigger = neuron::engine::Trigger::Input {
                                page: c.page,
                                usage: c.usage,
                                pid: c.pid,
                            };
                            let hyper = st.get_bind_hypershift();
                            let engine = neuron::engine::Engine::from_rules(sh.borrow().rt.live_rules());
                            let existing = if hyper {
                                engine.layers.values().flatten().find(|r| {
                                    r.action != neuron::action::Action::Noop
                                        && neuron::engine::Engine::matches(&r.trigger, &trigger)
                                })
                            } else {
                                engine
                                    .rules
                                    .iter()
                                    .find(|r| neuron::engine::Engine::matches(&r.trigger, &trigger))
                            };
                            st.set_dup_trigger_note(
                                match existing {
                                    Some(r) => format!(
                                        "already wired to {} — saving replaces nothing; both will fire",
                                        r.action.describe()
                                    ),
                                    None => String::new(),
                                }
                                .into(),
                            );
                        }
                        st.set_status_line(
                            "control captured — pick an action, then Add".into(),
                        );
                    } else {
                        st.set_dup_trigger_note("".into());
                        st.set_status_line("capture cancelled".into());
                    }
                });
            }
        });
    });
    // ADD a binding: validate, commit the captured trigger + chosen action, reload the live engine.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_add_binding(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let Some(c) = CAPTURED_CONTROL.with(|cell| *cell.borrow()) else {
                    st.set_status_line("press-to-bind a trigger first".into());
                    return;
                };
                let (id, param) = current_action(&st);
                // the strict front door: no silently-broken rules ("key " with no key, dpi "abc").
                if let Err(e) = crate::editor::validate_action(&id, &param) {
                    st.set_status_line(e.into());
                    return;
                }
                let action = crate::editor::build_action(&id, &param);
                let trigger = neuron::engine::Trigger::Input { page: c.page, usage: c.usage, pid: c.pid };
                let hyper = st.get_bind_hypershift();
                let store = if st.get_bind_every_profile() {
                    crate::editor::BindStore::Every
                } else {
                    crate::editor::BindStore::for_new_binds()
                };
                let pass_through = st.get_bind_pass_through()
                    && crate::editor::rule_can_pass_through(&trigger, hyper);
                match crate::editor::add_rule_in(&store, trigger, action, hyper, pass_through) {
                    Ok(outcome) => {
                        st.set_bind_pass_through(false);
                        sh.borrow_mut().rt.bindings = neuron::bindings::Bindings::load();
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = None);
                        st.set_bind_trigger_ready(false);
                        st.set_bind_trigger_label("—".into());
                        st.set_dup_trigger_note("".into());
                        // leave the flow clean for the next author. Index 0 is always a group header
                        // (never a real choice — see init_action_palette), so land on 1 instead.
                        st.set_action_choice(1);
                        st.set_action_param("".into());
                        refresh_param_suggestions(&st);
                        st.set_status_line(
                            match (outcome, &store) {
                                (crate::editor::AddOutcome::Added(_), crate::editor::BindStore::Profile(p)) => {
                                    format!("binding added to {p} — live while it's active: press it and watch the lamp")
                                }
                                (crate::editor::AddOutcome::Added(_), crate::editor::BindStore::Every) => {
                                    "binding added — live now: press it and watch the lamp".to_string()
                                }
                                (crate::editor::AddOutcome::Replaced(_), _) => {
                                    "re-bound — the old action was replaced".to_string()
                                }
                            }
                            .into(),
                        );
                    }
                    Err(e) => st.set_status_line(format!("add failed: {e}").into()),
                }
            }
        });
    });
    // EDIT an existing GUI-authored rule IN PLACE — clicking ANY row (removable or not — the TOML pill
    // is just the read-only rows' right edge, it isn't its own click target, so a click there falls
    // through to the same row-level TouchArea) opens the SAME wire-editor inline, seeded from its real
    // trigger + action (edit-shows-current). Only the GUI-authored tail is actually editable; a
    // toml/cast/apps/sidecar row says where it really lives and bails instead of opening the editor —
    // that's the ONLY feedback a click on a provenance row produces, so it has to be honest and
    // specific, not a generic "can't edit that". Mirrors the radial sector editor (preset_picker + an
    // editing sentinel + a commit verb), and closes every other shared-picker editor.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_begin_edit_rule(move |row, hyper| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // Map the visible row -> the n-th GUI rule of its tier. BOTH tiers lead with
                // read-only provenance rows and carry the GUI-authored rules as their tail, so both
                // go through the one mapping (see `gui_row_index` for what happened when the hyper
                // tier assumed otherwise). A provenance row isn't editable here — say where it
                // really lives instead of opening an editor that can't write back.
                let Some(n) = gui_row_index(&st, row, hyper) else {
                    st.set_status_line(PROVENANCE_ROW_NOTE.into());
                    return;
                };
                let (store, n) = bind_target(n, hyper);
                let Some(rule) = crate::editor::rule_in(&store, n, hyper) else {
                    st.set_status_line("couldn't find that binding to edit".into());
                    return;
                };
                // seed the action picker from the rule's real action (clears any prior edit's leftovers).
                preset_picker(&st, &rule.action);
                // seed the trigger end: an Input trigger is re-capturable (REBIND), so stash it as the
                // captured control + show its friendly name; anything else shows its describe() readout.
                let label = match &rule.trigger {
                    neuron::engine::Trigger::Input { page, usage, pid } => {
                        CAPTURED_CONTROL.with(|cell| {
                            *cell.borrow_mut() = Some(crate::capture::CapturedControl {
                                page: *page,
                                usage: *usage,
                                pid: *pid,
                            });
                        });
                        st.set_bind_trigger_badge(badge_view(*pid));
                        control_badge(neuron::controls::ControlRef { page: *page, usage: *usage, pid: *pid }).0
                    }
                    other => {
                        CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = None);
                        st.set_bind_trigger_badge(badge_view(None));
                        other.describe()
                    }
                };
                st.set_bind_trigger_label(label.into());
                st.set_bind_can_pass(crate::editor::rule_can_pass_through(&rule.trigger, hyper));
                st.set_bind_pass_through(rule.pass_through);
                st.set_bind_trigger_ready(true);
                st.set_dup_trigger_note("".into()); // editing shows the rule's own wire — no clash note
                // one editor owns the shared picker at a time — close the wedge / glyph / rhythm editors.
                st.set_editing_sector(-1);
                st.set_gesture_bind_target("".into());
                st.set_rhythm_bind_target(-1);
                st.set_editing_rule(row);
                st.set_editing_rule_hyper(hyper);
                st.set_status_line(
                    "editing binding — change the action (or REBIND), then Save".into(),
                );
            }
        });
    });
    // COMMIT the in-place edit: validate + build the chosen action, keep (or re-capture) the trigger,
    // overwrite that exact rule, reload the live engine. Same front-door validation as add-binding.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_commit_edit_rule(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let row = st.get_editing_rule();
                if row < 0 {
                    return;
                }
                let hyper = st.get_editing_rule_hyper();
                let Some(n) = gui_row_index(&st, row, hyper) else {
                    st.set_status_line(PROVENANCE_ROW_NOTE.into());
                    return;
                };
                let (store, n) = bind_target(n, hyper);
                let (id, param) = current_action(&st);
                if let Err(e) = crate::editor::validate_action(&id, &param) {
                    st.set_status_line(e.into());
                    return;
                }
                let action = crate::editor::build_action(&id, &param);
                // the trigger: a (re)captured Input control wins; otherwise keep the rule's existing one.
                let trigger = match CAPTURED_CONTROL.with(|cell| *cell.borrow()) {
                    Some(c) => neuron::engine::Trigger::Input {
                        page: c.page,
                        usage: c.usage,
                        pid: c.pid,
                    },
                    None => if let Some(r) = crate::editor::rule_in(&store, n, hyper) { r.trigger } else {
                        st.set_status_line("that binding is gone — reload and try again".into());
                        return;
                    },
                };
                let pass_through = st.get_bind_pass_through()
                    && crate::editor::rule_can_pass_through(&trigger, hyper);
                match crate::editor::edit_rule_in(&store, n, hyper, trigger, action, pass_through) {
                    Ok(()) => {
                        st.set_bind_pass_through(false);
                        sh.borrow_mut().rt.bindings = neuron::bindings::Bindings::load();
                        st.set_editing_rule(-1);
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = None);
                        st.set_bind_trigger_ready(false);
                        st.set_bind_trigger_label("—".into());
                        st.set_status_line("binding updated — live now".into());
                    }
                    Err(e) => st.set_status_line(format!("binding not updated: {e}").into()),
                }
            }
        });
    });
    // CANCEL the in-place edit — close the inline editor, drop the captured trigger, leave the rule be.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_cancel_edit_rule(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                CAPTURED_CONTROL.with(|cell| *cell.borrow_mut() = None);
                st.set_editing_rule(-1);
                st.set_bind_trigger_ready(false);
                st.set_bind_pass_through(false);
                st.set_bind_trigger_label("—".into());
                st.set_dup_trigger_note("".into());
                st.set_status_line("edit cancelled".into());
            }
        });
    });
    // PRESS-TO-BIND the HyperShift HOLD KEY — the control you hold to reach the second layer. On
    // capture it's written as a Noop activator on the hypershift layer (no action of its own).
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_capture_hypershift_hold(move || {
            if let Some(app) = w.upgrade() {
                let sh = sh.clone();
                crate::capture::begin_control(&app, move |app, captured| {
                    let st = app.global::<State>();
                    match captured {
                        Some(c) => {
                            let trigger = neuron::engine::Trigger::Input {
                                page: c.page,
                                usage: c.usage,
                                pid: c.pid,
                            };
                            match crate::editor::set_hypershift_hold(trigger) {
                                Ok(()) => {
                                    sh.borrow_mut().rt.bindings = neuron::bindings::Bindings::load();
                                    refresh_rules(app, &sh);
                                    crate::dispatch::request_reload();
                                    st.set_status_line(
                                        "HyperShift hold key set — hold it to reach the second layer"
                                            .into(),
                                    );
                                }
                                Err(e) => st.set_status_line(format!("hold key not set: {e}").into()),
                            }
                        }
                        None => st.set_status_line("capture cancelled".into()),
                    }
                });
            }
        });
    });
    // CLEAR the HyperShift hold key.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_clear_hypershift_hold(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // symmetric with SET: a failed clear (disk write) must SAY so, never report success on a
                // swallowed error — the in-memory reload still happens so the live rule is honest either way.
                match crate::editor::clear_hypershift_hold() {
                    Ok(()) => {
                        sh.borrow_mut().rt.bindings = neuron::bindings::Bindings::load();
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_status_line("HyperShift hold key cleared".into());
                    }
                    Err(e) => st.set_status_line(format!("hold key not cleared: {e}").into()),
                }
            }
        });
    });
    // ── Spellweaving ─────────────────────────────────────────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_record_gesture(move || {
            if let Some(app) = w.upgrade() {
                // Shift+Record = strokelab: capture a FULL rich stroke → research file (no vault
                // entry), instead of teaching a gesture. VK_SHIFT (0x10) read at click time.
                if neuron::glyph::key_down(0x10) {
                    record_rich_stroke(&app, &sh);
                } else {
                    record_gesture(&app, &sh);
                }
            }
        });
    });
    // live Shift probe for the weave page's rich-mode preview — a ~8Hz Timer on that page asks this
    // whether Shift is physically down, so the Record button can morph to "rich → file" before a click.
    // FOCUS-GATED: `key_down` is `GetAsyncKeyState` — a GLOBAL read — so without the gate, holding
    // Shift in a game (window visible behind it, unfocused) flipped the weave page into its amber
    // strokelab identity from across the desktop. The mode preview is an answer to "what would THIS
    // click do", and an unfocused window has no click to answer for.
    bind(app, &shared, |app, _sh| {
        app.global::<State>()
            .on_poll_shift(|| app_window_focused() && neuron::glyph::key_down(0x10));
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_clear_gestures(move || {
            if let Some(app) = w.upgrade() {
                // Templates and their bindings go together (see `authoring::clear_gestures`).
                let res = neuron::authoring::clear_gestures();
                reload_glyphs(&sh);
                refresh_gestures(&app, &sh);
                refresh_rules(&app, &sh);
                crate::dispatch::request_reload();
                let st = app.global::<State>();
                st.set_gesture_bind_target("".into()); // the bind card can't target a dead glyph
                match res {
                    Ok(n) => st.set_status_line(format!("gesture vault cleared ({n} glyph(s) and their binds)").into()),
                    Err(e) => st.set_status_line(format!("gesture vault clear failed: {e}").into()),
                }
            }
        });
    });
    // delete ONE glyph — template + its cast binding, in one move.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_delete_gesture(move |name| {
            if let Some(app) = w.upgrade() {
                let err = neuron::authoring::delete_gesture(name.as_str()).err();
                reload_glyphs(&sh);
                refresh_gestures(&app, &sh);
                refresh_rules(&app, &sh);
                crate::dispatch::request_reload();
                let st = app.global::<State>();
                if st.get_gesture_bind_target() == name {
                    st.set_gesture_bind_target("".into());
                }
                match err {
                    Some(e) => st.set_status_line(format!("glyph '{name}' delete failed: {e}").into()),
                    None => st.set_status_line(format!("glyph '{name}' deleted").into()),
                }
            }
        });
    });
    // rename a glyph — pure data surgery; the bound action follows the name.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_rename_gesture(move |old, new| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let new = new.trim().to_string();
                let res = neuron::authoring::rename_gesture(old.as_str(), &new);
                reload_glyphs(&sh);
                match res {
                    Ok(()) => {
                        refresh_gestures(&app, &sh);
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_gesture_bind_target(new.as_str().into());
                        st.set_status_line(format!("renamed '{old}' → '{new}'").into());
                    }
                    Err(e) => st.set_status_line(e.into()),
                }
            }
        });
    });

    // ── Radial ───────────────────────────────────────────────────────────
    // SPELL ASSIST is the engine's continuous `assist` margin (cast.toml). The slider writes it
    // directly (0.0 = strict/off, up to ~0.6 = very forgiving) — no bool flattening.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_weave_assist(move |level| {
            if let Some(app) = w.upgrade() {
                let v = f64::from(level).clamp(0.0, 0.6);
                let saved = {
                    let mut s = sh.borrow_mut();
                    s.rt.cast.assist = v;
                    crate::editor::save_cast(&s.rt.cast)
                };
                let st = app.global::<State>();
                st.set_weave_assist(v as f32);
                match saved {
                    Ok(()) => st.set_status_line(
                        if v <= 0.001 {
                            "spell assist off — strict recognition only".to_string()
                        } else {
                            format!("spell forgiveness → {}% (near-misses snap to a clear-winner spell)", (v * 100.0).round() as i32)
                        }
                        .into(),
                    ),
                    Err(e) => st.set_status_line(format!("assist not saved: {e}").into()),
                }
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_sector_count(move |n| {
            if let Some(app) = w.upgrade() {
                // the cap is computed from the commit radius — never a designer's literal.
                // The floor is 3: the smallest wheel that still reads as directions.
                let max = neuron::radial::max_sectors(sh.borrow().rt.cast.deadzone) as i32;
                let n = n.clamp(3, max);
                let saved = {
                    let mut s = sh.borrow_mut();
                    s.rt.cast.sectors = n as usize;
                    // persist NOW — the live flick resolver reads disk, and "set 12 wedges,
                    // restart, it's 8 again" is a config editor that lies.
                    crate::editor::save_cast(&s.rt.cast)
                };
                refresh_radial(&app, &sh);
                refresh_rules(&app, &sh); // the reachable wedge slice changed
                crate::dispatch::request_reload();
                let st = app.global::<State>();
                match saved {
                    Ok(()) => st.set_status_line(format!("radial → {n} sectors").into()),
                    Err(e) => st.set_status_line(format!("sector count not saved: {e}").into()),
                }
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_preview_radial(move || {
            if let Some(app) = w.upgrade() {
                preview_radial(&app, &sh);
            }
        });
    });

    // ── Profiles & app rules ─────────────────────────────────────────────
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_apply_profile(move |name| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let profile_name = name.to_string();
                let persist = st.get_persist_to_onboard();
                st.set_status_line(format!("applying '{profile_name}'…").into());
                // FREE the device before apply: a live lighting stream holds the keyboard open and
                // writes it every frame, so apply's own device writes (brightness/DPI/…) fight it —
                // two writers stall each other and apply blows its deadline. Snapshot the SELECTED
                // board's current look, stop EVERY board's stream (not just the selected one — the
                // profile write only touches the selected device, but a parked stream anywhere is a
                // dark board), then apply on a quiet device; lighting resumes on all of them after,
                // success or failure, via `reapply_all_boards`.
                let prev_lighting = with_shared_ret(|sh| {
                    let s = sh.borrow();
                    let prev = s.light_layers.clone();
                    for a in s.rt.anim.values() {
                        a.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    prev
                })
                .unwrap_or_default();
                let back = app.as_weak();
                // The stop side above parked EVERY board's stream before this spawn — a spawn
                // refusal or a worker panic must still bring lighting back (`None` below), the same
                // recovery the Err arm already does, or a board sits frozen dark until some
                // unrelated transition happens to wake it. `spawn_notify` is what makes `None`
                // observable here (a bare `.spawn().ok()` would just strand the parked streams).
                crate::worker::spawn_notify(
                    "neuron-glue-profile",
                    move || {
                        // let the anim thread(s) notice the stop and release the device handle first.
                        std::thread::sleep(std::time::Duration::from_millis(350));
                        crate::dispatch::apply_profile(profile_name, persist)
                    },
                    move |result| {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            match result {
                                Some(Ok(applied)) => {
                                    let policy = applied.policy;
                                    st.set_disable_alt_tab(policy.disable_alt_tab);
                                    st.set_disable_win(policy.disable_win);
                                    st.set_disable_alt_f4(policy.disable_alt_f4);
                                    st.set_disable_alt_esc(policy.disable_alt_esc);
                                    // …and (de)install the low-level hook to match, on the thread
                                    // that pumps messages. The four properties above are only the
                                    // Key Guard's DISPLAY: without this the panel lit up while
                                    // nothing was actually being suppressed. Same call the live
                                    // switch path makes, so all four entry points behave alike.
                                    crate::dispatch::set_gaming_policy(policy);
                                    // switching profiles can swap which rules exist (the per-profile
                                    // sidecar set) — a row index held open in the inline editor may not
                                    // survive, so close it rather than let it seed from a stale row.
                                    st.set_editing_rule(-1);
                                    // The apply ran on a worker for SECONDS (stream-stop + device
                                    // writes) — the profile can be DELETED while it's in flight (the
                                    // sheet's ×). The settings landed either way, but a gone file must
                                    // not become "active": that leaves the header pill and the
                                    // process-wide cursor naming a profile that no longer exists, and
                                    // the next live-trigger status post re-asserts it forever.
                                    let loaded_lighting =
                                        if let Ok(p) = neuron::profile::Profile::load(&applied.name) {
                                            st.set_active_profile(applied.name.clone().into());
                                            // the profile's binds sidecar is only in scope
                                            // while it is active — re-read the spine.
                                            crate::dispatch::request_reload();
                                            Some(p.lighting)
                                        } else {
                                            neuron::profile::set_active("");
                                            st.set_active_profile("\u{2014}".into());
                                            crate::dispatch::request_reload();
                                            None
                                        };
                                    let profile_exists = loaded_lighting.is_some();
                                    with_shared(|sh| {
                                        {
                                            let mut s = sh.borrow_mut();
                                            s.rt.persist = persist;
                                            s.rt.active_profile = if profile_exists {
                                                applied.name.clone()
                                            } else {
                                                "\u{2014}".into()
                                            };
                                            s.rt.gaming_mode = policy;
                                        }
                                        refresh_profile_view(&app, sh);
                                        // Restart lighting on the now-freed SELECTED device: the profile's
                                        // stack if it sets one, else the look that was streaming before
                                        // apply — so an empty-lighting profile keeps the current look (not
                                        // dark) and the stream we stopped for the apply always comes back.
                                        // (Every OTHER board resumes too, below, via `reapply_all_boards`
                                        // — this local `stack` only ever seeds the selected board's live
                                        // layers.)
                                        let stack = loaded_lighting
                                            .clone()
                                            .filter(|l| !l.is_empty())
                                            .unwrap_or_else(|| prev_lighting.clone());
                                        if !stack.is_empty() {
                                            {
                                                let mut s = sh.borrow_mut();
                                                s.light_layers = stack;
                                                s.selected_layer =
                                                    s.light_layers.len().saturating_sub(1);
                                                s.active_frame = 0;
                                                s.layers_rev += 1;
                                            }
                                            // suppress the edit-debounce: this path streams EXPLICITLY just
                                            // below, so a redundant 250ms re-stream on top of it is wasteful.
                                            {
                                                let _suppress = SuppressApply::new();
                                                refresh_layers(&app, sh); // project + persist
                                            }
                                            flush_lighting_save(); // structural — persist now
                                        }
                                        // stream live — and every OTHER board too: the stop side above
                                        // parked every local anim stream, not just the selected one, so
                                        // a single-board resume would leave the rest dark until some
                                        // unrelated transition happened to wake them. OUTSIDE the
                                        // stack-non-empty gate (mirroring the failure arm): even when the
                                        // selected board has nothing to stream (empty profile + nothing
                                        // streaming before), the other boards still deserve their resume.
                                        let _ = reapply_all_boards(&app, sh);
                                    });
                                    st.set_status_line(applied.summary.into());
                                }
                                Some(Err(e)) => {
                                    // apply failed — bring back the look that was streaming before, so a
                                    // failed apply never leaves the board frozen with its stream stopped.
                                    // The stop side parked EVERY board (not just this one), so resume all
                                    // of them regardless of whether the selected board had a snapshot to
                                    // restore — only the snapshot restore itself is gated on that.
                                    with_shared(|sh| {
                                        if !prev_lighting.is_empty() {
                                            let mut s = sh.borrow_mut();
                                            s.light_layers.clone_from(&prev_lighting);
                                            s.selected_layer = s.light_layers.len().saturating_sub(1);
                                            s.layers_rev += 1;
                                        }
                                        let _ = reapply_all_boards(&app, sh);
                                    });
                                    st.set_status_line(e.into());
                                }
                                None => {
                                    // spawn refusal or a worker panic before a result ever formed —
                                    // same recovery as a failed apply above, since the boards were
                                    // parked either way.
                                    with_shared(|sh| {
                                        if !prev_lighting.is_empty() {
                                            let mut s = sh.borrow_mut();
                                            s.light_layers.clone_from(&prev_lighting);
                                            s.selected_layer = s.light_layers.len().saturating_sub(1);
                                            s.layers_rev += 1;
                                        }
                                        let _ = reapply_all_boards(&app, sh);
                                    });
                                    st.set_status_line("profile apply failed to start".into());
                                }
                            }
                        }
                    });
                    },
                );
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_save_current_profile(move |name| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let name_str = name.to_string();
            if let Some(why) = neuron::profile::name_conflict(&name_str) {
                st.set_status_line(why.into());
                return;
            }
            let (dpi, hz, br) = (
                st.get_dpi() as u16,
                st.get_polling_hz() as u32,
                st.get_brightness() as u8,
            );
            // the captured profile carries the LIVE compositor stack (core can't read a
            // LayerDef stack back from the device's effect registers).
            let (target, lighting, gaming_mode) = {
                let persist = st.get_persist_to_onboard();
                let mut s = sh.borrow_mut();
                s.rt.persist = persist;
                (s.rt.target(), s.light_layers.clone(), s.rt.gaming_mode)
            };
            let w2 = w.clone();
            if let Err(e) = runtime::submit_device_io(
                move || {
                    runtime::save_profile_from_devices_target(
                        &target,
                        &name_str,
                        gaming_mode,
                        dpi,
                        hz,
                        br,
                        lighting,
                    )
                },
                move |result| {
                    if let Some(app) = w2.upgrade() {
                        let (saved, msg) = result.unwrap_or_else(|e| (false, e.into()));
                        if saved {
                            if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                                sh.borrow_mut().rt.reload_profiles();
                                refresh_profiles(&app, &sh);
                            }
                        }
                        app.global::<State>().set_status_line(msg.into());
                    }
                },
            ) {
                st.set_status_line(e.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_delete_profile(move |name| {
            if let Some(app) = w.upgrade() {
                let msg = sh.borrow_mut().rt.delete_profile(name.as_str());
                refresh_profiles(&app, &sh);
                refresh_rules(&app, &sh);
                refresh_app_rules(&app, &sh); // a rule pointing at it just went dangling
                let st = app.global::<State>();
                // a deleted ACTIVE profile must drop the header pill to none.
                let active = sh.borrow().rt.active_profile.clone();
                st.set_active_profile(active.into());
                // its binds sidecar went with it (Profile::delete owns both files) — re-read.
                crate::dispatch::request_reload();
                st.set_status_line(msg.into());
            }
        });
    });
    // recompute the zero-typing suggestion from LIVE state whenever the profiles sheet opens — so a
    // DPI/effect tuned since the last focus-change (its only other refresh point) isn't shown stale.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_refresh_profile_suggestion(move || {
            if let Some(app) = w.upgrade() {
                let focused = app.global::<State>().get_focused_app().to_string();
                refresh_profile_suggestion(&app, &focused);
            }
        });
    });
    // live answer for "does this save-name already exist?" (overwrite, said before the click)
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_profile_name_edited(move |name| {
            if let Some(app) = w.upgrade() {
                // Collide on the actual on-disk KEY (sanitized + case-folded), NOT the raw name —
                // `Profile::path` sanitizes non-[A-Za-z0-9-_] → `_` and Windows is case-insensitive,
                // so "my game/2" ≡ "my_game_2" and "Valorant" ≡ "valorant" all hit the same .toml.
                // Comparing raw names lets the button read "capture" while the save clobbers a file.
                let key = neuron::profile::Profile::file_key(name.as_str());
                let s = sh.borrow();
                // BROKEN profiles count as occupied too. They're excluded from the readable list,
                // so checking only that list said "capture" for a name whose file is right there —
                // and the save then clobbered it without ever saying "overwrite".
                let exists = s
                    .rt
                    .profiles
                    .iter()
                    .map(|p| p.name.as_str())
                    .chain(s.rt.broken_profiles.iter().map(|(n, _)| n.as_str()))
                    .any(|n| neuron::profile::Profile::file_key(n) == key);
                drop(s);
                app.global::<State>().set_profile_name_exists(exists);
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_rename_profile(move |from, to| {
            if let Some(app) = w.upgrade() {
                let msg = sh.borrow_mut().rt.rename_profile(from.as_str(), to.as_str());
                refresh_profiles(&app, &sh);
                refresh_app_rules(&app, &sh);
                let st = app.global::<State>();
                let active = sh.borrow().rt.active_profile.clone();
                st.set_active_profile(active.into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_default_profile(move |name| {
            if let Some(app) = w.upgrade() {
                let msg = sh.borrow_mut().rt.set_default_profile(name.as_str());
                refresh_profiles(&app, &sh);
                refresh_app_rules(&app, &sh);
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_add_app_rule(move |a, p| {
            if let Some(app) = w.upgrade() {
                let msg = sh.borrow_mut().rt.add_app_rule(a.as_str(), p.as_str());
                refresh_app_rules(&app, &sh);
                crate::dispatch::request_reload(); // app rules feed the live engine too
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_remove_app_rule(move |idx| {
            if let Some(app) = w.upgrade() {
                sh.borrow_mut().rt.remove_app_rule(idx as usize);
                refresh_app_rules(&app, &sh);
                crate::dispatch::request_reload();
            }
        });
    });

    // ── Import wizard ────────────────────────────────────────────────────
    bind(app, &shared, |app, _sh| {
        static IMPORT_PARSE_GEN: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let w = app.as_weak();
        app.global::<State>().on_parse_import(move |path| {
            let Some(app) = w.upgrade() else { return };
            let gen = IMPORT_PARSE_GEN
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                .wrapping_add(1);
            let st = app.global::<State>();
            st.set_import_ready(false);
            st.set_import_parse_failed(false);
            st.set_import_status("parsing export\u{2026}".into());
            let path_str = path.to_string();
            let back = w.clone();
            crate::worker::spawn_notify(
                "neuron-import-parse",
                move || migrate::parse(&path_str),
                move |maybe| {
                    let _ = slint::invoke_from_event_loop(move || {
                        if IMPORT_PARSE_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                            return;
                        }
                        let Some(app) = back.upgrade() else { return };
                        let st = app.global::<State>();
                        let Some(res) = maybe else {
                            st.set_import_status("import parser failed to start".into());
                            st.set_import_ready(false);
                            st.set_import_parse_failed(true);
                            return;
                        };
                        let map = |l: &migrate::PreviewLine| ImportLine {
                            label: l.label.clone().into(),
                            detail: l.detail.clone().into(),
                            ok: l.ok,
                            category: l.category.into(),
                        };
                        let all: Vec<ImportLine> = res.lines.iter().map(map).collect();
                        let perf: Vec<ImportLine> = res
                            .lines
                            .iter()
                            .filter(|l| l.category == "perf" || l.category == "lighting")
                            .map(map)
                            .collect();
                        let binds: Vec<ImportLine> = res
                            .lines
                            .iter()
                            .filter(|l| l.category == "binding")
                            .map(map)
                            .collect();
                        let notes: Vec<ImportLine> = res
                            .lines
                            .iter()
                            .filter(|l| l.category == "note")
                            .map(map)
                            .collect();
                        st.set_import_preview(ModelRc::new(VecModel::from(all)));
                        st.set_import_perf(ModelRc::new(VecModel::from(perf)));
                        st.set_import_bindings(ModelRc::new(VecModel::from(binds)));
                        st.set_import_notes(ModelRc::new(VecModel::from(notes)));
                        st.set_import_status(res.status.into());
                        st.set_import_ready(res.ready);
                        // an ATTEMPT just ran: it failed iff it produced nothing to apply. This (not "a path is
                        // present") is what earns the danger hint — the untried hint stays neutral.
                        st.set_import_parse_failed(!res.ready);
                        if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                            sh.borrow_mut().pending_import = res.imported;
                        }
                    });
                },
            );
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        // NATIVE FILE PICKER — opens the real Windows file-open dialog (filtered to .synapse3 /
        // .ChromaEffects) on a worker thread, then fills the path field and auto-parses.
        app.global::<State>().on_browse_import(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // one dialog at a time — a second click would stack a second PowerShell picker.
                if st.get_import_status().as_str() == "opening file picker…" {
                    return;
                }
                st.set_import_status("opening file picker…".into());
                crate::filedlg::pick_synapse_export(&app, |app, path| {
                    let st = app.global::<State>();
                    if path.is_empty() {
                        st.set_import_status("no file selected.".into());
                        return;
                    }
                    st.set_import_path(path.clone().into());
                    // auto-parse the picked file immediately.
                    st.invoke_parse_import(path.into());
                });
            }
        });
    });
    bind(app, &shared, |app, sh| {
        static IMPORT_APPLYING: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_import(move || {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let Some(imp) = sh.borrow().pending_import.clone() else {
                let msg = "nothing parsed";
                st.set_import_status(msg.into());
                st.set_status_line(msg.into());
                return;
            };
            if IMPORT_APPLYING
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_err()
            {
                return;
            }
            st.set_import_status("importing profile\u{2026}".into());
            let back = w.clone();
            crate::worker::spawn_notify(
                "neuron-import-apply",
                move || migrate::apply(&imp),
                move |maybe| {
                    // Release before event-loop dispatch so closing the window can never leak `true`.
                    IMPORT_APPLYING.store(false, std::sync::atomic::Ordering::Release);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(app) = back.upgrade() else { return };
                        let st = app.global::<State>();
                        let res = maybe.unwrap_or_else(|| {
                            Err("import apply worker failed to start".to_string())
                        });
                        match res {
                            Ok(msg) => {
                                if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
                                    {
                                        let mut s = sh.borrow_mut();
                                        s.rt.reload_profiles(); // apply wrote profiles/*.toml straight to disk
                                        s.pending_import = None; // the one-time flow is consumed
                                    }
                                    refresh_profiles(&app, &sh);
                                    refresh_rules(&app, &sh);
                                }
                                crate::dispatch::request_reload(); // imported sidecar binds go live now
                                st.set_import_ready(false);
                                st.set_import_preview(ModelRc::new(VecModel::<ImportLine>::default()));
                                st.set_import_perf(ModelRc::new(VecModel::<ImportLine>::default()));
                                st.set_import_bindings(ModelRc::new(VecModel::<ImportLine>::default()));
                                st.set_import_notes(ModelRc::new(VecModel::<ImportLine>::default()));
                                st.set_import_path("".into());
                                st.set_import_status(
                                    "Pick a Synapse export (.synapse3 / .ChromaEffects).".into(),
                                );
                                st.set_status_line(
                                    format!("{msg} · press apply on the profile to make it live").into(),
                                );
                                st.set_import_open(false);
                                // land the user ON the imported profile, where the next press is obvious
                                // — profiles are a SHEET now (a global affordance), so open it.
                                st.set_profile_sheet_open(true);
                            }
                            Err(msg) => {
                                // failure keeps the wizard open and armed so the user can see + retry;
                                // the error lives on the wizard's OWN line, not just the global strip.
                                st.set_import_status(msg.clone().into());
                                st.set_status_line(msg.into());
                            }
                        }
                    });
                },
            );
        });
    });

    // ── Macro authoring (Python: check syntax -> save+register -> test run) ──
    // CHECK: pure AST syntax + source-owned BOUND/RAW policy (no execution).
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_macro_check(move |src| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_macro_busy() {
                    return;
                }
                st.set_macro_busy(true);
                st.set_macro_status("checking macro…".into());
                let source = src.to_string();
                let back = app.as_weak();
                let release_w = app.as_weak();
                crate::worker::spawn_guarded(
                    "neuron-glue-macrochk",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_macro_busy(false);
                            }
                        });
                    },
                    move || {
                    let result = neuron::macros::macro_host().check(&source);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            match result {
                                Ok(defs) => {
                                    let has_entry = defs.iter().any(|d| d == "macro" || d == "main");
                                    let lines: Vec<SharedString> =
                                        defs.iter().map(|d| format!("def {d}").into()).collect();
                                    st.set_macro_dryrun(ModelRc::new(VecModel::from(lines)));
                                    st.set_macro_status(
                                        if has_entry {
                                            "compiler ok — has a macro(ctx) entry. Save to register, Test to run.".into()
                                        } else {
                                            "compiler ok — but no `def macro(ctx):` entry point yet".to_string()
                                        }
                                        .into(),
                                    );
                                }
                                Err(e) => {
                                    st.set_macro_dryrun(ModelRc::new(VecModel::<SharedString>::default()));
                                    st.set_macro_status(format!("check failed: {}", first_line(&e)).into());
                                }
                            }
                        }
                    });
                    },
                );
            }
        });
    });
    // REFRESH MACRO BLOCKS: parse the editor source into the flat node-blocks model behind the visual
    // constructor. Mirrors `on_macro_check`'s structure — `parse_macro` blocks up to FIRE_BUDGET so it
    // runs OFF the UI thread and posts back via `invoke_from_event_loop`. A SYNTAX error KEEPS the last
    // good blocks (the canvas "works with errors" — it never blanks mid-type) and shows "line N: msg"
    // above them; a HOST error (no python / pipe broken) shows a gentle line. Empty/whitespace source
    // clears the blocks with no error and no thread spawn.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_refresh_macro_blocks(move |src| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let source = src.to_string();
                // Empty source is a fresh BOUND document with no module baggage.
                if source.trim().is_empty() {
                    with_shared(|sh| {
                        sh.borrow_mut().macro_doc = MacroDocument {
                            mode: MacroMode::Bound,
                            prefix: String::new(),
                            header: "def macro(ctx):\n".into(),
                            body: Vec::new(),
                            suffix: String::new(),
                        };
                    });
                    let mut blocks = Vec::new();
                    flatten_macro(&[], 0, "", &mut blocks);
                    st.set_macro_blocks(ModelRc::new(VecModel::from(blocks)));
                    st.set_macro_parse_error("".into());
                    st.set_macro_raw(false);
                    st.set_macro_parsing(false);
                    return;
                }
                // one parse in flight at a time — a fast typist would otherwise stack worker threads.
                if st.get_macro_parsing() {
                    return;
                }
                st.set_macro_parsing(true);
                let back = app.as_weak();
                let release_w = app.as_weak();
                crate::worker::spawn_guarded(
                    "neuron-glue-macroparse",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_macro_parsing(false);
                            }
                        });
                    },
                    move || {
                    let result = neuron::macros::parse_document(&source);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            match result {
                                Ok(doc) => {
                                    let mut blocks = Vec::new();
                                    flatten_macro(&doc.body, 0, "", &mut blocks);
                                    st.set_macro_blocks(ModelRc::new(VecModel::from(blocks)));
                                    st.set_macro_parse_error("".into());
                                    st.set_macro_raw(doc.mode == MacroMode::Raw);
                                    with_shared(|sh| sh.borrow_mut().macro_doc = doc.clone());
                                }
                                // KEEP the last blocks — the canvas stays readable while you fix the line.
                                Err(neuron::macros::ParseError::Syntax { line, msg }
                                | neuron::macros::ParseError::Policy { line, msg }) => {
                                    st.set_macro_parse_error(
                                        format!("line {line}: {}", first_line(&msg)).into(),
                                    );
                                }
                                Err(neuron::macros::ParseError::Host { msg }) => {
                                    st.set_macro_parse_error(
                                        format!("couldn't read the blocks: {}", first_line(&msg))
                                            .into(),
                                    );
                                }
                            }
                        }
                    });
                    },
                );
            }
        });
    });
    // ── CANVAS EDIT-OPS — the direct-manipulation builder. Each mutates the working tree (the source
    // of truth in Shared), then regenerates `macro-source` + re-flattens `macro-blocks` synchronously
    // (pure Rust, no Python). The canvas updates instantly and the code view stays in lockstep. ──

    // EDIT-STEP: set the addressed node's editable param from `value`. For TEXT-ish Value params
    // (type/copy/notify text, open command, focus window) the field IS the string, so set a `Str`
    // literal. For EXPRESSION Value params (cond/count/source/ms/scroll/coords) the user types a
    // Python expr, so set a `Raw` verbatim — the next code-parse normalizes it into the typed Value
    // shape. Non-Value params keep sensible setters (press splits on +/,/space; click/key take the
    // name; raw is verbatim). A path that doesn't resolve (a stale row mid-reflow) is a no-op — never
    // a panic.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_edit_step(move |path, value| {
            if let Some(app) = w.upgrade() {
                let mut shared = sh.borrow_mut();
                if let Some(node) = node_at_path(&mut shared.macro_doc.body, &path) {
                    let v = value.to_string();
                    edit_node_value(node, v);
                    let doc = shared.macro_doc.clone();
                    drop(shared);
                    // VALUE-ONLY: refresh the source (the code view + has-ask), but DON'T re-flatten —
                    // re-setting `macro-blocks` would rebuild this field and steal its caret/focus. The
                    // field already shows the typed text; the model re-reads the tree on the next
                    // structural edit. This is the commit-on-blur + no-cursor-jank fix.
                    regenerate_source_only(&app.global::<State>(), &doc);
                }
            }
        });
    });
    // ADD-STEP: append a fresh default node of `kind` to the body at the insert context ("" root, or
    // "<askpath>.yes"/".no"). A fresh `ask` brings its own empty branches (each with its own +add).
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_add_step(move |insert, kind| {
            if let Some(app) = w.upgrade() {
                let Some(node) = default_node(&kind) else {
                    return;
                };
                let mut shared = sh.borrow_mut();
                if let Some(body) = body_at_context(&mut shared.macro_doc.body, &insert) {
                    body.push(node);
                    // the new node's PATH — the focus-on-add target. Root context ("") makes a bare
                    // index ("3"); a branch context ("1.yes") makes "1.yes.<idx>". For an `ask` this is
                    // its own path, whose step field is the question — exactly what we want focused.
                    let new_idx = body.len() - 1;
                    let focus_path = if insert.is_empty() {
                        new_idx.to_string()
                    } else {
                        format!("{insert}.{new_idx}")
                    };
                    let doc = shared.macro_doc.clone();
                    drop(shared);
                    let st = app.global::<State>();
                    // re-flatten FIRST (structure changed → the new row must exist), THEN arm the focus
                    // target so the freshly-rendered field's `init` finds it and grabs the caret. A
                    // `raw` (code) step renders no inline field — it's edited in the code view — so skip
                    // arming focus for it (nothing to focus; leaving the target set would be untidy).
                    regenerate_from_document(&st, &doc);
                    if kind != "raw" {
                        st.set_macro_focus_path(focus_path.into());
                    }
                }
            }
        });
    });
    // DELETE-STEP: remove the addressed node (an ask takes its whole yes/no subtree with it).
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_delete_step(move |path| {
            if let Some(app) = w.upgrade() {
                let mut shared = sh.borrow_mut();
                if let Some((body, idx)) = parent_body_and_index(&mut shared.macro_doc.body, &path) {
                    body.remove(idx);
                    let doc = shared.macro_doc.clone();
                    drop(shared);
                    regenerate_from_document(&app.global::<State>(), &doc);
                }
            }
        });
    });
    // MOVE-STEP: reorder a node within its OWN body (dir -1 up / +1 down), clamped at the ends.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_move_step(move |path, dir| {
            if let Some(app) = w.upgrade() {
                let mut shared = sh.borrow_mut();
                if let Some((body, idx)) = parent_body_and_index(&mut shared.macro_doc.body, &path) {
                    let target = idx as i32 + dir;
                    if target >= 0 && (target as usize) < body.len() {
                        body.swap(idx, target as usize);
                        let doc = shared.macro_doc.clone();
                        drop(shared);
                        regenerate_from_document(&app.global::<State>(), &doc);
                    }
                }
            }
        });
    });
    // SAVE: persist macros/scripts/<name>.py and register it into the warm sidecar.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_macro_save(move |name, src| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let name = name.trim().to_string();
                if name.is_empty() {
                    st.set_macro_status("name the macro first".into());
                    return;
                }
                if st.get_macro_busy() {
                    return;
                }
                st.set_macro_busy(true);
                st.set_macro_status(format!("registering '{name}'…").into());
                let source = src.to_string();
                let back = app.as_weak();
                let release_w = app.as_weak();
                // register blocks up to FIRE_BUDGET for the ack — off the UI thread.
                crate::worker::spawn_guarded(
                    "neuron-glue-macrosave",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_macro_busy(false);
                            }
                        });
                    },
                    move || {
                    let res = neuron::macros::macro_host().register(&name, &source);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            match res {
                                Ok(()) => st.set_macro_status(
                                    format!(
                                        "saved + registered '{name}' — bind it as a python macro"
                                    )
                                    .into(),
                                ),
                                Err(e) => st.set_macro_status(
                                    format!("save failed: {}", first_line(&e)).into(),
                                ),
                            }
                            // the saved macro may have gained/lost a `neuron.ask` — refresh the registry.
                            refresh_beacon_macros(&app);
                            // and its name/summary/steps may have changed — refresh the catalog too.
                            refresh_macro_catalog(&app);
                        }
                    });
                    },
                );
            }
        });
    });
    // TEST BEACON (SYSTEM panel): MOCK-fire the macro so its REAL `neuron.ask` raises the beacon, but
    // input is forced disarmed for that fire — every key/type/run/click no-ops. "See it, answer it,
    // nothing real happens." Non-blocking; the strip + answer wheel ride the live presenter.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_test_beacon(move |id| {
            let id = id.trim().to_string();
            if id.is_empty() {
                return;
            }
            let Some(test) = crate::beacon::TestBeaconPermit::claim() else {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_status_line(
                        "a beacon test is already running".into(),
                    );
                }
                return;
            };
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_status_line(
                    format!("previewing beacons for '{id}' — requires BOUND mode")
                        .into(),
                );
            }
            let back = w.clone();
            test.run(
                "neuron-glue-testbeacon",
                move || {
                    let host = neuron::macros::macro_host();
                    let Some((_, src)) = neuron::macros::macro_host::scan_macro_dir()
                        .into_iter()
                        .find(|(mid, _)| *mid == id)
                    else {
                        return format!("macro '{id}' not found on disk");
                    };
                    let ctx = neuron::macros::Context::capture();
                    // Preview the file itself instead of re-registering it: a test button must never
                    // mutate the live registry or durable source merely to show a beacon.
                    host.invoke_source_mock(&id, &src, &ctx)
                },
                move |result: Option<String>| {
                    let msg = result.unwrap_or_else(|| "worker failed to start".to_string());
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            app.global::<State>()
                                .set_status_line(format!("beacon test \u{00b7} {msg}").into());
                        }
                    });
                },
            );
        });
    });
    // TEST ASKS (macro editor): the SAFE, learn-by-doing companion to "test run". Mock-fires the LIVE
    // editor source directly so ONLY its neuron.ask() beacons rise (input forced disarmed — no real
    // effects), reusing the EXACT SYSTEM→BEACONS pipeline. A curious user discovers the ask/beacon
    // system by seeing it: write an ask, click, watch the strip rise, answer it. No explanatory wall.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_test_asks(move |name, source| {
            let source = source.to_string();
            // belt-and-suspenders: the button only shows once an ask exists, but guard regardless.
            if !source.contains("neuron.ask") {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_macro_status(
                        "add a neuron.ask(\"…\") (the 'ask' chip), then Test asks previews its beacon".into(),
                    );
                }
                return;
            }
            let id = {
                let n = name.trim();
                if n.is_empty() { "draft".to_string() } else { n.to_string() }
            };
            let Some(test) = crate::beacon::TestBeaconPermit::claim() else {
                if let Some(app) = w.upgrade() {
                    app.global::<State>().set_status_line(
                        "a beacon test is already running".into(),
                    );
                }
                return;
            };
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_macro_status(
                    "previewing asks — answer the beacon at your cursor".into(),
                );
            }
            let back = w.clone();
            test.run(
                "neuron-glue-testasks",
                move || {
                    let host = neuron::macros::macro_host();
                    let ctx = neuron::macros::Context::capture();
                    host.invoke_source_mock(&id, &source, &ctx)
                },
                move |result: Option<String>| {
                    let msg = result.unwrap_or_else(|| "worker failed to start".to_string());
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            app.global::<State>()
                                .set_macro_status(format!("ask preview \u{00b7} {msg}").into());
                        }
                    });
                },
            );
        });
    });
    // editor source changed -> recompute whether it contains an ask (gates the self-surfacing "test
    // asks" button). The check lives here in Rust because Slint 1.16 has no string.contains.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_note_macro_source(move |s| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                st.set_macro_has_ask(s.contains("neuron.ask"));
                if let Ok(mode) = neuron::macros::mode_from_source(&s) {
                    st.set_macro_raw(mode == MacroMode::Raw);
                }
            }
        });
    });
    // RAW is compiler metadata, not a preference: edit the one source directive then feed the result
    // back through the same document parser that code-view edits use.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_macro_raw(move |on| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let mode = if on { MacroMode::Raw } else { MacroMode::Bound };
                let source = neuron::macros::set_source_mode(&st.get_macro_source(), mode);
                st.set_macro_raw(on);
                if st.get_macro_code_view() {
                    st.set_macro_source_dirty(true);
                }
                st.set_macro_source(source.clone().into());
                st.invoke_refresh_macro_blocks(source.into());
            }
        });
    });
    // REVEAL the macros folder in the OS file manager (created if missing) — the "drop a .py here"
    // affordance. Cross-platform via open_in_file_manager (explorer / open / xdg-open).
    // REVEAL the strokelab output folder — clicking a "saved strokes/…" line opens ./strokes/.
    bind(app, &shared, |app, _sh| {
        app.global::<State>()
            .on_reveal_strokes(reveal_strokes_folder);
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_reveal_macros(move || {
            reveal_macros_folder();
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_macro_status(
                    "opened the macros folder \u{2014} drop .py files in, then Reload".into(),
                );
            }
        });
    });
    // OPEN a catalog macro INTO the editor (click-to-load): set name + source from disk and re-parse.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_open_macro(move |id| {
            if let Some(app) = w.upgrade() {
                load_macro_into_editor(&app, id.trim());
            }
        });
    });
    // DELETE from the WORKSHOP catalog card (the ✕, confirmed in the UI by a click-to-arm then a second
    // click): remove the macro's .py from disk, then refresh the catalog (the card vanishes) + the beacon
    // list. Same core path as the SYSTEM-panel `on_delete_beacon`, but it re-reads the WORKSHOP grid.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_delete_macro(move |id| {
            let id = id.trim().to_string();
            if id.is_empty() {
                return;
            }
            let Some(app) = w.upgrade() else { return };
            app.global::<State>()
                .set_macro_status(format!("deleting macro {id}\u{2026}").into());
            let back = w.clone();
            let id_done = id.clone();
            crate::worker::spawn_notify(
                "neuron-glue-macrodel",
                move || neuron::macros::macro_host::delete_macro(&id),
                move |maybe| {
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(app) = back.upgrade() else { return };
                        let st = app.global::<State>();
                        match maybe {
                            Some(Ok(())) => {
                                refresh_macro_catalog(&app);
                                refresh_beacon_macros(&app);
                                st.set_macro_status(format!("deleted macro {id_done}").into());
                            }
                            Some(Err(e)) => {
                                st.set_macro_status(format!("delete failed: {e}").into());
                            }
                            None => {
                                st.set_macro_status("delete failed: worker failed to start".into());
                            }
                        }
                    });
                },
            );
        });
    });
    // RELOAD from disk — the "no janky live-update; press reload" path. Re-scans macros/scripts/,
    // registers every file (so dropped-in / externally-edited macros go live + bindable now), rebuilds
    // the catalog + the SYSTEM beacon list, and re-reads the OPEN macro from disk if it still exists.
    // The scan+register loop blocks up to FIRE_BUDGET per macro, so it runs off the UI thread.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_reload_macros(move || {
            if let Some(app) = w.upgrade() {
                app.global::<State>()
                    .set_macro_status("reloading macros from disk\u{2026}".into());
                let back = app.as_weak();
                // "reloading…" was just posted above — a spawn refusal must correct it (spawn_notify's
                // `None`) or the status line would read "reloading" forever with nothing ever landing.
                crate::worker::spawn_notify(
                    "neuron-glue-macroload",
                    move || {
                        let host = neuron::macros::macro_host();
                        let found = neuron::macros::macro_host::scan_macro_dir();
                        for (id, src) in &found {
                            let _ = host.register(id, src);
                        }
                        found.len()
                    },
                    move |count: Option<usize>| {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = back.upgrade() {
                                let st = app.global::<State>();
                                match count {
                                    Some(count) => {
                                        refresh_macro_catalog(&app);
                                        refresh_beacon_macros(&app);
                                        // re-read the open macro from disk so external edits / a same-name
                                        // drag-in show without a restart (it overwrites the status; set
                                        // ours after).
                                        let open = st.get_macro_name().to_string();
                                        let open = open.trim();
                                        if !open.is_empty()
                                            && neuron::macros::macro_host::load_macro(open).is_some()
                                        {
                                            load_macro_into_editor(&app, open);
                                        }
                                        st.set_macro_status(
                                            format!("reloaded {count} macro(s) from disk").into(),
                                        );
                                    }
                                    None => {
                                        st.set_macro_status("reload failed to start".into());
                                    }
                                }
                            }
                        });
                    },
                );
            }
        });
    });
    // DELETE BEACON (SYSTEM panel): remove the source and evict the warm registry immediately, then
    // refresh the catalog. A deleted macro must stop existing now, not after a process restart.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_delete_beacon(move |id| {
            let id = id.trim().to_string();
            if id.is_empty() {
                return;
            }
            let Some(app) = w.upgrade() else { return };
            app.global::<State>()
                .set_status_line(format!("deleting macro {id}\u{2026}").into());
            let back = w.clone();
            let id_done = id.clone();
            crate::worker::spawn_notify(
                "neuron-glue-macrodel",
                move || neuron::macros::macro_host::delete_macro(&id),
                move |maybe| {
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(app) = back.upgrade() else { return };
                        let st = app.global::<State>();
                        match maybe {
                            Some(Ok(())) => {
                                refresh_beacon_macros(&app);
                                refresh_macro_catalog(&app);
                                st.set_status_line(format!("deleted macro {id_done}").into());
                            }
                            Some(Err(e)) => {
                                st.set_status_line(format!("delete failed: {e}").into());
                            }
                            None => {
                                st.set_status_line("delete failed: worker failed to start".into());
                            }
                        }
                    });
                },
            );
        });
    });
    // TEST: run the editor source ONCE against the live context without saving or registering it.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_macro_test(move |name, src| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let name = if name.trim().is_empty() {
                    "__test__".to_string()
                } else {
                    name.trim().to_string()
                };
                if st.get_macro_busy() {
                    return;
                }
                st.set_macro_busy(true);
                st.set_macro_status("running once…".into());
                let source = src.to_string();
                let back = app.as_weak();
                let release_w = app.as_weak();
                crate::worker::spawn_guarded(
                    "neuron-glue-macrotest",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_macro_busy(false);
                            }
                        });
                    },
                    move || {
                    let host = neuron::macros::macro_host();
                    let ctx = neuron::macros::Context::capture();
                    let result = host.invoke_source(&name, &source, &ctx);
                    let log = host.drain_log();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            st.set_macro_status(result.into());
                            let lines: Vec<SharedString> =
                                log.into_iter().map(Into::into).collect();
                            st.set_macro_dryrun(ModelRc::new(VecModel::from(lines)));
                        }
                    });
                    },
                );
            }
        });
    });

    // ── Diagnostics (the in-app test bench) ──────────────────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_run_diagnostics(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_diag_running() {
                    return; // one bench run at a time
                }
                st.set_diag_running(true);
                st.set_diag_summary("probing…".into());
                // the probes do real device round-trips (seconds on an asleep wireless mouse) —
                // they run OFF the UI thread so the bench never freezes the instrument. The
                // probes are read-only and everything they need loads from disk, so a fresh
                // Runtime on the worker carrying the FULL selection identity is identical.
                // All three legs matter: pid+unit pin the physical device, and the dialect pins
                // the SELECTED control plane — one unit can expose several protocol families on
                // one pid, and an empty dialect resolves to "any family" (whichever enumerates
                // first), so the bench would probe a plane the user never picked. This is the one
                // worker that RECONSTRUCTS selection state instead of sharing the live runtime,
                // which is exactly how the (pid, unit, dialect) identity migration missed it.
                let (pid, unit, dialect) = {
                    let s = sh.borrow();
                    (
                        s.rt.selected_pid,
                        s.rt.selected_unit.clone(),
                        s.rt.selected_dialect.clone(),
                    )
                };
                let back = app.as_weak();
                let release_w = app.as_weak();
                crate::worker::spawn_guarded(
                    "neuron-glue-diag",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_diag_running(false);
                            }
                        });
                    },
                    move || {
                    let mut rt = AppRuntime::load();
                    rt.selected_pid = pid;
                    rt.selected_unit = unit;
                    rt.selected_dialect = dialect;
                    let probes = rt.run_diagnostics();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            let pass = probes.iter().filter(|p| p.state == "pass").count();
                            let fail = probes.iter().filter(|p| p.state == "fail").count();
                            let skip = probes.iter().filter(|p| p.state == "skip").count();
                            let rows: Vec<DiagRow> = probes
                                .into_iter()
                                .map(|p| DiagRow {
                                    name: p.name.into(),
                                    detail: p.detail.into(),
                                    state: p.state.into(),
                                })
                                .collect();
                            st.set_diagnostics(ModelRc::new(VecModel::from(rows)));
                            st.set_diag_pass(pass as i32);
                            st.set_diag_fail(fail as i32);
                            st.set_diag_skip(skip as i32);
                            st.set_diag_summary(
                                format!("{pass} passed · {fail} failed · {skip} skipped").into(),
                            );
                        }
                    });
                    },
                );
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_copy_diagnostics(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                use std::fmt::Write as _;
                let mut out = format!("Neuron Diagnostics: {}\n", st.get_diag_summary());
                for row in st.get_diagnostics().iter() {
                    let _ = writeln!(out, "- [{}] {}: {}", row.state, row.name, row.detail);
                }
                if neuron::pocket::copy_text(out.trim_end()) {
                    st.set_status_line("diagnostics summary copied".into());
                } else {
                    st.set_status_line("could not copy diagnostics summary".into());
                }
            }
        });
    });

    // ── Settings ─────────────────────────────────────────────────────────
    // Serialized hardware safety-stance worker (`neuron-stance`): `buttonfw::set_stance` enumerates
    // HID devices and performs synchronous feature-report restores under `OPERATIONS`, which can take
    // 20ms–5s+. Keep Desired vs. Applied strictly separated: show pending feedback immediately on
    // the UI thread, and only flip the authoritative safety toggles once the worker confirms.
    enum StanceCmd {
        WritesPaused { gen: u64, pause_seq: u64, paused: bool, stopped_anim: bool, back: slint::Weak<AppWindow> },
        InputArmed { gen: u64, armed: bool, back: slint::Weak<AppWindow> },
    }
    struct InFlightGuard(&'static std::sync::atomic::AtomicUsize);
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
    static STANCE_SVC: crate::worker::Service<StanceCmd> = crate::worker::Service::new();
    static STANCE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static PAUSED_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static ARMED_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static STANCE_DESIRED_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static STANCE_DESIRED_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn stance_tx() -> Option<std::sync::mpsc::Sender<StanceCmd>> {
        crate::worker::service_sender(&STANCE_SVC, "neuron-stance", |rx| {
            crate::worker::drain(rx, "neuron-stance", |cmd| match cmd {
                StanceCmd::WritesPaused { gen, pause_seq, paused, stopped_anim, back } => {
                    let guard = InFlightGuard(&PAUSED_IN_FLIGHT);
                    let transition_error =
                        crate::buttonfw::set_stance_with_seq(neuron::action::input_armed(), Some((pause_seq, paused))).err();
                    let armed = neuron::action::input_armed();
                    let actual_paused = neuron::writes::writes_paused();
                    neuron::macros::macro_host().set_armed(armed);
                    drop(guard);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            let live_paused = neuron::writes::writes_paused();
                            st.set_writes_paused(live_paused);
                            st.set_input_armed(armed);
                            let latest = STANCE_GEN.load(std::sync::atomic::Ordering::Acquire) == gen;
                            if stopped_anim && latest {
                                st.set_applied_effect(-1);
                                st.set_compositing(false);
                            }
                            if !actual_paused && !live_paused && latest {
                                with_shared(|sh| {
                                    reapply_all_boards(&app, sh);
                                });
                            }
                            if latest {
                                st.set_status_line(
                                    if let Some(e) = transition_error {
                                        format!("button stock restore failed: {e}")
                                    } else if stopped_anim {
                                        "writes PAUSED — animation stopped".to_string()
                                    } else {
                                        format!("writes {}", if actual_paused { "PAUSED" } else { "armed" })
                                    }
                                    .into(),
                                );
                            }
                        }
                    });
                }
                StanceCmd::InputArmed { gen, armed: want_armed, back } => {
                    let guard = InFlightGuard(&ARMED_IN_FLIGHT);
                    let restore_error =
                        crate::buttonfw::set_stance_with_seq(want_armed, None).err();
                    let armed = neuron::action::input_armed();
                    neuron::macros::macro_host().set_armed(armed);
                    if armed {
                        crate::worker::spawn_detached("neuron-macro-warm", || {
                            let _ = neuron::macros::macro_host().ensure_warm();
                        });
                    }
                    drop(guard);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            st.set_input_armed(armed);
                            if STANCE_GEN.load(std::sync::atomic::Ordering::Acquire) == gen {
                                let status = if armed {
                                    "INPUT ARMED — remaps + macros now fire real keystrokes".to_string()
                                } else if let Some(e) = restore_error {
                                    format!("input disarmed; button stock restore failed: {e}")
                                } else {
                                    "safe-mode — input disarmed (simulate only)".to_string()
                                };
                                st.set_status_line(status.into());
                            }
                        }
                    });
                }
            });
        })
    }

    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_toggle_writes_paused(move || {
            if let Some(app) = w.upgrade() {
                let current_paused = if PAUSED_IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) > 0 {
                    STANCE_DESIRED_PAUSED.load(std::sync::atomic::Ordering::Acquire)
                } else {
                    neuron::writes::writes_paused()
                };
                let paused = !current_paused;
                let pause_seq = crate::buttonfw::request_writes_paused(paused);
                STANCE_DESIRED_PAUSED.store(paused, std::sync::atomic::Ordering::Release);
                let stopped_anim = {
                    let mut s = sh.borrow_mut();
                    // Stop streaming immediately on the UI thread (non-blocking atomic flag).
                    let stopped = paused && s.rt.any_animating();
                    if stopped {
                        s.rt.stop_all_animation();
                    }
                    stopped
                };
                let st = app.global::<State>();
                if paused {
                    st.set_writes_paused(true);
                }
                if stopped_anim {
                    st.set_applied_effect(-1);
                    st.set_compositing(false);
                }
                st.set_status_line(
                    if paused {
                        "writes PAUSED — confirming stock buttons…"
                    } else {
                        "resuming writes…"
                    }
                    .into(),
                );
                let gen = STANCE_GEN
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    .wrapping_add(1);
                PAUSED_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if stance_tx()
                    .and_then(|tx| tx.send(StanceCmd::WritesPaused {
                        gen,
                        pause_seq,
                        paused,
                        stopped_anim,
                        back: app.as_weak(),
                    }).ok())
                    .is_none()
                {
                    PAUSED_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    st.set_status_line(
                        if paused {
                            "writes PAUSED — safety worker unavailable"
                        } else {
                            "safety worker unavailable"
                        }
                        .into(),
                    );
                }
            }
        });
    });
    // SAFE-MODE / arm-input gate — the ONE callback for the ONE gate (the header pill and the
    // Settings toggle both call it; one path, one wording).
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_toggle_input_armed(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if !cfg!(windows) {
                    st.set_status_line("live input needs a Linux backend".into());
                    return;
                }
                let current_armed = if ARMED_IN_FLIGHT.load(std::sync::atomic::Ordering::Acquire) > 0 {
                    STANCE_DESIRED_ARMED.load(std::sync::atomic::Ordering::Acquire)
                } else {
                    neuron::action::input_armed()
                };
                let armed = !current_armed;
                STANCE_DESIRED_ARMED.store(armed, std::sync::atomic::Ordering::Release);
                st.set_status_line(
                    if armed {
                        "arming input…"
                    } else {
                        "disarming input — restoring stock buttons…"
                    }
                    .into(),
                );
                let gen = STANCE_GEN
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    .wrapping_add(1);
                ARMED_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if stance_tx()
                    .and_then(|tx| tx.send(StanceCmd::InputArmed {
                        gen,
                        armed,
                        back: app.as_weak(),
                    }).ok())
                    .is_none()
                {
                    ARMED_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    st.set_status_line("safety worker unavailable".into());
                }
            }
        });
    });
    // LAUNCH mode — one selector over the two underlying truths (scheduled task + start-minimized
    // pref): 0 Manual · 1 Boot to tray · 2 Boot with window. Offloaded off the UI thread because
    // Windows scheduled-task registration spawns `powershell.exe` / `schtasks` (1–6s).
    struct AutostartCmd {
        gen: u64,
        mode: i32,
        back: slint::Weak<AppWindow>,
    }
    static AUTOSTART_SVC: crate::worker::Service<AutostartCmd> = crate::worker::Service::new();
    static LAUNCH_MODE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn autostart_tx() -> Option<std::sync::mpsc::Sender<AutostartCmd>> {
        crate::worker::service_sender(&AUTOSTART_SVC, "neuron-autostart", |rx| {
            crate::worker::drain(rx, "neuron-autostart", |cmd| {
                // Coalesce rapid selector clicks before spawning PowerShell / schtasks.
                if LAUNCH_MODE_GEN.load(std::sync::atomic::Ordering::Acquire) != cmd.gen {
                    return;
                }
                let msg = match cmd.mode {
                    1 => {
                        let a = crate::autostart::set(true);
                        format!("boot to tray — {a}")
                    }
                    2 => {
                        let a = crate::autostart::set(true);
                        format!("boot with window — {a}")
                    }
                    _ => crate::autostart::set(false),
                };
                // Re-derive from the real OS truth off-thread so a failed task write snaps back.
                let real_mode = launch_mode_now();
                let gen = cmd.gen;
                let back = cmd.back;
                let _ = slint::invoke_from_event_loop(move || {
                    if LAUNCH_MODE_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    if let Some(app) = back.upgrade() {
                        let st = app.global::<State>();
                        st.set_launch_mode(real_mode);
                        st.set_status_line(msg.into());
                    }
                });
            });
        })
    }
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_launch_mode(move |m| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                match m {
                    1 => {
                        let _ = crate::prefs::set_start_minimized(true);
                    }
                    2 => {
                        let _ = crate::prefs::set_start_minimized(false);
                    }
                    _ => {}
                }
                st.set_launch_mode(m);
                st.set_status_line("updating startup setting…".into());
                let gen = LAUNCH_MODE_GEN
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    .wrapping_add(1);
                if let Some(tx) = autostart_tx() { let _ = tx.send(AutostartCmd {
                    gen,
                    mode: m,
                    back: app.as_weak(),
                }); }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        // the try-buttons: open an instrument for real, right now — the playground IS the app.
        app.global::<State>().on_try_teleport(move || {
            crate::beacon::request_instrument(1);
            if let Some(app) = w.upgrade() {
                app.global::<State>()
                    .set_status_line("teleport primed \u{2014} hold your trigger and drag the ghost \u{00b7} rest on a window to peek \u{00b7} esc backs out".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_try_whiteboard(move || {
            let closing = crate::whiteboard::active();
            crate::beacon::request_instrument(2);
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_status_line(
                    if closing {
                        "whiteboard closing \u{2014} ink stays until you clear it"
                    } else {
                        "whiteboard opening \u{2014} hold your trigger to ink \u{00b7} esc closes (ink stays)"
                    }
                    .into(),
                );
            }
        });
    });
    // APPEARANCE — the interface accent recolours the WHOLE instrument live (Theme.accent + every
    // derived glow/line/dim/ink) and persists; re-read the saved truth so a junk hex snaps back.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_ui_accent(move |hex| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_ui_accent(hex.as_str());
                let saved = crate::prefs::ui_accent();
                app.global::<Theme>().set_accent(accent_color(&saved));
                refresh_selected_device_visual_current(&app);
                let st = app.global::<State>();
                sync_ui_accent_contrast(&st, &saved);
                st.set_ui_accent(saved.into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_typeface(move |slug| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_typeface(slug.as_str());
                app.global::<Theme>().set_typeface(crate::prefs::typeface().into());
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    // The weave accent retints the spellweaving cast preview (trail + radial sigils) and persists.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_weave_accent(move |hex| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_weave_accent(hex.as_str());
                let saved = crate::prefs::weave_accent();
                apply_weave_accent(&saved); // retint the LIVE spellweaving material
                schedule_material_cards(&app); // re-render the gallery off-thread so the tint shows smoothly
                let st = app.global::<State>();
                st.set_weave_accent_col(accent_color(&saved));
                st.set_weave_accent(saved.into());
                st.set_status_line(msg.into());
            }
        });
    });
    // LIVE hex preview — parse the in-progress field text WITHOUT committing (no prefs write, no
    // recolour, no status line). Drives the picker's preview swatch + validity hairline so a custom
    // hex shows its colour the instant it's complete, instead of leaving the user blind until Enter.
    // Same accept rule as the real commit (`normalize_hex`): 6 hex digits, optional leading '#'.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_preview_hex(move |hex| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let clean = hex.trim().trim_start_matches('#');
                let all_hex = clean.chars().all(|c| c.is_ascii_hexdigit());
                let ok = clean.len() == 6 && all_hex;          // complete + valid → morph the swatch
                st.set_hex_preview_ok(ok);
                st.set_hex_preview_bad(!all_hex || clean.len() > 6); // wrong char / overlong → danger; mid-typing stays neutral
                if ok {
                    st.set_hex_preview_col(accent_color(hex.as_str()));
                }
            }
        });
    });
    // PRISM picker — turn a (hue, brightness) point on the spectrum strip into a bare RRGGBB, morph
    // the live preview swatch, and stash the hex so a pointer-release commits it via the normal path.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_preview_hue(move |hue, bright| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let hex = prism_hex(hue, bright);
                st.set_hex_preview_col(accent_color(&hex));
                st.set_hex_preview_ok(true);
                st.set_hex_preview_bad(false);
                st.set_hue_pick_hex(hex.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_goto_page(move |p| {
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_page(p);
            }
        });
    });
    // GUIDE — the in-app help popup's tooltip->sticky->X state machine. Content is data-driven in
    // Slint (GuideContent); the glue is thin. `toggle` owns open + active-id + the opening anchor;
    // `make-sticky` flips to the pinned window; `move`/`close` are one-liners. On-screen CLAMPING
    // lives in the popup (it has the window dims), so these just store the requested values.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_guide_toggle(move |id, ax, ay| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // same book, already open -> toggle it off
                if st.get_guide_open() && st.get_guide_active_id() == id {
                    st.set_guide_open(false);
                    return;
                }
                st.set_guide_active_id(id);
                st.set_guide_active_tab(0); // always opens on the first tab
                st.set_guide_sticky(false); // opens as a click-away tooltip
                st.set_guide_x(ax); // anchored at the button; the popup clamps on-screen
                st.set_guide_y(ay);
                st.set_guide_open(true);
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_guide_make_sticky(move || {
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_guide_sticky(true);
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_guide_move(move |x, y| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                st.set_guide_x(x);
                st.set_guide_y(y);
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_guide_close(move || {
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_guide_open(false);
            }
        });
    });
    // RELIABILITY — phoenix arm/disarm (persisted, next-launch), a manual flight dump, open the log.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_phoenix(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_phoenix(v);
                let st = app.global::<State>();
                st.set_phoenix(crate::prefs::phoenix());
                st.set_status_line(msg.into());
            }
        });
    });
    // CONNECTIONS — the protocol host. The master toggle brings the whole host up or down
    // (persisted), then RE-APPLIES the selected board's lighting so the pixels' OWNER follows
    // the switch immediately: the host's base layer on open, the app's own stream on close.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_host_enabled(move |v| {
            if let Some(app) = w.upgrade() {
                if HOST_SWITCH_PENDING.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    app.global::<State>().set_status_line("connections transition already in progress…".into());
                    return;
                }
                let tokens = {
                    let mut s = sh.borrow_mut();
                    s.rt.stop_all_animation();
                    s.rt.lighting_stop_tokens()
                };
                crate::prefs::set_host_enabled(v);
                app.global::<State>().set_status_line(
                    if v { "opening connections…" } else { "closing connections…" }.into(),
                );
                let back = app.as_weak();
                crate::worker::spawn_notify("neuron-host-switch", move || {
                    crate::runtime::await_lighting_stop(&tokens).map(|()| {
                        let msg = crate::host::set_enabled(v);
                        let st = crate::host::status();
                        (msg, st)
                    })
                }, move |result| {
                    let _ = slint::invoke_from_event_loop(move || {
                        HOST_SWITCH_PENDING.store(false, std::sync::atomic::Ordering::Release);
                        if let Some(app) = back.upgrade() {
                            with_shared(|sh| {
                                let msg = match result {
                                    Some(Ok((msg, status))) => {
                                        refresh_host_status_from(&app, &status);
                                        if status.active == v {
                                            reapply_all_boards(&app, sh);
                                        }
                                        msg
                                    }
                                    Some(Err(error)) => {
                                        refresh_host_status(&app);
                                        error
                                    }
                                    None => {
                                        refresh_host_status(&app);
                                        "lighting ownership switch failed".into()
                                    }
                                };
                                app.global::<State>().set_status_line(msg.into());
                            });
                        }
                    });
                });
            }
        });
    });
    // Per-protocol gates: update pref + Slint state immediately, then offload server bind/drop/join
    // to `neuron-host-ops` and reconcile live status via `invoke_from_event_loop`.
    let make_status_cb = |back: slint::Weak<AppWindow>| -> Box<dyn FnOnce(crate::host::Status) + Send> {
        Box::new(move |status| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = back.upgrade() {
                    refresh_host_status_from(&app, &status);
                }
            });
        })
    };
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_chroma(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_chroma(v);
                let st = app.global::<State>();
                st.set_host_chroma(crate::prefs::host_chroma());
                st.set_status_line(msg.into());
                crate::host::request_apply_protocol_prefs(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    crate::chroma_lab::install(app);
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_openrgb(v);
                let st = app.global::<State>();
                st.set_host_openrgb(crate::prefs::host_openrgb());
                st.set_status_line(msg.into());
                crate::host::request_apply_protocol_prefs(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb_client(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_openrgb_client(v);
                let st = app.global::<State>();
                st.set_host_openrgb_client(crate::prefs::host_openrgb_client());
                st.set_status_line(msg.into());
                crate::host::request_apply_protocol_prefs(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb_client_addr(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_openrgb_client_addr(&v);
                let st = app.global::<State>();
                st.set_host_openrgb_client_addr(crate::prefs::host_openrgb_client_addr().into());
                st.set_status_line(msg.into());
                crate::host::request_reconnect_openrgb_client(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_obs(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_obs(v);
                let st = app.global::<State>();
                st.set_host_obs(crate::prefs::host_obs());
                st.set_status_line(msg.into());
                crate::host::request_apply_protocol_prefs(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    // OBS password — save it (masked; never echoed) and reconnect off-thread with the new secret.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_obs_password(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_obs_password(&v);
                app.global::<State>().set_status_line(msg.into());
                crate::host::request_reconnect_obs(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_retry_chroma_broker(move || {
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_status_line("requesting Chroma broker setup…".into());
                crate::host::request_retry_chroma_broker_setup(Some(make_status_cb(app.as_weak())));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_open_razer_runtime(move || {
            open_external("https://www.razer.com/chroma");
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                st.set_host_wyvrn_runtime_guide_open(true);
                st.set_status_line("opened Razer Chroma page — pick RAZER CHROMA APP only, then Continue as Guest".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_fetch_wyvrn_catalog(move || {
            if let Some(app) = w.upgrade() {
                crate::host::fetch_wyvrn_catalog();
                refresh_host_status_async(&app);
                app.global::<State>().set_status_line("fetching Razer WYVRN catalog…".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_test_haptics_pulse(move || {
            if let Some(app) = w.upgrade() {
                let back = app.as_weak();
                app.global::<State>().set_status_line("sending haptics pulse…".into());
                crate::host::request_test_haptics_pulse(None, Box::new(move |msg| {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            app.global::<State>().set_status_line(msg.into());
                        }
                    });
                }));
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_test_pad_pulse(move || {
            use slint::Model;
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let idx = st.get_selected_device();
            let target = if idx >= 0 {
                st.get_devices()
                    .row_data(idx as usize)
                    .filter(|row| row.kind == "pad")
                    .map(|row| row.id.to_string())
            } else {
                None
            };
            let Some(id) = target else {
                st.set_status_line("no controller selected".into());
                return;
            };
            st.set_status_line("sending controller pulse…".into());
            let back = app.as_weak();
            crate::host::request_test_haptics_pulse(Some(id), Box::new(move |msg| {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = back.upgrade() {
                        app.global::<State>().set_status_line(msg.into());
                    }
                });
            }));
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_haptics_profile(move |idx| {
            crate::host::set_haptics_profile(idx);
            let clamped = crate::host::haptics_profile_idx();
            let msg = crate::prefs::set_haptics_profile(clamped as u8);
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                st.set_host_haptics_profile(clamped);
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        static HAPTICS_SAVE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let w = app.as_weak();
        app.global::<State>().on_set_host_haptics_intensity(move |val| {
            crate::host::set_haptics_intensity(val);
            let clamped = crate::host::haptics_intensity();
            if let Some(app) = w.upgrade() {
                app.global::<State>().set_host_haptics_intensity(clamped);
            }
            let gen = HAPTICS_SAVE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel).wrapping_add(1);
            let w2 = w.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(250), move || {
                if HAPTICS_SAVE_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                    return;
                }
                let msg = crate::prefs::set_haptics_intensity(crate::host::haptics_intensity());
                if let Some(app) = w2.upgrade() {
                    app.global::<State>().set_status_line(msg.into());
                }
            });
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_haptic_device(move |id, enabled| {
            let msg = crate::prefs::set_host_haptic_device(id.as_str(), enabled);
            crate::host::apply_haptic_prefs();
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let model = st.get_host_haptic_devices();
                if let Some(vec) = model.as_any().downcast_ref::<VecModel<HapticDeviceRow>>() {
                    for i in 0..vec.row_count() {
                        if let Some(mut row) = vec.row_data(i) {
                            if row.id == id {
                                row.enabled = enabled;
                                vec.set_row_data(i, row);
                                break;
                            }
                        }
                    }
                }
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        static HAPTIC_DEV_SAVE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let w = app.as_weak();
        app.global::<State>().on_set_host_haptic_device_gain(move |id, val| {
            let clamped = if val.is_finite() { val.clamp(0.0, 1.0) } else { 1.0 };
            crate::host::set_haptic_device_gain_live(id.as_str(), clamped);
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let model = st.get_host_haptic_devices();
                if let Some(vec) = model.as_any().downcast_ref::<VecModel<HapticDeviceRow>>() {
                    for i in 0..vec.row_count() {
                        if let Some(mut row) = vec.row_data(i) {
                            if row.id == id {
                                row.gain = clamped;
                                vec.set_row_data(i, row);
                                break;
                            }
                        }
                    }
                }
            }
            let gen = HAPTIC_DEV_SAVE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel).wrapping_add(1);
            let id_owned = id.to_string();
            let w2 = w.clone();
            slint::Timer::single_shot(std::time::Duration::from_millis(250), move || {
                if HAPTIC_DEV_SAVE_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                    return;
                }
                let msg = crate::prefs::set_host_haptic_device_gain(&id_owned, clamped);
                if let Some(app) = w2.upgrade() {
                    app.global::<State>().set_status_line(msg.into());
                }
            });
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_wyvrn_preview_missing(move |on| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                st.set_host_wyvrn_preview_missing(on);
                refresh_host_status(&app);
                st.set_status_line(if on {
                    "previewing missing Razer runtime — real DLL is untouched".into()
                } else {
                    "exited preview — showing live WYVRN state".into()
                });
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_celebrate(move || {
            if let Some(app) = w.upgrade() {
                trigger_confetti(&app);
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_egg_tap(move |id| {
            thread_local! {
                static EGG: RefCell<crate::particles::SequenceEgg> = RefCell::new(crate::particles::SequenceEgg::default());
            }
            let Ok(id_u8) = u8::try_from(id) else { return };
            let hit = EGG.with(|e| e.borrow_mut().tap(id_u8, std::time::Instant::now()));
            if hit {
                if let Some(app) = w.upgrade() {
                    trigger_confetti(&app);
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_tick_particles(move |dt, vw, vh, fascia_y| {
            let Some(app) = w.upgrade() else { return };
            let st = app.global::<State>();
            let w = vw.max(320.0);
            let top = fascia_y.max(32.0);
            let shelves = [
                // Top fascia ledge (split with center gap so some confetti cascades down).
                crate::particles::Shelf { x: 0.0, y: top, w: w * 0.36, h: 4.0 },
                crate::particles::Shelf { x: w * 0.64, y: top, w: w * 0.36, h: 4.0 },
                // Content card / header ledges scaled to viewport width.
                crate::particles::Shelf { x: w * 0.08, y: (top + 118.0).min(vh - 96.0), w: w * 0.30, h: 4.0 },
                crate::particles::Shelf { x: w * 0.56, y: (top + 196.0).min(vh - 76.0), w: w * 0.34, h: 4.0 },
                crate::particles::Shelf { x: w * 0.14, y: (top + 286.0).min(vh - 56.0), w: w * 0.28, h: 4.0 },
            ];
            let live = crate::particles::tick(dt, w, vh.max(200.0), &shelves);
            if live.is_empty() {
                st.set_particles(ModelRc::new(VecModel::default()));
                st.set_particles_active(false);
                return;
            }
            let items: Vec<ParticleItem> = live
                .into_iter()
                .map(|p| ParticleItem {
                    x: p.x,
                    y: p.y,
                    w: p.w,
                    h: p.h,
                    angle: p.angle,
                    color: slint::Color::from_rgb_u8(p.color[0], p.color[1], p.color[2]),
                    opacity: p.opacity(),
                    round: p.is_round(),
                })
                .collect();
            st.set_particles(ModelRc::new(VecModel::from(items)));
        });
    });
    // VISITORS — how external paint (games via Chroma, tools via OpenRGB) combines with your own
    // lighting. Two independent lanes, one universal hands-off list, one "my lighting always wins"
    // switch. Each persists then pushes the live policy via `apply_protocol_prefs` (which refreshes
    // BOTH policies from prefs), then re-reads the truth back into the UI.
    // ── CHROMA (games) lane ──
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_chroma_mode(move |i| {
            if let Some(app) = w.upgrade() {
                let mode = match i {
                    0 => "replace",
                    2 => "boost",
                    3 => "tint",
                    _ => "merge",
                };
                let msg = crate::prefs::set_host_chroma_paint_mode(mode);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_chroma_mode(crate::prefs::host_chroma_paint_mode_index());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_chroma_strength(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_chroma_paint_strength(v.round() as u8);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_chroma_strength(f32::from(crate::prefs::host_chroma_paint_strength()));
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_chroma_fade(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_chroma_paint_fade_ms(v.round() as u32);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_chroma_fade(crate::prefs::host_chroma_paint_fade_ms() as f32);
                st.set_status_line(msg.into());
            }
        });
    });
    // ── OPENRGB (tools) lane ──
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb_mode(move |i| {
            if let Some(app) = w.upgrade() {
                let mode = match i {
                    0 => "replace",
                    2 => "boost",
                    3 => "tint",
                    _ => "merge",
                };
                let msg = crate::prefs::set_host_openrgb_paint_mode(mode);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_openrgb_mode(crate::prefs::host_openrgb_paint_mode_index());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb_strength(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_openrgb_paint_strength(v.round() as u8);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_openrgb_strength(f32::from(crate::prefs::host_openrgb_paint_strength()));
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_openrgb_fade(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_openrgb_paint_fade_ms(v.round() as u32);
                crate::host::request_apply_protocol_prefs(None);
                let st = app.global::<State>();
                st.set_host_openrgb_fade(crate::prefs::host_openrgb_paint_fade_ms() as f32);
                st.set_status_line(msg.into());
            }
        });
    });
    // ── UNIVERSAL hands-off device list (both lanes) ──
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_host_paint_device(move |id, enabled| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_paint_device(&id, enabled);
                crate::host::request_apply_protocol_prefs(None);
                refresh_host_paint_devices(&app);
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    // ── MY LIGHTING ALWAYS WINS — flip the base-layer band live. Persist, then re-apply EVERY
    // board's stack so `set_lighting` re-claims each surface at the new band (BASE ⇄ OVERRIDE);
    // the release+re-claim path in `set_lighting` handles the live band change. The suppressed
    // strips on LIGHTING update on their own next poll.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_host_base_always_wins(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_host_base_always_wins(v);
                reapply_all_boards(&app, &sh);
                let st = app.global::<State>();
                st.set_host_base_always_wins(crate::prefs::host_base_always_wins());
                st.set_status_line(msg.into());
            }
        });
    });
    // NOTIFICATIONS — master switch, placement, audio cue, per-event gates, and the test fire. Each
    // persists to app.toml then reloads the truth back into the UI (the house load→save→reload).
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_enabled(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_enabled(v);
                let st = app.global::<State>();
                st.set_notif_enabled(crate::prefs::notif_enabled());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_placement(move |slug| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_placement(slug.as_str());
                let st = app.global::<State>();
                st.set_notif_placement(crate::prefs::notif_placement().into());
                let (x, y) = crate::prefs::notif_pos();
                st.set_notif_x(x);
                st.set_notif_y(y);
                st.set_status_line(msg.into());
            }
        });
    });
    // a free, hand-dragged spot from the mock-screen placer — Rust canonicalises an exact preset
    // spot back to its slug, anything else persists as "custom"; the resolved (x,y) flows back.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_pos(move |x, y| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_pos(x, y);
                let st = app.global::<State>();
                st.set_notif_placement(crate::prefs::notif_placement().into());
                let (rx, ry) = crate::prefs::notif_pos();
                st.set_notif_x(rx);
                st.set_notif_y(ry);
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_audio(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_audio(v);
                let st = app.global::<State>();
                st.set_notif_audio(crate::prefs::notif_audio());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_volume(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_volume(v);
                let st = app.global::<State>();
                st.set_notif_volume(crate::prefs::notif_volume());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_sound(move |slug| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_sound(slug.as_str());
                let st = app.global::<State>();
                st.set_notif_sound(crate::prefs::notif_sound().into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_panel(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_panel(v);
                let st = app.global::<State>();
                st.set_notif_panel(crate::prefs::notif_panel());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_event(move |slug, v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_event(slug.as_str(), v);
                // one refresh re-reads every gate off prefs — no per-slug fan-out to drift
                refresh_ping_kinds(&app);
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_notif_stack(move |mode| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_notif_stack(mode.as_str());
                let st = app.global::<State>();
                st.set_notif_stack(crate::prefs::notif_stack().into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_test_notification(move || {
            if let Some(app) = w.upgrade() {
                let msg = crate::notifs::fire_test();
                app.global::<State>().set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_write_flight_dump(move || {
            if let Some(app) = w.upgrade() {
                crate::flight::dump_to_crash_log("manual snapshot");
                refresh_reliability(&app);
                app.global::<State>()
                    .set_status_line("flight snapshot appended to neuron-crash.log".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_open_crash_log(move || {
            if let Some(app) = w.upgrade() {
                open_crash_log();
                app.global::<State>()
                    .set_status_line("opened neuron-crash.log".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_report_bug(move |what, for_agent| {
            if let Some(app) = w.upgrade() {
                crate::bugreport::start(&app, what.to_string(), for_agent);
            }
        });
    });
    // SPELLWEAVING MATERIAL — pick the cast's physics; animate the gallery swatches.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_weave_material(move |slug| {
            if let Some(app) = w.upgrade() {
                let surface = crate::weave::Surface::from_slug(slug.as_str());
                crate::weave::set_weave_surface(surface); // rebuild the live recipe (keeps the accent)
                let msg = crate::prefs::set_weave_material(surface.slug());
                let st = app.global::<State>();
                st.set_weave_material(surface.slug().into());
                refresh_weave_knobs(&app); // the new material surfaces its own knobs
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_weave_knob(move |i, v| {
            if let Some(app) = w.upgrade() {
                crate::weave::set_weave_knob(i as usize, v); // reshape the live substance
                                                             // patch JUST this row in place — a full model rebuild mid-drag re-instantiates the
                                                             // slider and makes it feel horrible. Re-read the clamped value and set one row.
                if let Some((label, value, min, max)) =
                    crate::weave::weave_knobs().into_iter().nth(i as usize)
                {
                    let model = app.global::<State>().get_weave_knobs();
                    if let Some(vm) = model.as_any().downcast_ref::<VecModel<KnobRow>>() {
                        vm.set_row_data(
                            i as usize,
                            KnobRow {
                                label: label.into(),
                                value,
                                min,
                                max,
                            },
                        );
                    }
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_reset_weave_material(move || {
            if let Some(app) = w.upgrade() {
                crate::weave::reset_weave_knobs();
                refresh_weave_knobs(&app); // re-seed the sliders with the defaults
                app.global::<State>()
                    .set_status_line("material knobs reset to defaults".into());
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_material_preview_tick(move || {
            if let Some(app) = w.upgrade() {
                schedule_material_cards(&app);
            }
        });
    });

    // ── cancel an in-flight press-to-bind capture ─────────────────────────
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_capture_cancel_hovered(|hovered| {
            crate::capture::set_cancel_hovered(hovered);
        });
        app.global::<State>().on_cancel_capture(move || {
            if let Some(app) = w.upgrade() {
                crate::capture::cancel();
                let st = app.global::<State>();
                st.set_capture_active(false);
                st.set_capture_prompt("".into());
            }
        });
    });

    // ── activation rhythm (set a preset / record your own) ────────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_activation(move |pat| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                match neuron::feel::Phrase::parse(pat.as_str()) {
                    Ok(phrase) => {
                        let saved = {
                            let mut s = sh.borrow_mut();
                            s.rt.cast.activation = phrase.describe();
                            crate::editor::save_cast(&s.rt.cast)
                        };
                        sync_activation_view(&st, &phrase.describe());
                        match saved {
                            Ok(()) => st.set_status_line(
                                format!(
                                    "weave opens on [{}]{}",
                                    phrase.describe(),
                                    if phrase.ends_in_hold() {
                                        ""
                                    } else {
                                        " — tap again to close"
                                    }
                                )
                                .into(),
                            ),
                            Err(e) => {
                                st.set_status_line(format!("activation not saved: {e}").into());
                            }
                        }
                    }
                    Err(e) => st.set_status_line(e.into()),
                }
            }
        });
    });
    // record YOUR rhythm on the cast trigger: perform it once, it normalizes into the grammar.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_record_activation(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_recording_activation() {
                    return;
                }
                st.set_recording_activation(true);
                st.set_status_line(
                    format!(
                        "perform the rhythm on {} now — taps and holds both count, ESC cancels",
                        st.get_cast_trigger_label()
                    )
                    .into(),
                );
                let trigger = sh.borrow().rt.cast.trigger;
                let back = app.as_weak();
                let release_w = app.as_weak();
                crate::worker::spawn_guarded(
                    "neuron-glue-castrec",
                    move || {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = release_w.upgrade() {
                                app.global::<State>().set_recording_activation(false);
                            }
                        });
                    },
                    move || {
                    let cfg = neuron::feel::FeelConfig::load();
                    let t0 = std::time::Instant::now();
                    let mut presses: Vec<(u64, Option<u64>)> = Vec::new();
                    let mut down = false;
                    let mut last_edge = 0u64;
                    // generous close-out: the rhythm ends after a few gaps of silence.
                    let silence = cfg.gap_ms * 3;
                    let cancelled = loop {
                        if neuron::glyph::key_down(0x1B) {
                            break true;
                        }
                        let now = t0.elapsed().as_millis() as u64;
                        let d = neuron::glyph::control_down(trigger);
                        if d && !down {
                            presses.push((now, None));
                            down = true;
                            last_edge = now;
                        } else if !d && down {
                            if let Some(p) = presses.last_mut() {
                                p.1 = Some(now);
                            }
                            down = false;
                            last_edge = now;
                        }
                        if !presses.is_empty() && !down && now.saturating_sub(last_edge) > silence {
                            break false; // the performance ended
                        }
                        if presses.is_empty() && now > 6_000 {
                            break true; // nothing performed — give up quietly
                        }
                        std::thread::sleep(std::time::Duration::from_millis(3));
                    };
                    let phrase = if cancelled {
                        None
                    } else {
                        neuron::feel::Phrase::from_recording(&presses, &cfg)
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = back.upgrade() {
                            let st = app.global::<State>();
                            match phrase {
                                Some(p) => {
                                    // capture a failed disk write instead of swallowing it — the rhythm
                                    // still applies live, but the status line must not claim it was saved.
                                    let err = with_shared_ret(|sh| {
                                        let mut s = sh.borrow_mut();
                                        s.rt.cast.activation = p.describe();
                                        crate::editor::save_cast(&s.rt.cast).err()
                                    })
                                    .flatten();
                                    sync_activation_view(&st, &p.describe());
                                    match err {
                                        Some(e) => st.set_status_line(
                                            format!("rhythm not saved: {e}").into(),
                                        ),
                                        None => st.set_status_line(
                                            format!(
                                                "rhythm recorded — weave opens on [{}]",
                                                p.describe()
                                            )
                                            .into(),
                                        ),
                                    }
                                }
                                None => st.set_status_line("no rhythm recorded".into()),
                            }
                        }
                    });
                    },
                );
            }
        });
    });

    // ── HyperShift stance & FEEL timing (feel.toml) ───────────────────────
    // Project immediately on the UI thread, then persist `feel.toml` on a serialized background
    // worker so `atomic_write` + `sync_all` never stalls the Slint event loop.
    enum FeelIoCmd {
        Hypershift { gen: u64, mode: neuron::feel::LayerMode, back: slint::Weak<AppWindow> },
        Timing { gen: u64, hold_ms: u64, gap_ms: u64, coyote_ms: u64, back: slint::Weak<AppWindow> },
    }
    static FEEL_IO_SVC: crate::worker::Service<FeelIoCmd> = crate::worker::Service::new();
    static FEEL_HYPER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static FEEL_TIMING_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn feel_io_tx() -> Option<std::sync::mpsc::Sender<FeelIoCmd>> {
        crate::worker::service_sender(&FEEL_IO_SVC, "neuron-feel-io", |rx| {
            crate::worker::drain(rx, "neuron-feel-io", |cmd| match cmd {
                FeelIoCmd::Hypershift { gen, mode, back } => {
                    if FEEL_HYPER_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    let mut cfg = neuron::feel::FeelConfig::load();
                    cfg.hypershift = mode;
                    match cfg.save() {
                        Ok(()) => crate::dispatch::request_reload(),
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = back.upgrade() {
                                    app.global::<State>()
                                        .set_status_line(format!("stance not saved: {e}").into());
                                }
                            });
                        }
                    }
                }
                FeelIoCmd::Timing { gen, hold_ms, gap_ms, coyote_ms, back } => {
                    if FEEL_TIMING_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    let mut cfg = neuron::feel::FeelConfig::load();
                    cfg.hold_ms = hold_ms;
                    cfg.gap_ms = gap_ms;
                    cfg.coyote_ms = coyote_ms;
                    match cfg.save() {
                        Ok(()) => crate::dispatch::request_reload(),
                        Err(e) => {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = back.upgrade() {
                                    app.global::<State>()
                                        .set_status_line(format!("feel timing not saved: {e}").into());
                                }
                            });
                        }
                    }
                }
            });
        })
    }
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_hypershift_mode(move |mode| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let m = neuron::feel::LayerMode::parse(mode.as_str());
                st.set_hypershift_mode(m.describe().into());
                st.set_status_line(
                    format!(
                        "HyperShift stance -> {} ({})",
                        m.describe(),
                        match m {
                            neuron::feel::LayerMode::Hold => "live while held",
                            neuron::feel::LayerMode::Latch => "tap on, tap off",
                            neuron::feel::LayerMode::Smart => "tap latches, hold is momentary",
                            neuron::feel::LayerMode::OneShot => "next press only",
                        }
                    )
                    .into(),
                );
                let gen = FEEL_HYPER_GEN
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    .wrapping_add(1);
                if let Some(tx) = feel_io_tx() {
                    let _ = tx.send(FeelIoCmd::Hypershift { gen, mode: m, back: app.as_weak() });
                }
            }
        });
    });
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>()
            .on_set_feel_timing(move |hold_ms, gap_ms, coyote_ms| {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    let h = hold_ms.max(0) as u64;
                    let g = gap_ms.max(0) as u64;
                    let c = coyote_ms.max(0) as u64;
                    st.set_feel_hold_ms(h as i32);
                    st.set_feel_gap_ms(g as i32);
                    st.set_feel_coyote_ms(c as i32);
                    st.set_status_line(
                        format!("feel timing -> hold {h}ms · gap {g}ms · coyote {c}ms").into(),
                    );
                    let gen = FEEL_TIMING_GEN
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                        .wrapping_add(1);
                    if let Some(tx) = feel_io_tx() {
                        let _ = tx.send(FeelIoCmd::Timing {
                            gen,
                            hold_ms: h,
                            gap_ms: g,
                            coyote_ms: c,
                            back: app.as_weak(),
                        });
                    }
                }
            });
    });

    // ── cast trigger press-to-bind (the hold button) ──────────────────────
    // A CONTROL capture (page/usage/pid), not a VK capture: the cast trigger is a device bind in
    // the same identity namespace as every rule, so pressing a Naga side-plate key here binds
    // THAT device's key (and the intercept shim then keeps its keystroke out of the desktop) —
    // while the same '1' on the real keyboard stays an ordinary '1'. This was the last persisted
    // bind still living in the VK side-pipeline.
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_capture_cast_trigger(move || {
            if let Some(app) = w.upgrade() {
                let sh2 = sh.clone();
                crate::capture::begin_control(&app, move |app, captured| {
                    let st = app.global::<State>();
                    let Some(c) = captured else {
                        st.set_status_line("cast trigger capture cancelled".into());
                        return;
                    };
                    let ctl = neuron::controls::ControlRef {
                        page: c.page,
                        usage: c.usage,
                        pid: c.pid,
                    };
                    let name = control_text(ctl);
                    // the trigger applies live regardless; a failed disk write must SAY so, not report ok.
                    let err = {
                        let mut s = sh2.borrow_mut();
                        s.rt.cast.trigger = ctl;
                        crate::editor::save_cast(&s.rt.cast).err()
                    };
                    crate::dispatch::request_reload();
                    sync_cast_trigger(&st, ctl);
                    match err {
                        Some(e) => st.set_status_line(format!("cast trigger save failed: {e}").into()),
                        None => st.set_status_line(format!("cast trigger → {name}").into()),
                    }
                });
            }
        });
    });

    // ── the picker moved: recompute the param suggestion chips ────────────
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_action_choice_changed(move || {
            if let Some(app) = w.upgrade() {
                let state = app.global::<State>();
                refresh_action_editor(&state);
            }
        });
    });

    // ── action-param press-to-fill (the picker's CAPTURE contact) ─────────
    // Press the actual key/button/chord; the picker fills itself — and retargets the action
    // kind to what you pressed (mouse button -> mouse, media key -> media). Nothing typed.
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_capture_action_param(move || {
            if let Some(app) = w.upgrade() {
                crate::capture::begin_chord(&app, move |app, vk, mods, name| {
                    let st = app.global::<State>();
                    if vk == 0 {
                        st.set_status_line("capture cancelled".into());
                        return;
                    }
                    let (id, param) = crate::editor::vk_to_palette(vk, mods);
                    // a key landing while TURBO is selected fills turbo's key and keeps its cps.
                    let (cur_id, cur_param) = current_action(&st);
                    let (id, param) = if cur_id == "turbo" && id == "key" {
                        (
                            "turbo",
                            match cur_param.split_once('\u{00b7}') {
                                Some((_, cps)) if !cps.trim().is_empty() => {
                                    format!("{param} \u{00b7} {}", cps.trim())
                                }
                                _ => param,
                            },
                        )
                    } else {
                        (id, param)
                    };
                    if let Some(idx) = st
                        .get_action_choices()
                        .iter()
                        .position(|c| !c.header && c.id == id)
                    {
                        st.set_action_choice(idx as i32);
                    }
                    st.set_action_param(param.as_str().into());
                    st.set_status_line(format!("captured {name} \u{2192} {id} · {param}").into());
                });
            }
        });
    });
    // ── key-sequence recorder (the picker's REC/STOP contact) ─────────────
    bind(app, &shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_record_action_keys(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if crate::capture::recording() {
                    crate::capture::stop_recording(); // the worker posts the take
                    return;
                }
                st.set_recording_keys(true);
                crate::capture::begin_keyseq(&app, move |app, grammar| {
                    let st = app.global::<State>();
                    st.set_recording_keys(false);
                    match grammar {
                        Some(g) => {
                            if let Some(idx) = st
                                .get_action_choices()
                                .iter()
                                .position(|c| !c.header && c.id == "keys")
                            {
                                st.set_action_choice(idx as i32);
                            }
                            st.set_action_param(g.as_str().into());
                            st.set_status_line(
                                format!("take: {g} — trim or retime it freely").into(),
                            );
                        }
                        None => st.set_status_line("recording ended — nothing played".into()),
                    }
                });
            }
        });
    });

    // ── radial: edit a sector's action (open picker -> commit) ────────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_edit_sector(move |i| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // edit shows CURRENT: preset the shared picker to this wedge's real action — from the
                // base OR HyperShift set, per the editor target — so leftovers can't leak in.
                let hyper = st.get_radial_edit_hyper();
                let cur = {
                    let s = sh.borrow();
                    let set = if hyper {
                        &s.rt.cast.hyper_radial
                    } else {
                        &s.rt.cast.radial
                    };
                    set.get(i.max(0) as usize)
                        .cloned()
                        .unwrap_or(neuron::action::Action::Noop)
                };
                preset_picker(&st, &cur);
                st.set_gesture_bind_target("".into()); // close the glyph editor — one editor owns the shared picker at a time
                st.set_rhythm_bind_target(-1); // …and the rhythm editor
                st.set_editing_rule(-1); // …and any inline DIRECT rule edit
                st.set_editing_sector(i);
                let n = sh.borrow().rt.cast.sectors.max(1);
                let compass = neuron::radial::compass(i.max(0) as usize, n);
                st.set_status_line(
                    format!("editing wedge {i} ({compass}) — choose an action, then Set").into(),
                );
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_commit_sector_action(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let i = st.get_editing_sector();
                if i < 0 {
                    return;
                }
                let (id, param) = current_action(&st);
                if let Err(e) = crate::editor::validate_action(&id, &param) {
                    st.set_status_line(e.into());
                    return;
                }
                let action = crate::editor::build_action(&id, &param);
                let hyper = st.get_radial_edit_hyper();
                let res = {
                    let mut s = sh.borrow_mut();
                    crate::editor::set_sector_action_on(&mut s.rt.cast, i as usize, action, hyper)
                };
                match res {
                    Ok(()) => {
                        refresh_radial(&app, &sh);
                        refresh_rules(&app, &sh); // the wedge IS a rule — the spine list must agree
                        crate::dispatch::request_reload();
                        st.set_editing_sector(-1);
                        st.set_status_line(format!("wedge {i} set").into());
                    }
                    Err(e) => st.set_status_line(format!("set failed: {e}").into()),
                }
            }
        });
    });
    // ── HyperShift radial: enable the swap (persists), and retarget the editor base ⇄ hyper ──
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_hyper_radial_on(move |on| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let res = {
                    let mut s = sh.borrow_mut();
                    s.rt.cast.hyper_radial_on = on;
                    crate::editor::save_cast(&s.rt.cast)
                };
                match res {
                    Ok(()) => {
                        st.set_hyper_radial_on(on);
                        crate::dispatch::request_reload(); // the engine picks up the hypershift-layer wedge rules
                        st.set_status_line(if on {
                            "HyperShift radial enabled".into()
                        } else {
                            "HyperShift radial off".into()
                        });
                    }
                    Err(e) => st.set_status_line(format!("hypershift radial not saved: {e}").into()),
                }
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>()
            .on_set_radial_edit_hyper(move |hyper| {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    st.set_radial_edit_hyper(hyper);
                    st.set_editing_sector(-1); // close any open wedge edit on the old set
                    refresh_radial(&app, &sh); // re-render the items for the now-targeted set
                    st.set_status_line(if hyper {
                        "editing the HyperShift radial".into()
                    } else {
                        "editing the base radial".into()
                    });
                }
            });
    });

    // ── gesture press-to-bind: bind a recorded glyph -> an action ─────────
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_bind_gesture(move |name| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // edit shows CURRENT here too: an already-bound glyph opens on its real action.
                let cur = sh
                    .borrow()
                    .rt
                    .cast
                    .gestures
                    .get(name.as_str())
                    .cloned()
                    .unwrap_or(neuron::action::Action::Noop);
                preset_picker(&st, &cur);
                st.set_editing_sector(-1); // close the radial editor — one editor owns the shared picker at a time
                st.set_rhythm_bind_target(-1); // …and the rhythm editor
                st.set_editing_rule(-1); // …and any inline DIRECT rule edit
                st.set_gesture_bind_target(name.clone());
                st.set_status_line(format!("glyph '{name}' — bind, rename, or delete").into());
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_commit_gesture_bind(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let name = st.get_gesture_bind_target().to_string();
                if name.is_empty() {
                    return;
                }
                let (id, param) = current_action(&st);
                if let Err(e) = crate::editor::validate_action(&id, &param) {
                    st.set_status_line(e.into());
                    return;
                }
                let action = crate::editor::build_action(&id, &param);
                let res = {
                    let mut s = sh.borrow_mut();
                    crate::editor::set_gesture_action(&mut s.rt.cast, &name, action)
                };
                match res {
                    Ok(()) => {
                        refresh_gestures(&app, &sh); // the chip now shows its binding
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_gesture_bind_target("".into());
                        st.set_status_line(format!("glyph '{name}' bound").into());
                    }
                    Err(e) => st.set_status_line(format!("bind failed: {e}").into()),
                }
            }
        });
    });

    // ── rhythm press-to-bind: bind a cast RHYTHM (Trigger::Cast{taps}) -> an action ──
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_bind_rhythm(move |taps| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // edit shows CURRENT: an already-bound rhythm opens on its real action.
                let cur = sh
                    .borrow()
                    .rt
                    .cast
                    .rhythm_actions
                    .iter()
                    .find(|rb| i32::from(rb.taps) == taps)
                    .map_or(neuron::action::Action::Noop, |rb| rb.action.clone());
                preset_picker(&st, &cur);
                // one editor owns the shared picker at a time — close the radial + glyph editors.
                st.set_editing_sector(-1);
                st.set_gesture_bind_target("".into());
                st.set_editing_rule(-1); // …and any inline DIRECT rule edit
                st.set_rhythm_bind_target(taps);
                st.set_status_line(
                    format!("rhythm {} — pick what it fires", neuron::cast::taps_phrase(taps as u8))
                        .into(),
                );
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_commit_rhythm_bind(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let taps = st.get_rhythm_bind_target();
                if taps < 0 {
                    return;
                }
                let (id, param) = current_action(&st);
                if let Err(e) = crate::editor::validate_action(&id, &param) {
                    st.set_status_line(e.into());
                    return;
                }
                let action = crate::editor::build_action(&id, &param);
                let res = {
                    let mut s = sh.borrow_mut();
                    crate::editor::set_rhythm_action(&mut s.rt.cast, taps as u8, action)
                };
                match res {
                    Ok(()) => {
                        refresh_rhythms(&app, &sh); // the row now shows its binding
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload(); // the engine folds the new Cast rule
                        st.set_rhythm_bind_target(-1);
                        st.set_status_line(
                            format!("rhythm {} bound", neuron::cast::taps_phrase(taps as u8)).into(),
                        );
                    }
                    Err(e) => st.set_status_line(format!("bind failed: {e}").into()),
                }
            }
        });
    });
    bind(app, &shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_delete_rhythm(move |taps| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let res = {
                    let mut s = sh.borrow_mut();
                    crate::editor::delete_rhythm_action(&mut s.rt.cast, taps as u8)
                };
                match res {
                    Ok(()) => {
                        refresh_rhythms(&app, &sh);
                        refresh_rules(&app, &sh);
                        crate::dispatch::request_reload();
                        st.set_rhythm_bind_target(-1);
                        st.set_status_line(
                            format!("rhythm {} unbound", neuron::cast::taps_phrase(taps as u8))
                                .into(),
                        );
                    }
                    Err(e) => st.set_status_line(format!("unbind failed: {e}").into()),
                }
            }
        });
    });

    // ── perf controls (Device panel) ──────────────────────────────────────
    install_perf_callbacks(app, &shared);

    // reflect current gate/autostart/prefs state into the view (input stays DISARMED until armed)
    st.set_launch_mode(launch_mode_now());
    st.set_writes_paused(neuron::writes::writes_paused());
    st.set_input_armed(neuron::action::input_armed());
    st.set_safety_notice(safety_notice_line().into());
    refresh_app_prefs(app);
    st.set_pad_haptics_connected(
        !neuron::haptics::devices().is_empty()
            || neuron::haptics::wideband_devices()
                .iter()
                .any(|d| !neuron::sensa::requires_sensa_gate(d) || neuron::sensa::sensa_writes_enabled()),
    );
    refresh_undo_state(app);
    refresh_weave_knobs(app);
    render_material_cards(app, 0.0);
    // seed the DIAGNOSTICS bench with its pending stations so the "prove it works" panel always shows
    // its 3×3 station grid (lit live on a run) instead of an empty void below the config block.
    {
        let rows: Vec<DiagRow> = crate::runtime::pending_diagnostic_stations()
            .into_iter()
            .map(|p| DiagRow {
                name: p.name.into(),
                detail: p.detail.into(),
                state: p.state.into(),
            })
            .collect();
        st.set_diagnostics(ModelRc::new(VecModel::from(rows)));
        st.set_diag_summary("9 stations idle — run to fire every capability live".into());
    }
    refresh_reliability(app);

    // CONNECTIONS — seed the host card from prefs + the live port truth.
    refresh_host_status(app);
    // Seed the OBS password field ONCE, here at startup, from the SAVED secret only (never the
    // env override — an env-only password stays ephemeral, never surfaced or persisted). The
    // periodic `refresh_host_status` deliberately leaves the field alone thereafter, so clearing
    // it to remove/replace the secret isn't fought by the ~1s poller.
    if st.get_host_obs_password().is_empty() && !crate::prefs::host_obs_password_saved().is_empty() {
        st.set_host_obs_password(crate::prefs::host_obs_password_saved().into());
    }

    // LAST, after the device is selected + every lighting control seeded: restore the selected board's
    // persisted effect/layer stack + fps and RE-APPLY it (start the stream) so it resumes its effect on
    // launch instead of holding its stale last frame. Also flips the save gate on for user edits.
    restore_lighting(app, &shared);

    shared
}

/// Sync all `app.toml`-backed appearance, reliability, notification, DPI-flash, and client
/// address settings into the live UI `State`. Called on startup and live CLI reload.
pub fn refresh_app_prefs(app: &AppWindow) {
    let st = app.global::<State>();
    let ui = crate::prefs::ui_accent();
    let weave = crate::prefs::weave_accent();
    app.global::<Theme>().set_accent(accent_color(&ui));
    app.global::<Theme>().set_typeface(crate::prefs::typeface().into());
    sync_ui_accent_contrast(&st, &ui);
    st.set_ui_accent(ui.into());
    apply_weave_accent(&weave);
    st.set_weave_accent_col(accent_color(&weave));
    st.set_weave_accent(weave.into());
    let surface = crate::weave::Surface::from_slug(&crate::prefs::weave_material());
    crate::weave::set_weave_surface(surface);
    st.set_weave_material(surface.slug().into());
    st.set_phoenix(crate::prefs::phoenix());
    st.set_host_openrgb_client_addr(crate::prefs::host_openrgb_client_addr().into());
    {
        let hp = crate::prefs::haptics_profile();
        let hi = crate::prefs::haptics_intensity();
        crate::host::set_haptics_profile(i32::from(hp));
        crate::host::set_haptics_intensity(hi);
        crate::host::apply_haptic_prefs();
        st.set_host_haptics_profile(crate::host::haptics_profile_idx());
        st.set_host_haptics_intensity(crate::host::haptics_intensity());
    }
    st.set_notif_enabled(crate::prefs::notif_enabled());
    st.set_notif_placement(crate::prefs::notif_placement().into());
    {
        let (x, y) = crate::prefs::notif_pos();
        st.set_notif_x(x);
        st.set_notif_y(y);
    }
    st.set_notif_audio(crate::prefs::notif_audio());
    st.set_notif_volume(crate::prefs::notif_volume());
    st.set_notif_sound(crate::prefs::notif_sound().into());
    st.set_notif_panel(crate::prefs::notif_panel());
    refresh_ping_kinds(app);
    st.set_notif_stack(crate::prefs::notif_stack().into());
    st.set_dpi_flash_enabled(crate::prefs::dpi_flash_enabled());
    st.set_dpi_flash_mode(crate::prefs::dpi_flash_mode().into());
    {
        let hex = crate::prefs::dpi_flash_color();
        st.set_dpi_flash_swatch(accent_color(&hex));
        st.set_dpi_flash_color(hex.into());
    }
    st.set_dpi_flash_ms(crate::prefs::dpi_flash_ms() as f32);
    st.set_dpi_flash_scope(crate::prefs::dpi_flash_scope().into());
    st.set_dpi_flash_brightness(f32::from(crate::prefs::dpi_flash_brightness()));
    st.set_dpi_flash_saturation(f32::from(crate::prefs::dpi_flash_saturation()));
}

/// Seed the surfaced perf-control readouts from PERSISTED + DEVICE truth: the idle read-back, the
/// sniper binding (sniper.toml), and the device's real DPI stage table. A panel that renders a
/// compile-time default as if it were a reading breaks the instrument promise.
fn init_perf_controls(app: &AppWindow) {
    let st = app.global::<State>();
    sync_idle_editor(&st);
    sync_scroll_stage_editor(&st);
    // sniper read-back: reflect the authored RULE (gui.rules.toml) — never a fictional default.
    // Sniper is a held Action on the same spine as every other bind (a Trigger::Input -> a
    // precision DPI), so its readout comes from the one rule store, not a snowflake config.
    match crate::editor::sniper_binding() {
        Some((trigger, dpi)) => {
            if dpi != 0 {
                st.set_sniper_dpi(f32::from(dpi));
            }
            st.set_sniper_button(trigger_text(&trigger).into());
        }
        None => st.set_sniper_button("—".into()),
    }
    sync_stage_nums(&st);
    // The LIVE readouts (idle timeout, DPI stage table, LOD) land asynchronously — see
    // `seed_perf_async`, which the select path drives so the click renders immediately.
}

/// Fill the advanced-FEEL readouts (idle / DPI stages / LOD) from a background batched read
/// sweep, then resume the newly-selected board's saved lighting. The old path ran four
/// enumerate+open+getter round-trips ON THE UI THREAD (a visible ~half-second freeze when
/// clicking a capable device); now the click paints instantly with the scan-cached fader
/// values, pending readouts show "…", and the live truths drop in when the sweep lands.
/// The lighting resume rides the COMPLETION on purpose: starting the stream first would race
/// the getters on the device's one feature-report channel (the known second-handle clobber).
/// A guard drops the result if the user has already switched to a different unit.
static PERF_SCAN_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reset EVERY perf-sweep-seeded device-truth property back to its honest unread/pending state.
/// Called on device switch (`seed_perf_async` pending), worker failure (`None`), and deselect so
/// no previous board's DPI stages, active stage, idle timer, async LOD sliders, or firmware game
/// mode can ever leak onto the next device or be written back as hardware truth.
fn reset_perf_sweep_state(st: &State, pending: bool) {
    let placeholder = if pending { "…" } else { PERF_VALUE_UNKNOWN };
    st.set_idle_readout(placeholder.into());
    st.set_idle_secs_text(PERF_VALUE_UNKNOWN.into());
    sync_idle_editor(st);
    st.set_dpi_stages(PERF_VALUE_UNKNOWN.into());
    st.set_dpi_active_stage(-1);
    sync_stage_nums(st);
    st.set_lod_async(false);
    st.set_lod_lift(8);
    st.set_lod_land(8);
    st.set_lod_level(-1);
    st.set_lod_readout(placeholder.into());
    st.set_game_mode_on(false);
    st.set_scroll_stage_active(-1);
    st.set_scroll_stage_count(0);
    st.set_snap_tap_enabled(false);
}

fn seed_perf_async(app: &AppWindow, sh: &SharedRt, resume_lighting: bool) {
    let gen = PERF_SCAN_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    let st = app.global::<State>();
    // pending state — never show the PREVIOUS board's numbers against the new board's name.
    reset_perf_sweep_state(&st, true);
    stamp_feel_baseline(&st);
    let (pid, unit, dialect) = {
        let s = sh.borrow();
        (
            s.rt.selected_pid,
            s.rt.selected_unit.clone(),
            // snapshot the selected PLANE's family too — the sweep resolves (pid, unit, dialect) so
            // a multi-family unit reads getters off the picked plane, not first-family-wins.
            s.rt.selected_dialect.clone(),
        )
    };
    let w = app.as_weak();
    let unit_for_work = unit.clone();
    let dialect_for_work = dialect;
    // resume_lighting rides THIS worker's completion on purpose (see the doc comment above) — a
    // spawn refusal or a worker panic must not silently skip it, or a newly-selected board would
    // just stay dark with no error, and the readouts would stay pinned on "…" forever. Wiring this
    // through `spawn_notify`'s `None` closes both gaps.
    crate::worker::spawn_notify(
        "neuron-glue-perfscan",
        move || crate::runtime::read_perf_snapshot(pid, &unit_for_work, &dialect_for_work),
        move |snap: Option<crate::runtime::PerfSnapshot>| {
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = w.upgrade() else { return };
            with_shared(|sh| {
                // Drop stale sweeps (either user switched units or a newer sweep started on the same unit).
                if PERF_SCAN_GEN.load(std::sync::atomic::Ordering::Acquire) != gen
                    || sh.borrow().rt.selected_unit != unit
                {
                    return;
                }
                let st = app.global::<State>();
                let Some(snap) = snap else {
                    // the worker never produced a snapshot — leave every perf-sweep control honest
                    // instead of stuck on "…" or carrying prior-board state, then still resume lighting.
                    reset_perf_sweep_state(&st, false);
                    st.set_lod_readout(unread_lod_readout(pid, &unit).into());
                    stamp_feel_baseline(&st);
                    if resume_lighting && LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire) {
                        load_lighting_into_state(&app, sh);
                        let _ = apply_current_lighting(&app, sh);
                    }
                    return;
                };
                if let Some(s) = snap.idle_secs {
                    st.set_idle_readout(format!("{s}s").into());
                    st.set_idle_secs(f32::from(s));
                    st.set_idle_secs_text(s.to_string().into());
                } else {
                    st.set_idle_readout(PERF_VALUE_UNKNOWN.into());
                    st.set_idle_secs_text(PERF_VALUE_UNKNOWN.into());
                }
                sync_idle_editor(&st);
                if snap.dpi_stages.is_empty() {
                    st.set_dpi_stages(PERF_VALUE_UNKNOWN.into());
                } else {
                    let joined = snap
                        .dpi_stages
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join("/");
                    st.set_dpi_stages(joined.into());
                }
                // Seed the ACTIVE stage index from hardware truth, or `-1` (unread) on None / OOB.
                // Never leave a prior board's or default 0 index standing in as hardware truth.
                let seeded_active = snap
                    .dpi_active
                    .filter(|&idx| usize::from(idx) < snap.dpi_stages.len())
                    .map_or(-1, i32::from);
                st.set_dpi_active_stage(seeded_active);
                sync_stage_nums(&st);
                st.set_sel_can_lod_async(snap.lod_async_capable);
                if let Some((lift, land)) = snap.lod_async.filter(|_| snap.lod_async_capable) {
                    st.set_lod_async(true);
                    st.set_lod_lift(i32::from(lift));
                    st.set_lod_land(i32::from(land));
                    st.set_lod_readout(format!("lift {lift} / land {land}").into());
                } else if let Some(lvl) = snap.lod_level {
                    st.set_lod_async(false);
                    st.set_lod_lift(8);
                    st.set_lod_land(8);
                    st.set_lod_level(i32::from(lvl));
                    st.set_lod_readout(lod_level_label(i32::from(lvl)).into());
                } else {
                    st.set_lod_async(false);
                    st.set_lod_lift(8);
                    st.set_lod_land(8);
                    st.set_lod_level(-1);
                    st.set_lod_readout(unread_lod_readout(pid, &unit).into());
                }
                // FIRMWARE GAME MODE (the KEY GUARD's device-side sibling) — seed the toggle from the
                // same sweep's device truth. `None` (a mouse / unreadable board) explicitly clears it.
                st.set_game_mode_on(snap.game_mode.unwrap_or(false));
                st.set_sel_can_hyperpoll(snap.hyperpoll_capable || pid_supports_hyperpoll(pid));
                st.set_scroll_stage_count(i32::from(snap.scroll_stage_count.unwrap_or(0)));
                st.set_scroll_stage_active(snap.scroll_stage.map_or(-1, i32::from));
                if snap.snap_tap_capable {
                    st.set_snap_tap_supported(true);
                    st.set_snap_tap_enabled(snap.snap_tap_enabled.unwrap_or(false));
                } else {
                    st.set_snap_tap_enabled(false);
                }
                if resume_lighting && LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire) {
                    load_lighting_into_state(&app, sh);
                    let _ = apply_current_lighting(&app, sh);
                    // FIRST-LIGHT TX SELF-HEAL (DIALECT-RND wave 2b): the FIRST time we stream to an
                    // AUTO def with lighting, prove its era-heuristic transaction_id actually lands
                    // (writes don't echo honesty — a wrong tx ACKs then no-ops) and, if a different
                    // cohort tx is the one that verifiably paints, rewrite the auto file with it.
                    // Rides the apply we just did on purpose: the write is happening ANYWAY, so the
                    // heal adds no new write class — it just walks the cohort with read-backs.
                    maybe_first_light_heal(&app, sh, pid, &unit);
                }
                // the async sweep just landed the stage list / active stage / LOD from hardware truth —
                // re-stamp the FEEL dirty baselines so a freshly-seeded deck reads clean (feel-dirty
                // false) rather than falsely dirty against the pre-sweep stage string.
                stamp_feel_baseline(&st);
            });
        });
        },
    );
}

/// FIRST-LIGHT TX SELF-HEAL hook (DIALECT-RND wave 2b) for the selected board. Decides on the UI
/// thread (cheaply), then does the device work on a worker thread. Gate: the def is AUTO (only
/// synthesized config may be rewritten in place — a curated/builtin board's board-verified bytes are
/// never touched), has a lighting block, and this physical unit hasn't been first-light-checked yet
/// this run (the heal is a probe cost, not a per-apply cost — `healed_units` is the
/// once-per-unit-per-run guard). [`reapply_all_boards`] runs the same hook for every other board.
///
/// The worker runs `calibrate::settle`: brightness calibration (collection, tx, LED) then the
/// first-light heal (effect tx). When either moves the def it rewrites the auto file and sets the
/// SAME `synth_dirty` flag the adoption worker sets — the next `scan_devices` reloads the registry,
/// bumps `registry_gen`, and the seeded-key machinery re-seeds every downstream panel. A def that
/// verifies as-is does nothing (no rewrite, no status noise).
fn maybe_first_light_heal(_app: &AppWindow, sh: &SharedRt, pid: u16, unit: &str) {
    maybe_settle(sh, pid, unit, true);
}

/// The settle hook for one unit; `selected` resolves the def through the selection.
fn maybe_settle(sh: &SharedRt, pid: u16, unit: &str, selected: bool) {
    // Honour the writes-paused kill-switch: the heal issues ACK'd probe WRITES (not just reads), so
    // it must freeze with every other write path when the user has paused writes. (The streaming
    // apply this rides is already gated the same way in `apply_current_lighting`.)
    if neuron::writes::writes_paused() || sh.borrow().rt.healed_units.contains(unit) {
        return;
    }
    // Once per unit per run: insert returns false if we already checked this unit — then bail.
    if !sh.borrow_mut().rt.healed_units.insert(unit.to_string()) {
        return;
    }
    let (dialect, dirty) = {
        let s = sh.borrow();
        (
            if selected { s.rt.selected_dialect.clone() } else { String::new() },
            s.rt.synth_dirty_handle(),
        )
    };
    let unit = unit.to_string();
    // `healed_units` above is a permanent once-per-unit-per-run marker, not a busy latch — nothing
    // clears it on any path, so a spawn refusal just means this unit's heal is skipped for the
    // run (identical in effect to the def already being verified-as-is). Nothing else to report.
    crate::worker::spawn_detached("neuron-glue-txheal", move || {
        // Resolve off the UI thread so enumerating HID pipes cannot stall the window.
        let Some(def) = runtime::resolve_def(pid, &unit, &dialect) else {
            return;
        };
        if def.origin != neuron::registry::DefOrigin::Auto || def.lighting.is_none() {
            return;
        }
        // `io_gate` parks the host lighting writer for the ACK'd calibration and heal writes. The
        // anim stream may still write on its own handle; the read-backs re-send through it.
        let _gate = crate::host::io_gate(pid);
        let Ok(Some(_)) = neuron::calibrate::settle(&def, pid, &unit) else {
            return;
        };
        // A reload re-applies the user's lighting over the heal's test frame and redraws the row's
        // lamp from the new settle record.
        dirty.store(true, std::sync::atomic::Ordering::SeqCst);
    });
}

/// Honest "not read from device yet" sentinel shared by perf-sweep text editors (`dpi-stages`,
/// `idle-secs-text`). Matches `SCROLL_STAGE_UNKNOWN` so unread fields are blocked (`valid = false`)
/// without accusing the user of invalid input (`error = false`).
const PERF_VALUE_UNKNOWN: &str = "\u{2014}";
const PERF_VALUE_UNKNOWN_NOTE: &str = "not read from device yet";

/// Convert the UI's `dpi-active-stage` (`-1` unread / `0..N-1` active) into a wire-safe `u8`.
/// Returns `None` when unread (`< 0`) so apply paths never fabricate stage 1 (`0`) on the wire.
fn resolve_dpi_active_stage_for_write(active: i32) -> Option<u8> {
    u8::try_from(active).ok()
}

/// Parse an edited stage table and resolve its active row. If hardware did not report an active
/// index, keep the current DPI selected when it exists in the edited list; never invent stage 1.
fn resolve_dpi_stages_for_apply(
    list: &str,
    active: i32,
    current_dpi: u16,
) -> Option<(Vec<neuron::writes::DpiStage>, u8)> {
    let (stages, _) = runtime::parse_dpi_stages_input(list, 0).ok()?;
    let selected = resolve_dpi_active_stage_for_write(active)
        .filter(|&idx| usize::from(idx) < stages.len())
        .or_else(|| {
            stages
                .iter()
                .position(|stage| stage.x == current_dpi)
                .and_then(|idx| u8::try_from(idx).ok())
        })?;
    Some((stages, selected))
}

struct DpiStageParse {
    nums: Vec<i32>,
    valid: bool,
    error: bool,
    note: String,
}

fn parse_dpi_stage_editor(list: &str) -> DpiStageParse {
    if list.trim() == PERF_VALUE_UNKNOWN {
        return DpiStageParse {
            nums: Vec::new(),
            valid: false,
            error: false,
            note: PERF_VALUE_UNKNOWN_NOTE.into(),
        };
    }

    let mut nums = Vec::new();
    let mut bad = Vec::new();
    for tok in list
        .split(['/', ',', ' '])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        match tok.parse::<u16>() {
            Ok(v) if (DPI_MIN..=DPI_MAX).contains(&v) => nums.push(i32::from(v)),
            _ => bad.push(tok.to_string()),
        }
    }

    let valid = !nums.is_empty() && nums.len() <= DPI_STAGE_CAPACITY && bad.is_empty();
    let error = !bad.is_empty() || nums.len() > DPI_STAGE_CAPACITY;
    let note = if !bad.is_empty() {
        format!("invalid: {} (use {DPI_MIN}-{DPI_MAX})", bad.join(", "))
    } else if nums.is_empty() {
        "enter at least one DPI stage".into()
    } else if nums.len() > DPI_STAGE_CAPACITY {
        format!(
            "device table holds {DPI_STAGE_CAPACITY} stages; remove {}",
            nums.len() - DPI_STAGE_CAPACITY
        )
    } else {
        let plural = if nums.len() == 1 { "" } else { "s" };
        format!("{} stage{plural} ready", nums.len())
    };

    DpiStageParse { nums, valid, error, note }
}

/// Re-parse the stage-list string into the [int] model the chips + fader detents render, clamping
/// the active-stage index into the new range (while preserving `-1` unread).
fn sync_stage_nums(st: &State) {
    let parsed = parse_dpi_stage_editor(st.get_dpi_stages().as_str());
    let nums = parsed.nums;
    let max_idx = (nums.len() as i32 - 1).max(0);
    if nums.is_empty() {
        st.set_dpi_active_stage(-1);
    } else if st.get_dpi_active_stage() > max_idx {
        st.set_dpi_active_stage(max_idx);
    }
    st.set_dpi_stages_valid(parsed.valid);
    st.set_dpi_stages_error(parsed.error);
    st.set_dpi_stages_note(parsed.note.into());
    st.set_dpi_stage_nums(ModelRc::new(VecModel::from(nums)));
}

/// Stamp the FEEL deck's dirty-tracking baselines to the CURRENT draft values. Called on every seed
/// (device select / scan / apply-then-refresh) so `feel-dirty` reads false until the user actually
/// edits a draft — and clears the instant a scan/apply re-reads hardware truth. See State.feel-dirty.
fn stamp_feel_baseline(st: &State) {
    st.set_feel_base_dpi(st.get_dpi());
    st.set_feel_base_polling(st.get_polling_hz());
    st.set_feel_base_brightness(st.get_brightness());
    st.set_feel_base_stages(st.get_dpi_stages());
    st.set_feel_base_active_stage(st.get_dpi_active_stage());
}

struct ScrollStageParse {
    /// Can this value be written to the device? Gates the apply key.
    valid: bool,
    /// Is the note a COMPLAINT about what the user typed, or just a statement of where we are?
    /// Separate from `valid` on purpose: "nothing has been read off the hardware yet" and "you
    /// typed banana" are both un-appliable, but only one of them is the user's fault, and painting
    /// the first one in danger-red accuses them of an error they did not make.
    error: bool,
    note: String,
}

/// The "nothing read off the hardware yet" sentinel the `HyperScroll` editor carries before a real
/// read lands (mirrored as `State.scroll-stages`'s default in state.slint, guarded by
/// `state_slint_default_no_longer_hardcodes_the_fake_scroll_stage`). It is a SENTINEL WE WROTE,
/// never something the user typed — see `parse_scroll_stage_editor`.
const SCROLL_STAGE_UNKNOWN: &str = "\u{2014}";
/// The ONE thing the app says about that sentinel. Both paths that can describe an unknown table —
/// `publish_scroll_stage`'s `Truth::Unknown` arm and the editor re-sync — must agree, or whichever
/// runs last silently redefines the state (which is exactly how the sync below came to overwrite
/// the honest line with a fabricated "invalid:" error).
/// Deliberately SHORT. This sits between a 160px field and the apply key, so a longer sentence
/// elides — and the half that got cut was the half telling you what to do ("…source persisted…").
/// The preset rail directly beneath already shows the choices, so the words only have to carry the
/// state; the UI carries the action.
const SCROLL_STAGE_UNKNOWN_NOTE: &str = "not read from the mouse yet";

fn parse_scroll_stage_editor(list: &str) -> ScrollStageParse {
    // The sentinel is OUR value, not the user's, so it is graded "unknown" — never "invalid".
    // Without this, `init_perf_controls`' startup sync re-parses the dash as if it were typed
    // input, lands it in `bad`, and paints a red `invalid: — (use tactile/free)` on a control the
    // user has never touched — blaming them for a placeholder the app itself wrote. Returning the
    // shared note here also makes the sync IDEMPOTENT: re-syncing an unread table keeps saying the
    // same honest thing instead of degrading it.
    if list.trim() == SCROLL_STAGE_UNKNOWN {
        return ScrollStageParse {
            valid: false,
            error: false, // un-appliable, but nothing is WRONG — see `ScrollStageParse::error`
            note: SCROLL_STAGE_UNKNOWN_NOTE.into(),
        };
    }

    let mut count = 0usize;
    let mut bad = Vec::new();
    for tok in list
        .split(['/', ',', ' '])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let t = tok.to_lowercase();
        if t.starts_with("free") || t.starts_with("tact") || t.parse::<u8>().is_ok() {
            count += 1;
        } else {
            bad.push(tok.to_string());
        }
    }

    let valid = count > 0 && bad.is_empty();
    let note = if !bad.is_empty() {
        format!("invalid: {} (use tactile/free)", bad.join(", "))
    } else if count == 0 {
        "enter tactile/free modes".into()
    } else {
        let plural = if count == 1 { "" } else { "s" };
        format!("{count} mode{plural} ready")
    };

    // Only a token we could not understand is the USER's error. An empty field is a prompt, not a
    // complaint — it gets the same quiet ink as the unknown sentinel above.
    ScrollStageParse {
        valid,
        error: !bad.is_empty(),
        note,
    }
}

fn sync_scroll_stage_editor(st: &State) {
    let parsed = parse_scroll_stage_editor(st.get_scroll_stages().as_str());
    st.set_scroll_stages_valid(parsed.valid);
    st.set_scroll_stages_error(parsed.error);
    st.set_scroll_stages_note(parsed.note.into());
}

struct IdleParse {
    secs: Option<u32>,
    error: bool,
    note: String,
}

fn parse_idle_editor(text: &str) -> IdleParse {
    let trimmed = text.trim();
    if trimmed == PERF_VALUE_UNKNOWN {
        return IdleParse {
            secs: None,
            error: false,
            note: PERF_VALUE_UNKNOWN_NOTE.into(),
        };
    }
    if trimmed.is_empty() {
        return IdleParse {
            secs: None,
            error: false,
            note: "enter seconds".into(),
        };
    }
    match trimmed.parse::<u32>() {
        Ok(v) if (IDLE_MIN_SECS..=IDLE_MAX_SECS).contains(&v) => {
            let note = if v == 0 {
                "never sleep ready".into()
            } else {
                format!("{v}s ready")
            };
            IdleParse {
                secs: Some(v),
                error: false,
                note,
            }
        }
        _ => IdleParse {
            secs: None,
            error: true,
            note: format!("use {IDLE_MIN_SECS}-{IDLE_MAX_SECS} seconds"),
        },
    }
}

fn sync_idle_editor(st: &State) {
    let parsed = parse_idle_editor(st.get_idle_secs_text().as_str());
    match parsed.secs {
        Some(secs) => {
            st.set_idle_secs(secs as f32);
            st.set_idle_secs_valid(true);
        }
        None => st.set_idle_secs_valid(false),
    }
    st.set_idle_secs_error(parsed.error);
    st.set_idle_secs_note(parsed.note.into());
}

/// Wire the Device-panel perf controls to the runtime (all gated by writes-paused, honest [gated]).
fn install_perf_callbacks(app: &AppWindow, shared: &SharedRt) {
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_dpi_stages_edited(move |_t| {
            if let Some(app) = w.upgrade() {
                sync_stage_nums(&app.global::<State>());
            }
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>()
            .on_apply_dpi_stages(move |list, active| {
                if let Some(app) = w.upgrade() {
                    let st = app.global::<State>();
                    if st.get_writes_paused() || neuron::writes::writes_paused() {
                        st.set_perf_status("writes paused".into());
                        st.set_status_line("writes paused".into());
                        return;
                    }
                    let Some(active_u8) = resolve_dpi_active_stage_for_write(active) else {
                        let msg = "pick an active stage before applying DPI stages";
                        st.set_perf_status(msg.into());
                        st.set_status_line(msg.into());
                        return;
                    };
                    let (stages, active) = match runtime::parse_dpi_stages_input(
                        list.as_str(),
                        active_u8,
                    ) {
                        Ok(v) => v,
                        Err(msg) => {
                            st.set_perf_status(msg.clone().into());
                            st.set_status_line(msg.into());
                            return;
                        }
                    };
                    submit_perf_io(
                        &w,
                        &sh,
                        Some(runtime::OpKind::DpiStages),
                        move |t| runtime::apply_dpi_stages_target(&t, &stages, active),
                        |_app, _sh, _t, msg| msg,
                    );
                }
            });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_scroll_stages_edited(move |_t| {
            if let Some(app) = w.upgrade() {
                sync_scroll_stage_editor(&app.global::<State>());
            }
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_scroll_stage(move |stage| {
            let stage = stage.clamp(1, i32::from(u8::MAX)) as u8;
            submit_perf_io(
                &w,
                &sh,
                Some(runtime::OpKind::ScrollStage),
                move |t| runtime::apply_scroll_stage_target(&t, stage),
                |app, _sh, _t, (got, msg)| {
                    if let Some(s) = got {
                        app.global::<State>().set_scroll_stage_active(i32::from(s));
                    }
                    msg
                },
            );
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_scroll_stages(move |list| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_writes_paused() || neuron::writes::writes_paused() {
                    st.set_perf_status("writes paused".into());
                    st.set_status_line("writes paused".into());
                    return;
                }
                let modes = match runtime::parse_scroll_stages_input(list.as_str()) {
                    Ok(m) => m,
                    Err(msg) => {
                        st.set_perf_status(msg.clone().into());
                        st.set_status_line(msg.into());
                        return;
                    }
                };
                submit_perf_io(
                    &w,
                    &sh,
                    Some(runtime::OpKind::ScrollStages),
                    move |t| runtime::apply_scroll_stages_target(&t, &modes),
                    |_app, _sh, _t, msg| msg,
                );
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_idle_edited(move |_t| {
            if let Some(app) = w.upgrade() {
                sync_idle_editor(&app.global::<State>());
            }
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_idle(move |secs| {
            submit_perf_io(
                &w,
                &sh,
                Some(runtime::OpKind::Idle),
                move |t| runtime::apply_idle_target(&t, secs as u32),
                |app, sh, target, (msg, readout)| {
                    if target.is_selected_in(&sh.borrow().rt) {
                        let st = app.global::<State>();
                        match readout {
                            Some(s) => {
                                st.set_idle_readout(format!("{s}s").into());
                                st.set_idle_secs(f32::from(s));
                                st.set_idle_secs_text(s.to_string().into());
                                sync_idle_editor(&st);
                            }
                            None => st.set_idle_readout("—".into()),
                        }
                    }
                    msg
                },
            );
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_lod(move |lvl| {
            submit_perf_io(
                &w,
                &sh,
                Some(runtime::OpKind::Lod),
                move |t| runtime::apply_lod_target(&t, lvl.max(0) as u8),
                |app, sh, target, (msg, readout)| {
                    if target.is_selected_in(&sh.borrow().rt) {
                        apply_lod_readout(app, target.pid, &target.unit, readout);
                    }
                    msg
                },
            );
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_lod_async(move |lift, land| {
            submit_perf_io(
                &w,
                &sh,
                Some(runtime::OpKind::Lod),
                move |t| runtime::apply_lod_async_target(&t, lift.max(0) as u8, land.max(0) as u8),
                |app, sh, target, (msg, readout)| {
                    if target.is_selected_in(&sh.borrow().rt) {
                        apply_lod_readout(app, target.pid, &target.unit, readout);
                    }
                    msg
                },
            );
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>()
            .on_apply_ingame_polling(move |hz| {
                submit_perf_io(
                    &w,
                    &sh,
                    Some(runtime::OpKind::IngamePolling),
                    move |t| {
                        let msg = runtime::apply_ingame_polling_target(&t, hz as u32);
                        let known = neuron::writes::verified_in_game_polling(t.pid).unwrap_or(0);
                        (msg, known)
                    },
                    |app, sh, target, (msg, known)| {
                        if target.is_selected_in(&sh.borrow().rt) {
                            app.global::<State>().set_ingame_wired_hz(known as f32);
                        }
                        msg
                    },
                );
            });
    });
    // SNAP TAP (MECHANICAL ADVANTAGES) — verified via 0x02/0xA7 read-back and updated straight
    // from hardware truth so toggling on and back off both reflect the real board state.
    bind(app, shared, |app, sh| {
        static SNAP_TAP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_set_snap_tap(move |enable| {
            let gen = SNAP_TAP_GEN
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                .wrapping_add(1);
            submit_perf_io(
                &w,
                &sh,
                Some(runtime::OpKind::SnapTap),
                move |t| runtime::apply_snap_tap_target(&t, enable),
                move |app, sh, t, (verified, msg)| {
                    if SNAP_TAP_GEN.load(std::sync::atomic::Ordering::Acquire) == gen
                        && t.is_selected_in(&sh.borrow().rt)
                    {
                        if let Some(v) = verified {
                            app.global::<State>().set_snap_tap_enabled(v);
                        }
                        refresh_snap_tap(app, sh);
                    }
                    msg
                },
            );
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_apply_gaming_mode(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let policy = neuron::writes::GamingMode::from_profile(
                    st.get_disable_alt_tab(),
                    st.get_disable_win(),
                    st.get_disable_alt_f4(),
                    st.get_disable_alt_esc(),
                );
                sh.borrow_mut().rt.gaming_mode = policy;
                // push the policy to the live dispatch thread so its LL hook (de)activates.
                crate::dispatch::set_gaming_policy(policy);
                let on = policy.any();
                st.set_perf_status(
                    if on {
                        "gaming-mode ARMED (host-side LL hook — no device write)".into()
                    } else {
                        "gaming-mode off".to_string()
                    }
                    .into(),
                );
                st.set_status_line(st.get_perf_status());
            }
        });
    });
    // FIRMWARE GAME MODE — the KEY GUARD's device-side sibling (the FN+F10 Win-key kill that ate the
    // user's Win key). Unlike the host chords above (a pure LL-hook policy), this is a REAL device
    // write. CACHE-vs-SOURCE rule: `game_mode_on` is a DISPLAY cache (seeded async, cleared to false on
    // every device switch) — never a command source. A toggle of HARDWARE state must read-modify-write
    // the DEVICE, so we hand the whole flip to `rt.toggle_game_mode()`: it reads board truth and writes
    // `!current` in one open (verify-gated). We reflect its VERIFIED new state into the cache on success
    // (Some) and just post the error otherwise — deriving `!current` from the stale checkbox here sent
    // inverted writes in the ~500ms post-switch window (review-caught).
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_toggle_game_mode(move || {
            submit_perf_io(
                &w,
                &sh,
                None,
                move |t| runtime::toggle_game_mode_target(&t),
                |app, sh, target, (now, msg)| {
                    if target.is_selected_in(&sh.borrow().rt) {
                        if let Some(v) = now {
                            app.global::<State>().set_game_mode_on(v);
                        }
                    }
                    msg
                },
            );
        });
    });
    // sniper: bind the hold CONTROL by pressing it (the SAME press-to-bind every other trigger
    // uses — begin_control -> a Trigger::Input), authoring a held Action::Sniper rule on the shared
    // spine. So Left Alt, a thumb button, or a Naga side button are all first-class hold buttons.
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_capture_sniper_button(move || {
            if let Some(app) = w.upgrade() {
                crate::capture::begin_control(&app, move |app, captured| {
                    let st = app.global::<State>();
                    let Some(c) = captured else {
                        st.set_perf_status("sniper bind cancelled".into());
                        return;
                    };
                    let trigger = neuron::engine::Trigger::Input {
                        page: c.page,
                        usage: c.usage,
                        pid: c.pid,
                    };
                    let dpi = match st.get_sniper_dpi() as u16 {
                        0 => 400, // never author a drop-to-0; fall back to a sane precision default
                        d => d,
                    };
                    let name = trigger_text(&trigger);
                    match crate::editor::set_sniper_button(trigger, dpi) {
                        Ok(()) => {
                            crate::dispatch::request_reload(); // the live worker adopts the sniper rule
                            st.set_sniper_button(name.clone().into());
                            st.set_sniper_dpi(f32::from(dpi));
                            st.set_perf_status(
                                format!("sniper armed — hold {name} for {dpi} DPI").into(),
                            );
                        }
                        Err(e) => st.set_perf_status(format!("sniper bind failed: {e}").into()),
                    }
                });
            }
        });
    });
    // sniper UNBIND — the split button's right half. Drops the rule from the spine; the live
    // worker's reload path restores any currently-held precision DPI (sniper_release_all) before
    // the rule vanishes, so an unbind mid-hold can't strand the mouse at 400.
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_unbind_sniper(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                match crate::editor::unbind_sniper() {
                    Ok(()) => {
                        crate::dispatch::request_reload();
                        st.set_sniper_button("\u{2014}".into());
                        st.set_perf_status("sniper unbound".into());
                    }
                    Err(e) => st.set_perf_status(format!("sniper unbind failed: {e}").into()),
                }
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_save_sniper(move |dpi| {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                let dpi = dpi as u16;
                match crate::editor::set_sniper_dpi(dpi) {
                    Ok(true) => {
                        crate::dispatch::request_reload();
                        st.set_perf_status(format!("sniper DPI → {dpi}").into());
                    }
                    // no button bound yet: the fader value is remembered (state holds it) and will
                    // arm at the precision DPI the moment a hold control is captured.
                    Ok(false) => st.set_perf_status(
                        format!("precision DPI {dpi} set — capture a hold button to arm it").into(),
                    ),
                    Err(e) => st.set_perf_status(format!("sniper DPI failed: {e}").into()),
                }
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_enabled(move |v| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_enabled(v);
                let st = app.global::<State>();
                st.set_dpi_flash_enabled(crate::prefs::dpi_flash_enabled());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_mode(move |mode| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_mode(mode.as_str());
                let st = app.global::<State>();
                st.set_dpi_flash_mode(crate::prefs::dpi_flash_mode().into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_color(move |hex| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_color(hex.as_str());
                let saved = crate::prefs::dpi_flash_color();
                let swatch = accent_color(&saved);
                let st = app.global::<State>();
                st.set_dpi_flash_swatch(swatch);
                st.set_dpi_flash_color(saved.into());
                st.set_hex_preview_ok(true);
                st.set_hex_preview_bad(false);
                st.set_hex_preview_col(swatch);
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_ms(move |ms| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_ms(ms.round().max(0.0) as u32);
                let st = app.global::<State>();
                st.set_dpi_flash_ms(crate::prefs::dpi_flash_ms() as f32);
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_scope(move |scope| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_scope(scope.as_str());
                let st = app.global::<State>();
                st.set_dpi_flash_scope(crate::prefs::dpi_flash_scope().into());
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_brightness(move |pct| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_brightness(pct.round().clamp(0.0, 255.0) as u8);
                let st = app.global::<State>();
                st.set_dpi_flash_brightness(f32::from(crate::prefs::dpi_flash_brightness()));
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, _sh| {
        let w = app.as_weak();
        app.global::<State>().on_set_dpi_flash_saturation(move |pct| {
            if let Some(app) = w.upgrade() {
                let msg = crate::prefs::set_dpi_flash_saturation(pct.round().clamp(0.0, 255.0) as u8);
                let st = app.global::<State>();
                st.set_dpi_flash_saturation(f32::from(crate::prefs::dpi_flash_saturation()));
                st.set_status_line(msg.into());
            }
        });
    });
    bind(app, shared, |app, sh| {
        let w = app.as_weak();
        let sh = sh.clone();
        app.global::<State>().on_test_dpi_flash(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                if st.get_writes_paused() || neuron::writes::writes_paused() {
                    st.set_status_line("writes paused".into());
                    return;
                }
                let target = sh.borrow().rt.target();
                let dpi = st.get_dpi().round().clamp(100.0, 30_000.0) as u16;
                let mut stages: Vec<u16> = neuron::feel_intent::get_unit(target.pid, &target.unit)
                    .map(|i| i.stages)
                    .unwrap_or_default();
                if stages.is_empty() {
                    let nums = st.get_dpi_stage_nums();
                    use slint::Model;
                    stages = (0..nums.row_count())
                        .filter_map(|i| nums.row_data(i))
                        .map(|v| v.clamp(100, 30_000) as u16)
                        .collect();
                }
                let w_cb = w.clone();
                let on_static_done: Box<dyn FnOnce(bool, neuron::lighting::Rgb, u32) + Send> =
                    Box::new(move |painted, rgb, ms| {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(app) = w_cb.upgrade() {
                                let msg = if painted {
                                    format!(
                                        "DPI flash → #{:02x}{:02x}{:02x} ({ms} ms)",
                                        rgb.r, rgb.g, rgb.b
                                    )
                                } else {
                                    "DPI flash: no active lit surface".to_string()
                                };
                                app.global::<State>().set_status_line(msg.into());
                            }
                        });
                    });
                let msg = match crate::notifs::dispatch_dpi_flash(
                    target.pid,
                    &target.unit,
                    dpi,
                    &stages,
                    Some(on_static_done),
                ) {
                    Some((rgb, ms, runtime::DpiFlashOutcome::AppliedNow)) => format!(
                        "DPI flash → #{:02x}{:02x}{:02x} ({ms} ms)",
                        rgb.r, rgb.g, rgb.b
                    ),
                    Some((_, _, runtime::DpiFlashOutcome::QueuedAsync)) => {
                        "DPI flash queued…".to_string()
                    }
                    Some((_, _, runtime::DpiFlashOutcome::NoSurface)) | None => {
                        "DPI flash: no active lit surface".to_string()
                    }
                };
                st.set_status_line(msg.into());
            }
        });
    });
}

/// Snapshot the active target and sync `rt.persist` from the UI toggle before off-thread device I/O.
fn snapshot_write_target(app: &AppWindow, sh: &SharedRt) -> runtime::DeviceTarget {
    let persist = app.global::<State>().get_persist_to_onboard();
    let mut s = sh.borrow_mut();
    s.rt.persist = persist;
    s.rt.target()
}

fn submit_perf_io<T: Send + 'static>(
    w: &slint::Weak<AppWindow>,
    sh: &SharedRt,
    op: Option<runtime::OpKind>,
    work: impl FnOnce(runtime::DeviceTarget) -> T + Send + 'static,
    on_done: impl FnOnce(&AppWindow, &SharedRt, &runtime::DeviceTarget, T) -> String + Send + 'static,
) {
    submit_target_io(w, sh, true, op, work, on_done);
}

/// Small helper: register a callback against the app + shared runtime.
fn bind(app: &AppWindow, shared: &SharedRt, f: impl FnOnce(&AppWindow, &SharedRt)) {
    f(app, shared);
}

/// Run a device write off the UI thread, surface its status line, and refresh device rows.
fn submit_status_io<T: Send + 'static>(
    w: &slint::Weak<AppWindow>,
    sh: &SharedRt,
    op: Option<runtime::OpKind>,
    work: impl FnOnce(runtime::DeviceTarget) -> T + Send + 'static,
    on_done: impl FnOnce(&AppWindow, &SharedRt, &runtime::DeviceTarget, T) -> String + Send + 'static,
) {
    submit_target_io(w, sh, false, op, work, on_done);
}

fn submit_target_io<T: Send + 'static>(
    w: &slint::Weak<AppWindow>,
    sh: &SharedRt,
    perf_status: bool,
    op: Option<runtime::OpKind>,
    work: impl FnOnce(runtime::DeviceTarget) -> T + Send + 'static,
    on_done: impl FnOnce(&AppWindow, &SharedRt, &runtime::DeviceTarget, T) -> String + Send + 'static,
) {
    let Some(app) = w.upgrade() else { return };
    let status = move |app: &AppWindow, msg: String| {
        let st = app.global::<State>();
        if perf_status {
            st.set_perf_status(msg.clone().into());
        }
        st.set_status_line(msg.into());
    };
    if app.global::<State>().get_writes_paused() || neuron::writes::writes_paused() {
        status(&app, "writes paused".into());
        return;
    }
    let target = snapshot_write_target(&app, sh);
    let applied = target.clone();
    let key = op.map(|kind| target.io_key(kind));
    let w2 = w.clone();
    if let Err(e) = runtime::submit_device_io_keyed(
        key,
        move || work(target),
        move |result| {
            let Some(app) = w2.upgrade() else { return };
            let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) else { return };
            let msg = match result {
                Ok(res) => on_done(&app, &sh, &applied, res),
                Err(e) => e.into(),
            };
            status(&app, msg);
            spawn_background_scan(&w2);
        },
    ) {
        status(&app, e);
    }
}

/// Human label for a symmetric lift-off-distance level (0 low / 1 medium / 2 high). Mirrors the
/// runtime's `lod_label` so the readout text matches the apply status line.
fn lod_level_label(level: i32) -> &'static str {
    match level.clamp(0, 2) {
        0 => "low",
        1 => "medium",
        _ => "high",
    }
}

/// Honest readout when a live LOD getter did not answer: never misreport `low`, and surface any
/// saved feel-intent alongside the em-dash so restart diagnostics stay transparent.
fn format_unread_lod_readout(saved: Option<neuron::feel_intent::LodIntent>) -> String {
    match saved {
        Some(neuron::feel_intent::LodIntent::Symmetric { level }) => {
            format!("\u{2014} (saved: {})", lod_level_label(i32::from(level)))
        }
        Some(neuron::feel_intent::LodIntent::Asymmetric { lift, landing }) => {
            format!("\u{2014} (saved: lift {lift} / land {landing})")
        }
        None => "\u{2014}".into(),
    }
}

fn unread_lod_readout(pid: u16, unit: &str) -> String {
    format_unread_lod_readout(neuron::feel_intent::get_unit(pid, unit).and_then(|i| i.lod))
}

/// Whether a Razer product-id takes the EXTENDED `HyperPolling` (>1000Hz, 0x00/0x40) path. RE finding
/// (OpenRazer): `OpenRazer` routes the Naga V2 Pro's stock links (0x00A7 wired / 0x00A8 dongle / 0x00A9
/// BT) to the LEGACY path, capped at 1000Hz — so 2000–8000Hz cannot work there. Only the separate
/// `HyperPolling` Wireless Dongle (PID 0x00B3) drives the extended command on hardware we can vouch for.
/// (Viper-8K-class mice also take it, but their exact PIDs aren't confirmed here — add them once
/// verified rather than guess.) A PID allowlist (not a registry capability) because the registry's
/// `SetPolling2` is opcode-presence, not link-mode reach.
fn pid_supports_hyperpoll(pid: u16) -> bool {
    matches!(pid, 0x00B3)
}

/// Whether a Razer keyboard product-id supports SNAP TAP (SOCD) — the MECHANICAL ADVANTAGES gate. A
/// Synapse-4-era firmware feature, so this is a PID ALLOWLIST (not a registry capability — the
/// feature has no read-only descriptor flag): `BlackWidow` V4 Pro (0x0287) / V4 75% (0x02A5) / V4 TKL
/// (0x028B) and the Huntsman V3 Pro family (0x02A6 / 0x02A7 / 0x02A8). The user's `BlackWidow` Chroma
/// V2 (0x0221, 2017) predates the feature → false. Extend as more supporting boards are confirmed.
fn pid_supports_snap_tap(pid: u16) -> bool {
    matches!(
        pid,
        0x0287 | 0x02A5 | 0x028B | 0x02A6 | 0x02A7 | 0x02A8
    )
}

/// Keep the Snap-Tap ENABLED flag honest against the live device list. Section VISIBILITY is a
/// per-selected-device truth set in `select_device_at` (Snap Tap must never appear under a device that
/// can't do it) — this function does NOT touch `snap-tap-supported`. `enabled` is the keyboard's
/// HARDWARE state, independent of what's selected, so it's only force-cleared when NO capable board is
/// connected at all (the device physically went away), never merely because a different device is
/// selected. Best-effort: reads the already-built `State.devices` rows.
fn refresh_snap_tap(app: &AppWindow, _sh: &SharedRt) {
    use slint::Model;
    let st = app.global::<State>();
    let rows = st.get_devices();
    let any_capable = (0..rows.row_count()).any(|i| {
        rows.row_data(i).is_some_and(|r| {
            r.kind == "keyboard"
                && u16::from_str_radix(r.pid.as_str(), 16)
                    .is_ok_and(pid_supports_snap_tap)
        })
    });
    if !any_capable {
        st.set_snap_tap_enabled(false);
    }
}

/// Mirror an off-thread lift-off-distance read-back into the UI controls and readout label.
fn apply_lod_readout(app: &AppWindow, pid: u16, unit: &str, readout: runtime::LodReadout) {
    let st = app.global::<State>();
    match readout {
        runtime::LodReadout::Async(lift, land) => {
            st.set_lod_async(true);
            st.set_lod_lift(i32::from(lift));
            st.set_lod_land(i32::from(land));
            st.set_lod_readout(format!("lift {lift} / land {land}").into());
        }
        runtime::LodReadout::Symmetric(lvl) => {
            let lvl = i32::from(lvl.min(2));
            st.set_lod_async(false);
            st.set_lod_level(lvl);
            st.set_lod_readout(lod_level_label(lvl).into());
        }
        runtime::LodReadout::Unread => {
            st.set_lod_async(false);
            st.set_lod_lift(8);
            st.set_lod_land(8);
            st.set_lod_level(-1);
            st.set_lod_readout(unread_lod_readout(pid, unit).into());
        }
    }
}

// ── live-loop → UI mirrors (called from dispatch's post_status on the UI thread) ────

/// A live ProfileSwitch/Cycle moved the process-wide cursor — mirror it into the header pill, the
/// GUI runtime (so save-profile captures current gaming-mode etc.), and the Profiles panel.
///
/// This is the path an AUTO-SWITCH or a bound profile key takes, and it has to land the same state
/// the sheet's own apply does. It used to update the pill and stop there, so the same profile gave
/// two different results: picking it in the sheet restreamed its lighting, while alt-tabbing into
/// the linked game applied the device settings and left the previous look running. Lighting is a
/// profile's most visible content — that split was the biggest gap against what a Synapse user
/// expects a profile to be.
pub fn refresh_profile_view(app: &AppWindow, sh: &SharedRt) {
    refresh_profiles(app, sh);
    refresh_rules(app, sh);
    seed_perf_async(app, sh, false);
    spawn_background_scan(&app.as_weak());
}

pub fn note_live_profile_gen(app: &AppWindow, name: &str, switch_gen: u64) {
    std::thread_local! {
        static LAST_SWITCH_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let st = app.global::<State>();
    refresh_active_apply(&st);
    let changed = st.get_active_profile() != name;
    let gen_advanced = switch_gen != 0 && LAST_SWITCH_GEN.with(|c| {
        let prev = c.get();
        if prev == switch_gen {
            false
        } else {
            c.set(switch_gen);
            true
        }
    });
    if changed {
        st.set_active_profile(name.into());
        // a live bound ProfileSwitch/Cycle changed the active profile — same reason as the manual
        // apply path: the rules behind an open inline editor may no longer line up, so close it.
        // Guarded by the actual-change check so a per-tick status repost never closes the editor.
        st.set_editing_rule(-1);
    }
    with_shared(|sh| {
        if sh.borrow().rt.active_profile != name {
            sh.borrow_mut().rt.active_profile = name.to_string();
        }
    });
    if !changed && !gen_advanced {
        return;
    }
    // the binds sidecar in scope changed with the profile — re-read the spine.
    crate::dispatch::request_reload();
    with_shared(|sh| {
        refresh_profile_view(app, sh);
    });
    // and stream the profile's own lighting, exactly as the manual apply does. An empty stack means
    // "this profile doesn't set lighting", so the current look stays (a profile only touches what
    // it sets); the gaming policy rides along because a live switch carries one too.
    // A live switch can race a delete: the cursor named this profile a moment ago and its file is
    // gone now. Fall back to "no profile" rather than advertising one that can't be loaded — the
    // same recovery the manual apply path makes, because a header naming a missing profile also
    // pins the binds-sidecar scope to it and gets re-asserted by every later status post.
    let Ok(loaded) = neuron::profile::Profile::load(name) else {
        neuron::profile::set_active("");
        st.set_active_profile("\u{2014}".into());
        st.set_disable_alt_tab(false);
        st.set_disable_win(false);
        st.set_disable_alt_f4(false);
        st.set_disable_alt_esc(false);
        let policy = neuron::writes::GamingMode::default();
        with_shared(|sh| {
            sh.borrow_mut().rt.gaming_mode = policy;
            sh.borrow_mut().rt.active_profile = "\u{2014}".to_string();
            refresh_profiles(app, sh);
        });
        crate::dispatch::set_gaming_policy(policy);
        crate::dispatch::request_reload();
        return;
    };
    let stack = {
        let p = loaded;
        {
            st.set_disable_alt_tab(p.disable_alt_tab);
            st.set_disable_win(p.disable_win);
            st.set_disable_alt_f4(p.disable_alt_f4);
            st.set_disable_alt_esc(p.disable_alt_esc);
            // The four toggles above are only the DISPLAY. The policy itself is set in core (the
            // ProfileSwitch intent) so every client gets it; what's left here is the GUI's own
            // two: reconcile the low-level hook on the thread that pumps messages, and update the
            // runtime's copy — a later capture reads THAT, so a stale copy would save the previous
            // profile's guards into the new profile.
            let policy = p.gaming_mode();
            with_shared(|sh| sh.borrow_mut().rt.gaming_mode = policy);
            crate::dispatch::set_gaming_policy(policy);
            p.lighting
        }
    };
    if stack.is_empty() {
        return;
    }
    with_shared(|sh| {
        {
            let mut s = sh.borrow_mut();
            s.light_layers = stack;
            s.selected_layer = s.light_layers.len().saturating_sub(1);
            s.active_frame = 0;
            s.layers_rev += 1;
        }
        {
            let _suppress = SuppressApply::new();
            refresh_layers(app, sh);
        }
        flush_lighting_save();
        let _ = reapply_all_boards(app, sh);
    });
}

fn refresh_active_apply(st: &State) {
    let missing = neuron::profile::active_missing();
    st.set_profile_degraded_count(missing.len() as i32);
    st.set_profile_degraded_detail(missing.join(" · ").into());
}

/// The focused app changed — light the app-rule contact that's currently winning.
///
/// Reads the SAME `AppRules::resolve` verdict the dispatcher acts on, so the lamp can't light one
/// rule while a different one applies (which is exactly what happened when routing lived in the
/// engine: all matching rules fired, last-wins, while this lit the first).
pub fn note_focused_app(app: &AppWindow, focused: &str) {
    let st = app.global::<State>();
    let idx = with_shared_ret(|sh| sh.borrow().rt.app_rules.resolve(focused).rule_index())
        .unwrap_or(-1);
    if st.get_active_app_rule() != idx {
        st.set_active_app_rule(idx);
    }
    // keep the save-name suggestion in step with what the user is actually in right now.
    refresh_profile_suggestion(app, focused);
}

/// `with_shared` that returns a value (None if the shared runtime isn't installed).
fn with_shared_ret<T>(f: impl FnOnce(&SharedRt) -> T) -> Option<T> {
    UI_SHARED.with(|s| s.borrow().as_ref().map(f))
}

// ── refreshers: pull engine state into the view models ──────────────────────

/// EMERGENT audio endpoints — every mic (Capture) and every output/headset/sound-card (Render) the OS
/// exposes, Razer or not, with no hardcoding. Rendered as device rows alongside the HID peripherals.
fn pad_link_mode(path: &str) -> &'static str {
    if path.get(..10).is_some_and(|p| p.eq_ignore_ascii_case("gameinput#")) {
        "gameinput"
    } else if neuron::transport::is_bluetooth_path_str(path) {
        "bluetooth"
    } else {
        "usb"
    }
}

fn pad_display_name(path: &str, vid: u16, pid: u16) -> String {
    if let Some(l) = neuron::layout::for_device(path, vid, pid) {
        return l.name.clone();
    }
    if pid != 0 {
        let named = neuron::badge::name(neuron::registry::CanonicalPid::of(pid));
        let pid_hex = format!("{pid:04x}");
        if !named.trim().is_empty()
            && !named.eq_ignore_ascii_case(&pid_hex)
            && !named.eq_ignore_ascii_case(&format!("pid {pid_hex}"))
        {
            return named;
        }
    }
    "Controller".to_string()
}

fn pad_battery_for(path: &str) -> Option<(f32, bool)> {
    neuron::sensors::snapshot().into_iter().find_map(|e| {
        if e.device.eq_ignore_ascii_case(path) && e.key == "battery" {
            if let neuron::sensors::Reading::Battery { level, charging } = e.reading {
                return Some((level.clamp(0.0, 1.0), charging.unwrap_or(false)));
            }
        }
        None
    })
}

fn pad_rows() -> Vec<DeviceRow> {
    let mut paths: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut insert = |p: String| {
        let key = p.to_ascii_lowercase();
        paths.entry(key).or_insert(p);
    };
    for (p, _) in neuron::analog::sticks() {
        insert(p);
    }
    for e in neuron::sensors::snapshot() {
        insert(e.device);
    }
    for p in neuron::haptics::devices() {
        insert(p);
    }
    for p in neuron::haptics::wideband_devices() {
        if !neuron::sensa::requires_sensa_gate(&p) {
            insert(p);
        }
    }
    let mut out = Vec::new();
    for path in paths.into_values() {
        if neuron::sensa::requires_sensa_gate(&path) {
            continue;
        }
        let vid = u16::from_str_radix(&neuron::controls::vid_from_path(&path), 16).unwrap_or(0);
        let pid = u16::from_str_radix(&neuron::controls::pid_from_path(&path), 16).unwrap_or(0);
        let mode = pad_link_mode(&path);
        let name = pad_display_name(&path, vid, pid);
        let (battery, battery_frac, charging) = match pad_battery_for(&path) {
            Some((lvl, chg)) => (format!("{:.0}%", lvl * 100.0), lvl, chg),
            None => (String::new(), -1.0, false),
        };
        let pid_str = if pid != 0 { format!("{pid:04x}") } else { String::new() };
        out.push(DeviceRow {
            name: name.into(),
            codename: "".into(),
            pid: pid_str.into(),
            mode: mode.into(),
            connected: true,
            firmware: "".into(),
            dpi: "\u{2014}".into(),
            polling: "\u{2014}".into(),
            brightness: "\u{2014}".into(),
            battery: battery.into(),
            battery_frac,
            charging,
            storage: "".into(),
            icon: "pad".into(),
            kind: "pad".into(),
            id: path.into(),
            dialect: "".into(),
            detail: format!("controller \u{00b7} {mode}").into(),
            cap_dpi: false,
            cap_poll: false,
            cap_light: false,
            cap_bright: false,
            cap_bright_set: false,
            cap_scroll: false,
            cap_store: false,
            cap_idle: false,
            cap_plate: false,
            cap_game_mode: false,
            native_only: false,
            cap_fan: false,
            plate: "".into(),
            adopting: false,
            learned: false,
            lighting_trust: 0,
            light_refused: false,
            lights_silent: false,
            lit_by_lamparray: false,
            led_rows: 0,
            led_cols: 0,
        });
    }
    out
}

fn clear_selected_pad_readouts(st: &State) {
    st.set_pad_sticks_line("".into());
    st.set_pad_motion_line("".into());
    st.set_pad_detail_line("".into());
    st.set_pad_haptics_line("".into());
    st.set_pad_can_rumble(false);
}

fn refresh_selected_pad_readouts(st: &State, path: &str) {
    let vid = u16::from_str_radix(&neuron::controls::vid_from_path(path), 16).unwrap_or(0);
    let pid = u16::from_str_radix(&neuron::controls::pid_from_path(path), 16).unwrap_or(0);
    let mode = pad_link_mode(path);
    let detail = if let Some(layout) = neuron::layout::for_device(path, vid, pid) {
        let cal_note = match neuron::layout::calibration_for(path) {
            Some(c) if c.imu.is_some() && !c.axes.is_empty() => "per-unit stick + IMU calibration",
            Some(c) if !c.axes.is_empty() => "per-unit stick calibration",
            _ => "layout default bounds",
        };
        format!("{mode} \u{00b7} {} \u{00b7} {cal_note}", layout.name)
    } else if mode == "gameinput" {
        "gameinput \u{00b7} standard gamepad".to_string()
    } else {
        format!("{mode} \u{00b7} HID descriptor gamepad")
    };
    st.set_pad_detail_line(detail.into());

    let mut sticks: Vec<neuron::analog::Stick> = neuron::analog::sticks()
        .into_iter()
        .filter(|(p, _)| p.eq_ignore_ascii_case(path))
        .map(|(_, s)| s)
        .collect();
    sticks.sort_by_key(|s| s.axes);
    let sticks_line = sticks
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let tag = match idx {
                0 => "L",
                1 => "R",
                _ => "S",
            };
            format!("{tag} ({:+.2}, {:+.2})", s.x, s.y)
        })
        .collect::<Vec<_>>()
        .join("  \u{00b7}  ");
    st.set_pad_sticks_line(sticks_line.into());

    let motion_line = neuron::sensors::snapshot()
        .into_iter()
        .find_map(|e| {
            if e.device.eq_ignore_ascii_case(path) && e.key == "motion" {
                if let neuron::sensors::Reading::Motion {
                    accel: [ax, ay, az],
                    gyro: [gx, gy, gz],
                } = e.reading
                {
                    return Some(format!(
                        "accel ({ax:+.2}, {ay:+.2}, {az:+.2}) g \u{00b7} gyro ({:+.1}, {:+.1}, {:+.1}) \u{00b0}/s",
                        gx.to_degrees(),
                        gy.to_degrees(),
                        gz.to_degrees(),
                    ));
                }
            }
            None
        })
        .unwrap_or_default();
    st.set_pad_motion_line(motion_line.into());

    let has_wb = neuron::haptics::wideband_devices()
        .iter()
        .any(|d| d.eq_ignore_ascii_case(path));
    let has_pad = neuron::haptics::devices()
        .iter()
        .any(|d| d.eq_ignore_ascii_case(path));
    let (haptics_line, can_rumble) = if has_wb {
        ("HD Rumble \u{00b7} wideband actuator", true)
    } else if has_pad {
        ("rumble motor sink ready", true)
    } else {
        ("no motor backend registered", false)
    };
    st.set_pad_haptics_line(haptics_line.into());
    st.set_pad_can_rumble(can_rumble);
}

fn audio_rows() -> Vec<DeviceRow> {
    use neuron::audio::Flow;
    let mut out = Vec::new();
    for (flow, kind, icon) in [
        (Flow::Capture, "mic", "mic"),
        (Flow::Render, "output", "output"),
    ] {
        for e in neuron::audio::endpoints(flow) {
            // RAZER-ONLY: this is a Razer control tool, not the system mixer. Brand-scope by the
            // endpoint's product name — any Razer audio gear (Seiren, Kraken, USB sound card, …) emerges
            // automatically; the Oculus virtual audio / NVIDIA monitor speakers / etc. are not Razer
            // hardware and stay out. (A future hardening could resolve the endpoint's USB VID == 0x1532.)
            if !e.name.to_lowercase().contains("razer") {
                continue;
            }
            let vol = (e.volume * 100.0).round() as i32;
            let detail = if e.muted {
                format!("{kind} \u{00b7} muted")
            } else {
                format!("{kind} \u{00b7} {vol}%")
            };
            out.push(DeviceRow {
                name: e.name.into(),
                codename: "".into(),
                pid: "".into(),
                mode: "".into(),
                connected: true,
                firmware: "\u{2014}".into(),
                dpi: "\u{2014}".into(),
                polling: "\u{2014}".into(),
                brightness: "\u{2014}".into(),
                battery: "".into(),
                battery_frac: -1.0,
                charging: false,
                storage: "".into(),
                icon: icon.into(),
                kind: kind.into(),
                id: e.id.into(),
                // audio endpoints are Core-Audio faces, NOT dialect control planes — empty dialect
                // (they never route through the plane resolver, and their selection branch returns
                // before touching selected_dialect / the seeded plane key).
                dialect: "".into(),
                detail: detail.into(),
                // audio endpoints have none of the HID capabilities — the audio card shows instead.
                cap_dpi: false,
                cap_poll: false,
                cap_light: false,
                cap_bright: false,
                cap_bright_set: false,
                cap_scroll: false,
                cap_store: false,
                cap_idle: false,
                cap_plate: false,
                cap_game_mode: false, // audio endpoints have no firmware game mode
                native_only: false,
                cap_fan: false,
                plate: "".into(), // audio endpoints have no plate
                adopting: false,  // audio endpoints are never HID-adopted
                learned: false,
                lighting_trust: 0,
                light_refused: false,
                lights_silent: false,
                lit_by_lamparray: false,
                led_rows: 0,
                led_cols: 0,
            });
        }
    }
    out
}

type Spatial3dEntry = (Vec<(i32, i32, i32)>, (i32, i32, i32));

fn visual_spatial_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, Spatial3dEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Spatial3dEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Render the emergent procedural hardware blueprint for the selected device from its live
/// pipeline metadata (zero per-PID lookup tables) and push it into `State.selected-device-visual`.
fn refresh_selected_device_visual(app: &AppWindow, row: Option<&DeviceRow>) {
    let st = app.global::<State>();
    let Some(row) = row else {
        st.set_selected_device_visual_ready(false);
        return;
    };
    let ac = app.global::<Theme>().get_accent();
    let mode_lower = row.mode.to_ascii_lowercase();
    let wireless = row.cap_idle
        || mode_lower.contains("dongle")
        || mode_lower.contains("wireless")
        || mode_lower.contains("bt")
        || mode_lower.contains("bluetooth");
    let pid_seed = u32::from_str_radix(row.pid.as_str(), 16).unwrap_or_else(|_| {
        row.name
            .bytes()
            .fold(0x811c_9dc5u32, |h, b| h.wrapping_mul(0x0100_0193) ^ u32::from(b))
    });
    let cap_haptics = row.kind == "headset";
    let kind = neuron::device_visual::VisualKind::from_metadata(
        row.kind.as_str(),
        row.name.as_str(),
        row.cap_dpi,
        cap_haptics,
    );
    let audio_level = if row.kind == "mic" || row.kind == "output" {
        (st.get_device_volume() / 100.0).clamp(0.0, 1.0)
    } else {
        -1.0
    };
    let mut spec = neuron::device_visual::HardwareVisualSpec {
        kind,
        rows: u8::try_from(row.led_rows.max(0)).unwrap_or(u8::MAX),
        cols: u8::try_from(row.led_cols.max(0)).unwrap_or(u8::MAX),
        wireless,
        connected: row.connected,
        charging: row.charging,
        battery_frac: row.battery_frac,
        cap_dpi: row.cap_dpi,
        cap_scroll: row.cap_scroll,
        cap_light: row.cap_light,
        cap_plate: row.cap_plate,
        cap_game_mode: row.cap_game_mode,
        cap_haptics,
        plate: row.plate.to_string(),
        learned: row.learned,
        accent: [ac.red(), ac.green(), ac.blue()],
        seed: pid_seed,
        audio_level,
        muted: st.get_device_muted(),
        frame: Vec::new(),
        ..Default::default()
    };
    if let Some((positions_um, bounds_um)) = visual_spatial_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(row.id.as_str())
        .cloned()
    {
        spec.apply_spatial_3d(&positions_um, bounds_um);
    }
    let dna = neuron::device_visual::compute_morphology(&spec);
    const W: u32 = 320;
    const H: u32 = 136;
    let rgba = neuron::device_visual::render_rgba(&spec, W, H);
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, W, H);
    st.set_selected_device_visual(slint::Image::from_rgba8_premultiplied(buf));
    st.set_selected_device_visual_ready(true);
    st.set_selected_morph_finish(if dna.dims_measured && dna.mass_measured {
        dna.finish.label().into()
    } else {
        "".into()
    });
    st.set_selected_morph_dims(if dna.dims_measured {
        spec.dims_mm
            .map(|[w, d, h]| format!("{w:.1} × {d:.1} × {h:.1} mm"))
            .unwrap_or_default()
            .into()
    } else {
        "".into()
    });
    st.set_selected_morph_ratios(if dna.dims_measured {
        format!("W/D {:.2} · H/D {:.2} · {:.1}° cant", dna.alpha_w, dna.alpha_h, dna.cant_deg).into()
    } else {
        "".into()
    });
    st.set_selected_spatial_zone_count(i32::try_from(spec.sparse_leds.len()).unwrap_or(i32::MAX));
    st.set_selected_morph_learned(spec.learned);
}

fn refresh_selected_device_visual_current(app: &AppWindow) {
    use slint::Model;
    let st = app.global::<State>();
    let idx = st.get_selected_device();
    if idx < 0 {
        refresh_selected_device_visual(app, None);
        return;
    }
    let row = st.get_devices().row_data(idx as usize);
    refresh_selected_device_visual(app, row.as_ref());
}

/// The selected device row's audio endpoint id, if it IS an audio device (mic/output).
fn selected_audio_id(st: &State) -> Option<String> {
    use slint::Model;
    let i = st.get_selected_device();
    if i < 0 {
        return None;
    }
    let row = st.get_devices().row_data(i as usize)?;
    let kind = row.kind.to_string();
    (kind == "mic" || kind == "output").then(|| row.id.to_string())
}

/// The selected device row's DISPLAY NAME, if it IS an audio device (mic/output) — the Core-Audio
/// endpoint name a hardware-mute event's product string is matched against in `notify_hardware_mute`,
/// so a tap only ever flips the row of the mic that actually pushed it.
fn selected_audio_name(st: &State) -> Option<String> {
    use slint::Model;
    let i = st.get_selected_device();
    if i < 0 {
        return None;
    }
    let row = st.get_devices().row_data(i as usize)?;
    let kind = row.kind.to_string();
    (kind == "mic" || kind == "output").then(|| row.name.to_string())
}

/// Repaint the SELECTED audio row's subtitle ("mic · 62%" / "output · muted") from the live
/// device-volume/mute state, so the channel strip in the list never contradicts the card after a
/// drag/mute (no full rescan needed — just the one row).
fn patch_selected_audio_detail(st: &State) {
    use slint::Model;
    let i = st.get_selected_device();
    if i < 0 {
        return;
    }
    let rows = st.get_devices();
    let Some(mut row) = rows.row_data(i as usize) else {
        return;
    };
    let kind = row.kind.to_string();
    if kind != "mic" && kind != "output" {
        return;
    }
    row.detail = if st.get_device_muted() {
        format!("{kind} \u{00b7} muted")
    } else {
        format!("{kind} \u{00b7} {}%", st.get_device_volume().round() as i32)
    }
    .into();
    rows.set_row_data(i as usize, row);
}

/// Apply selection to device row `idx`: set the kind (which gates the panel) + name, and seed the
/// per-kind controls — a mic/output loads its live volume + mute; a HID device points the runtime at
/// its pid and seeds FEEL + the perf/effects panels (the heavy re-reads only when the device CHANGED).
fn select_device_at(app: &AppWindow, sh: &SharedRt, idx: i32) {
    use slint::Model;
    let st = app.global::<State>();
    // Walking away from a dirty FEEL deck DISCARDS its drafts (the new selection re-seeds them from
    // hardware). Note it honestly — read BEFORE any mutation, and only when this is a genuine switch to
    // a DIFFERENT row (a same-row refresh/apply re-select must not cry "discarded").
    if st.get_feel_dirty() && st.get_selected_device() >= 0 && st.get_selected_device() != idx {
        st.set_status_line("unapplied feel edits discarded".into());
    }
    let rows = st.get_devices();
    let n = rows.row_count() as i32;
    // idx < 0 is a deliberate "select nothing" (an all-adopting list has no auto-pickable row), so
    // it routes into the same clear branch as an empty list — never clamped up to row 0.
    if n == 0 || idx < 0 {
        publish_lighting_target(None);
        st.set_selected_device(-1);
        st.set_selected_device_kind("".into());
        st.set_selected_device_name("\u{2014}".into());
        refresh_selected_device_visual(app, None);
        // No longer a startup-only nicety: this fires on real transitions AWAY from a capable device
        // (the list going all-adopting after a mid-probe unplug, or emptying out), so every gate the
        // row path SETS below must be UNSET here — otherwise the FEEL deck keeps rendering the previous
        // device's DPI/report/store controls against no selection, and an apply routes into stale state.
        st.set_sel_can_dpi(false);
        st.set_sel_can_poll(false);
        st.set_sel_can_light(false); // nothing selected → LIGHTING shows its "no device" empty state
        st.set_sel_can_bright_set(false); // and the FEEL brightness fader (the WRITE gate) goes too
        st.set_sel_can_scroll(false);
        st.set_sel_can_store(false);
        st.set_sel_can_idle(false);
        st.set_sel_can_hyperpoll(false);
        st.set_sel_can_lod_async(false);
        st.set_sel_can_plate(false);
        // the KEY GUARD firmware sibling gate — unset with every other row gate (the round-8 rule)
        // and reset every perf-sweep-seeded device-truth control uniformly via reset_perf_sweep_state.
        st.set_sel_can_game_mode(false);
        st.set_sel_native_only(false);
        st.set_sel_can_fan(false);
        st.set_fan_write_enabled(false);
        st.set_fan_status("".into());
        clear_selected_pad_readouts(&st);
        reset_perf_sweep_state(&st, false);
        stamp_feel_baseline(&st);
        // MECHANICAL ADVANTAGES is per-SELECTED-device: nothing selected → the whole section is gone,
        // never a stray "GATED" card under no device.
        st.set_snap_tap_supported(false);
        st.set_selected_plate("".into());
        // seeded_key describes the panel's CURRENT seed — a cleared panel is seeded with nothing, so
        // the key must go too. Otherwise a same-unit reselect after an unplug/replug (unit ids are
        // port-stable, and a re-arriving KNOWN device bumps no registry_gen) would find (unit, gen)
        // still matching the stale key → changed == false → the reseed (init_perf_controls /
        // refresh_effects / init_grid / seed_perf_async, and the saved-lighting resume riding
        // seed_perf_async's completion) is skipped, orphaning the FEEL readouts on cleared state.
        // The selected PLANE's dialect goes with the cleared unit — the (pid, unit, dialect) identity
        // is emptied as a whole (pid/unit are healed to none by scan's auto-pick when the list went
        // all-adopting; the dialect is the third leg of that same emptied tuple).
        {
            let mut s = sh.borrow_mut();
            s.rt.seeded_key = None;
            s.rt.selected_dialect = String::new();
        }
        return;
    }
    let i = idx.clamp(0, n - 1);
    let Some(row) = rows.row_data(i as usize) else {
        return;
    };
    st.set_selected_device(i);
    st.set_selected_device_name(row.name.clone());
    st.set_selected_device_kind(row.kind.clone());
    refresh_selected_device_visual(app, Some(&row));
    // surface the selected device's capabilities so the panel shows only controls it can do.
    st.set_sel_can_dpi(row.cap_dpi);
    st.set_sel_can_poll(row.cap_poll);
    st.set_sel_can_light(row.cap_light);
    st.set_sel_can_bright_set(row.cap_bright_set);
    st.set_sel_can_scroll(row.cap_scroll);
    st.set_sel_can_store(row.cap_store);
    st.set_sel_can_idle(row.cap_idle);
    // This row's pid (its own hex field — `id` is the unit key now), parsed once — keys both the
    // per-device plate readout and the hyperpoll gate. Audio endpoints have an empty pid → 0, and
    // they're never plate/hyperpoll-capable anyway.
    let pid = u16::from_str_radix(row.pid.as_str(), 16).unwrap_or(0);
    // MECHANICAL ADVANTAGES gate: Snap Tap belongs to a capable keyboard and the DEVICE panel tunes
    // one device at a time — so the section shows ONLY when THIS selected device can do it. A capable
    // board connected but not selected must never surface Snap Tap under a mouse (or any other device).
    st.set_snap_tap_supported(row.kind == "keyboard" && pid_supports_snap_tap(pid));
    // SIDE PLATE: a device with a [side_plates] map surfaces the last plate the mouse pushed. The plate
    // has NO getter (push-only), so seed from THIS device's last-known value the confirmation core
    // recorded (hidwatch feeds it per-pid); a light poll keeps it fresh after this. Others show nothing.
    st.set_sel_can_plate(row.cap_plate);
    // the KEY GUARD's firmware sibling — the keyboard's device-side Win-key kill. Its live state
    // (game-mode-on) is seeded from the perf-snapshot sweep's completion (see seed_perf_async).
    st.set_sel_can_game_mode(row.cap_game_mode);
    st.set_sel_native_only(row.native_only);
    st.set_sel_can_fan(row.cap_fan);
    st.set_fan_write_enabled(row.cap_fan && neuron::writes::cooling_pad_fan_write_enabled());
    st.set_fan_status("".into());
    st.set_selected_plate(if row.cap_plate {
        neuron::confirm::last_plate(pid).unwrap_or_default().into()
    } else {
        "".into()
    });
    // EXTENDED HyperPolling (>1000Hz, 0x00/0x40) is only real on known extended-PID hardware — the
    // HyperPolling Wireless Dongle + Viper-8K-class. The Naga's stock dongle (0x00A8) is legacy-capped
    // at 1000Hz, so its card shows an honest "use REPORT RATE" note instead of fake 2000–8000Hz chips.
    st.set_sel_can_hyperpoll(pid_supports_hyperpoll(pid));
    st.set_sel_can_lod_async(neuron::writes::lod_async_write_enabled(pid));
    if !neuron::writes::lod_async_write_enabled(pid) {
        st.set_lod_async(false);
    }
    // The 0x00/0xC0 getter is graded below `capture` in the ledger, so the readout shows only a rate
    // this device confirmed after a write; 0 reads as unknown in the UI.
    st.set_ingame_wired_hz(neuron::writes::verified_in_game_polling(pid).unwrap_or(0) as f32);
    let kind = row.kind.to_string();
    if kind == "mic" || kind == "output" {
        // load the SELECTED endpoint's live volume + mute (not the system default).
        let id = row.id.to_string();
        let flow = if kind == "mic" {
            neuron::audio::Flow::Capture
        } else {
            neuron::audio::Flow::Render
        };
        if let Some(e) = neuron::audio::endpoints(flow)
            .into_iter()
            .find(|e| e.id == id)
        {
            st.set_device_volume((e.volume * 100.0).round());
            st.set_device_muted(e.muted);
        }
        // CAPABILITY, not string policy: a mic is "hardware-owned" only when a registry def both
        // declares a MuteState push and claims THIS endpoint (Seiren-class). An output row's OS mute
        // IS its real mute (never hardware-owned); a mic with no such def (BlackShark-class) hides
        // its mute control entirely instead of showing a misleading OS-only toggle (see device.slint).
        st.set_device_mute_hardware(kind == "mic" && endpoint_has_hardware_mute(&row.name));
        // The WRITE facet: an output endpoint's OS mute IS a real, writable mute (always true); a mic
        // is interactive only when its arming dialect PROVED a setter (`endpoint_mute_writable`) — the
        // Seiren (read-only) stays false here, so device.slint renders it as a live indicator, not a
        // toggle that would silently no-op against the firmware.
        st.set_device_mute_writable(kind == "output" || endpoint_mute_writable(&row.name));
        clear_selected_pad_readouts(&st);
    } else if kind == "pad" {
        refresh_selected_pad_readouts(&st, row.id.as_str());
    } else {
        clear_selected_pad_readouts(&st);
        // HID: point the runtime at this UNIT (pid parsed above; `row.id` is the physical unit's
        // path instance) + seed the FEEL fader from its live reads.
        let changed = {
            let mut s = sh.borrow_mut();
            // Point the runtime at this UNIT unconditionally — even a learning row: selecting it is
            // a PROMISE that when the real registry-backed row flips in (same unit id) the selection
            // is already on it, so it carries over with zero user action.
            s.rt.selected_pid = pid;
            s.rt.selected_unit = row.id.to_string();
            // The third leg of the selection identity — the control PLANE's family. A learning row
            // carries its CLAIMING dialect, so when the real registry-backed row flips in (same unit
            // AND same dialect) the plane identity is unchanged and the selection carries over.
            s.rt.selected_dialect = row.dialect.to_string();
            // A learning row is INERT: it has no def to seed against, so we neither reseed nor stamp
            // seeded_key. Leaving the key STALE is exactly what makes the learning→real flip register
            // as a change — the reseed then runs against the real def, not this ghost. Only a real
            // row computes/stamps the (unit, dialect, registry-generation) key.
            if row.adopting {
                false
            } else {
                // The panel's seed identity is the PLANE (unit, dialect), not just the unit —
                // qualified by the registry generation so a same-plane reselect after a registry
                // reload still reseeds (its def may have been swapped underneath: the learning→real
                // adoption flip is the common reload; a user-edited devices/auto file is the same
                // shape). The dialect leg is what keeps a future two-family unit's two channel rows
                // as DISTINCT seed identities on one unit id.
                let key = (row.id.to_string(), row.dialect.to_string(), s.rt.registry_gen);
                let c = s.rt.seeded_key.as_ref() != Some(&key);
                if c {
                    s.rt.seeded_key = Some(key);
                }
                c
            }
            // Deliberate parity with the old code: selecting an AUDIO endpoint never touches the key
            // (that branch returns above), so HID → mic → same HID still skips the reseed — the key
            // still matches, no def moved. Switching which board you're EDITING no longer stops the
            // others either: each board's stream is independent, so the keyboard keeps animating
            // while you work on the mouse.
        };
        if let Ok(v) = row.dpi.trim().parse::<f32>() {
            st.set_dpi(v);
        }
        if let Ok(v) = row
            .polling
            .trim()
            .trim_end_matches("Hz")
            .trim()
            .parse::<f32>()
        {
            st.set_polling_hz(v);
        }
        if let Ok(v) = row
            .brightness
            .trim()
            .trim_end_matches('%')
            .trim()
            .parse::<f32>()
        {
            st.set_brightness(v);
        }
        // only a SWITCH re-seeds: config-derived controls sync + effects/grid (registry reads),
        // then the live device round-trips (stages/idle/LOD) land asynchronously so the click
        // itself never blocks on the wire. The newly-selected board's persisted lighting resumes
        // from that sweep's completion (see `seed_perf_async` for the ordering rationale) —
        // still gated on LIGHTING_READY so the INITIAL install-time selection stays state-only
        // (restore_lighting owns that first stream and flips the gate).
        if changed {
            init_perf_controls(app);
            st.set_selected_effect(-1);
            st.set_applied_effect(-1);
            // a fresh device starts with the brush down (not a stale per-LED editor from the last board);
            // its own persisted stack is loaded by the async completion's load_lighting_into_state.
            st.set_light_brush_on(false);
            refresh_effects(app, sh);
            init_grid(app, sh);
            seed_perf_async(app, sh, true);
        }
        // stamp the FEEL dirty baselines to what we just seeded synchronously (dpi/polling/brightness).
        // The async stage/LOD sweep re-stamps once its readouts land (see seed_perf_async) so the stage
        // list + active stage are baselined against hardware truth too — but this makes a same-unit
        // reselect / a post-apply refresh (no async) read clean immediately.
        stamp_feel_baseline(&st);
    }
    publish_lighting_target(if row.cap_light && !row.adopting {
        Some((pid, row.id.to_string()))
    } else {
        None
    });
}

/// Extract a beacon-using macro's question(s) from its Python source — every `neuron.ask("…")` string
/// literal, " · "-joined. Returns None if the macro never calls `ask(` (a word-boundary check skips
/// `task(`/`mask(`/`my_ask(`); a macro that asks a COMPUTED question is reported "(question set at run
/// time)" so it still lists. Substring-based by design — fast, and a false hit only over-lists a row.
fn beacon_questions(src: &str) -> Option<String> {
    let mut questions: Vec<String> = Vec::new();
    let mut any = false;
    let mut from = 0;
    while let Some(rel) = src[from..].find("ask(") {
        let at = from + rel;
        from = at + 4;
        // a real call: the char before "ask" must not extend an identifier (skip t·ask, m·ask, my_ask).
        if src[..at]
            .chars()
            .last()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        any = true;
        // pull the FIRST string-literal argument, tolerating an f/r/b/u string prefix.
        let arg = src[from..]
            .trim_start()
            .trim_start_matches(['f', 'F', 'r', 'R', 'b', 'B', 'u', 'U']);
        let mut ch = arg.chars();
        if let Some(q @ ('"' | '\'')) = ch.next() {
            let body: String = ch.take_while(|&c| c != q).collect();
            if !body.is_empty() {
                questions.push(body);
            }
        }
    }
    if !any {
        None
    } else if questions.is_empty() {
        Some("(question set at run time)".into())
    } else {
        Some(questions.join("  ·  "))
    }
}

/// Rebuild the SYSTEM panel's BEACONS registry — every macro whose source calls `neuron.ask`, with the
/// question(s) it raises. Cheap (a handful of small files); run at startup and after a macro save.
pub fn refresh_beacon_macros(app: &AppWindow) {
    let rows: Vec<BeaconMacro> = neuron::macros::macro_host::scan_macro_dir()
        .into_iter()
        .filter_map(|(id, src)| {
            beacon_questions(&src).map(|asks| BeaconMacro {
                name: id.into(),
                asks: asks.into(),
            })
        })
        .collect();
    app.global::<State>()
        .set_beacon_macros(ModelRc::new(VecModel::from(rows)));
}

// ── WORKSHOP catalog: every macro on disk as an emergent, at-a-glance card ───────────────────────

/// Count every node in a macro tree, descending into flow bodies — the catalog's "size at a glance"
/// (so a one-line macro whose single `if` holds ten steps reads as the larger thing it is).
fn count_macro_nodes(nodes: &[MacroNode]) -> i32 {
    let mut n = 0i32;
    for node in nodes {
        n += 1;
        n += match node {
            MacroNode::Ask { yes, no, .. } => count_macro_nodes(yes) + count_macro_nodes(no),
            MacroNode::If { then_, else_, .. } => {
                count_macro_nodes(then_) + count_macro_nodes(else_)
            }
            MacroNode::RepeatN { body, .. }
            | MacroNode::RepeatWhile { body, .. }
            | MacroNode::ForEach { body, .. } => count_macro_nodes(body),
            MacroNode::Try { body, except_ } => count_macro_nodes(body) + count_macro_nodes(except_),
            _ => 0,
        };
    }
    n
}

/// Count a macro's DECLARED options by reading its own `NEURON_OPTIONS` list straight from source —
/// emergent (no registration or sidecar needed, so it's right even for a just-dropped-in file) and
/// cheap. Each option entry carries a `"key"`, so the number of those WITHIN the list literal is the
/// option count; the bracket-matched scan keeps a stray `"key"` elsewhere in the file from inflating
/// it. 0 when the macro declares no options.
fn option_count_from_source(src: &str) -> i32 {
    let Some(start) = src.find("NEURON_OPTIONS") else {
        return 0;
    };
    let rest = &src[start..];
    let Some(lb) = rest.find('[') else {
        return 0;
    };
    let mut depth = 0i32;
    let mut end = rest.len();
    for (i, c) in rest[lb..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    end = lb + i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let block = &rest[lb..end];
    (block.matches("\"key\"").count() + block.matches("'key'").count()) as i32
}

/// Collect every macro id an action references, descending into `Sequence` steps — so a macro fired
/// as one step of a multi-step bind still shows its trigger. Only Python script refs (the warm-macro
/// tier) are macro ids; Shell/File refs are inline commands / paths, not macros.
fn collect_macro_ids(action: &neuron::action::Action, out: &mut Vec<String>) {
    use neuron::action::{Action, ScriptKind};
    match action {
        Action::Script { script } if script.kind == ScriptKind::Python => {
            out.push(script.id.clone());
        }
        Action::Sequence { steps } => {
            for s in steps {
                collect_macro_ids(&s.action, out);
            }
        }
        _ => {}
    }
}

/// Map each macro id -> the binding trigger(s) that fire it, cross-ref'd from the SAME rule set live
/// dispatch uses (the assembled spine rules + the GUI-authored sidecar). One macro may be bound more
/// than once; each label is `Trigger::describe()` (what the bindings list shows). Macros referenced
/// by no rule simply don't appear (the catalog renders them as "(unbound)").
fn macro_trigger_map(sh: &SharedRt) -> HashMap<String, Vec<String>> {
    let rules = sh.borrow().rt.live_rules();
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for r in &rules {
        let mut ids = Vec::new();
        collect_macro_ids(&r.action, &mut ids);
        if ids.is_empty() {
            continue;
        }
        let label = trigger_text(&r.trigger);
        for id in ids {
            let entry = map.entry(id).or_default();
            if !entry.contains(&label) {
                entry.push(label.clone());
            }
        }
    }
    map
}

/// One in-flight catalog rebuild at a time — so refreshes (open/save/reload) coalesce instead of
/// stacking parse workers on the serial sidecar. The running worker already reads the current disk.
static MACRO_CATALOG_BUILDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Rebuild the WORKSHOP catalog model — every macro on disk as an emergent card: the plain-English
/// summary walked from its OWN nodes (neuron-core's `summarize`), its node count, its declared option
/// count, and the trigger(s) that fire it. The cheap parts (the file list, option counts, the trigger
/// cross-ref) run here on the UI thread; the per-macro PARSE the summary needs goes through the warm
/// sidecar (blocks up to `FIRE_BUDGET`), so it runs OFF the UI thread and posts the finished model back.
pub(crate) fn refresh_macro_catalog(app: &AppWindow) {
    use std::sync::atomic::Ordering;
    // one rebuild at a time — a request while a worker is running is dropped (it reads fresh disk).
    if MACRO_CATALOG_BUILDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let triggers = with_shared_ret(macro_trigger_map).unwrap_or_default();
    app.global::<State>().set_macro_catalog_building(true);
    let back = app.as_weak();
    let release_w = app.as_weak();
    crate::worker::spawn_guarded(
        "neuron-glue-catalog",
        move || {
            MACRO_CATALOG_BUILDING.store(false, Ordering::SeqCst);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = release_w.upgrade() {
                    app.global::<State>().set_macro_catalog_building(false);
                }
            });
        },
        move || {
        let macros = neuron::macros::macro_host::scan_macro_dir();
        let names: Vec<String> = macros.iter().map(|(id, _)| id.clone()).collect();
        let rows: Vec<MacroCard> = macros
            .into_iter()
            .map(|(id, src)| {
                let (summary, steps) = match neuron::macros::parse_macro(&src) {
                    Ok(nodes) => (neuron::macros::summarize(&nodes), count_macro_nodes(&nodes)),
                    // a syntax-broken file still earns a card — say so honestly rather than "empty".
                    Err(_) => ("couldn't read steps (syntax error?)".to_string(), 0),
                };
                let options = option_count_from_source(&src);
                let mode = neuron::macros::mode_from_source(&src)
                    .map_or("INVALID", neuron::macros::MacroMode::label);
                let trigger = match triggers.get(&id) {
                    Some(ts) if !ts.is_empty() => ts.join("  \u{00b7}  "),
                    _ => "(unbound)".to_string(),
                };
                MacroCard {
                    name: id.into(),
                    summary: summary.into(),
                    steps,
                    options,
                    mode: mode.into(),
                    trigger: trigger.into(),
                }
            })
            .collect();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = back.upgrade() {
                let st = app.global::<State>();
                let index = st.get_clipboard_macro_index().clamp(0, names.len().saturating_sub(1) as i32);
                st.set_clipboard_macro_index(index);
                st.set_clipboard_macros(ModelRc::new(VecModel::from(
                    names.into_iter().map(SharedString::from).collect::<Vec<_>>(),
                )));
                st.set_macro_catalog(ModelRc::new(VecModel::from(rows)));
            }
        });
        },
    );
}

/// Load a macro from disk INTO the editor: set the name + source, recompute has-ask, then re-parse
/// into the blocks canvas (which also reseeds the Rust working tree) via the one existing parse path
/// (`refresh-macro-blocks`). Used by a catalog card click and by reload (refreshing the open macro
/// from disk). A missing/unreadable id is a no-op — the catalog only offers ids that exist.
fn load_macro_into_editor(app: &AppWindow, id: &str) {
    let Some(src) = neuron::macros::macro_host::load_macro(id) else {
        return;
    };
    let st = app.global::<State>();
    st.set_macro_name(id.into());
    st.set_macro_has_ask(src.contains("neuron.ask"));
    if let Ok(mode) = neuron::macros::mode_from_source(&src) {
        st.set_macro_raw(mode == MacroMode::Raw);
    }
    st.set_macro_source(src.clone().into());
    st.set_macro_status(format!("loaded '{id}' \u{2014} edit it, then save").into());
    // off-thread parse -> blocks + working-tree reseed (refresh-macro-blocks owns both); one path.
    st.invoke_refresh_macro_blocks(src.into());
}

/// A state change a device PUSHED, on its way to the view.
///
/// One arm per observable so the shim below stays one function as more are wired through it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observed {
    Dpi(u32),
    /// The swappable side plate's resolved label ("12-button", "detached", …).
    Plate(String),
}

/// Post a device-pushed observation onto the UI thread.
///
/// The device reports every onboard change within milliseconds, and until this existed that report
/// stopped at the notification core: the view only learned device state from a full hardware scan,
/// so the DPI on screen stayed wrong until something happened to trigger one. This is the last hop
/// of a path that already existed, not a second path — the same reach-back
/// [`notify_hardware_mute`] uses, from the same reader threads.
///
/// Deliberately a two-line shim: every decision lives in [`apply_observation`], which takes an
/// `&AppWindow` and so can be driven directly by a test without the global handle or an event loop.
pub fn post_observation(pid: u16, obs: Observed) {
    let Some(weak) = UI.get() else { return };
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(app) = weak.upgrade() else { return };
        apply_observation(&app, pid, obs);
    });
}

/// Land an observation on the view: patch the owning device's ROW, and re-seed the editable control
/// only when the user is not mid-edit.
///
/// Row and draft are different questions. The row is what the hardware says and is always corrected.
/// The draft is what the user is typing, and stomping it mid-edit would be worse than the staleness
/// this fixes — so it moves only when it still equals what the row said a moment ago, which is
/// exactly the case where nobody has touched it.
///
/// Gated on device IDENTITY, never on selection: the same rule [`notify_hardware_mute`] records as a
/// past bug, where gating on selection silently dropped a correct value because nothing was selected
/// yet at launch.
pub fn apply_observation(app: &AppWindow, pid: u16, obs: Observed) {
    use slint::Model;
    let st = app.global::<State>();
    let rows = st.get_devices();
    for i in 0..rows.row_count() {
        let Some(mut row) = rows.row_data(i) else { continue };
        if u16::from_str_radix(row.pid.as_str(), 16).ok() != Some(pid) {
            continue;
        }
        let selected = st.get_selected_device() == i as i32;
        match &obs {
            Observed::Dpi(dpi) => {
                let text: slint::SharedString = format!("{dpi}").into();
                if !row.cap_dpi || row.dpi == text {
                    continue; // not this row's business, or already current — no repaint
                }
                let was = row.dpi.clone();
                row.dpi = text;
                if selected {
                    refresh_selected_device_visual(app, Some(&row));
                }
                rows.set_row_data(i, row);
                // Only the SELECTED row owns the editable fader, and only an untouched draft follows.
                if selected && was.trim().parse::<f32>().ok() == Some(st.get_dpi()) {
                    st.set_dpi(*dpi as f32);
                }
            }
            Observed::Plate(label) => {
                let text: slint::SharedString = label.as_str().into();
                if !row.cap_plate || row.plate == text {
                    continue;
                }
                row.plate = text.clone();
                if selected {
                    refresh_selected_device_visual(app, Some(&row));
                }
                rows.set_row_data(i, row);
                // The plate has no editable twin, so the readout simply follows.
                if selected && st.get_selected_plate() != text {
                    st.set_selected_plate(text);
                }
            }
        }
    }
}

/// Kick ONE guarded background hardware scan (worker enumerates + reads off-thread, result
/// hops back to the UI thread and lands through the shared `apply_scanned_devices` tail).
/// Shared by the `ADOPT_WATCH_TIMER` tick AND the stale-result re-kick below — one spawn shape,
/// so the two callers can't drift. No-op if a scan is already in flight (the one-slot guard).
///
/// SLOT LIFETIME = scan lifetime INCLUDING the UI-thread application (review finding,
/// 2026-07-09): releasing the slot at scan-end let the 1s timer launch scan B (resolved
/// against a pre-adoption registry) while scan A's result still sat in the event-loop queue —
/// A's completion would then mark stale and try to re-kick, the re-kick would no-op against
/// B's held slot, and B would land LAST with old-registry rows and a clean flag, with the
/// timer already stopped by the successful adoption. The RAII `SlotHeld` below closes that:
/// the slot travels worker → event-loop closure and releases only when the result has been
/// APPLIED (or provably never will be — every early exit drops it too). At most one scan
/// result can ever be in flight, so results can't arrive out of order by construction.
/// Set when a rescan was asked for while one was already in flight. The in-flight scan may have
/// enumerated before the write that asked, so its rows can be a version behind; whoever lands a
/// scan checks this and kicks one more. Without it, the refused kick is simply lost and the rows
/// keep showing the pre-write value until something else happens to rescan.
static RESCAN_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A HID device arrived or left: rescan from the UI thread, which also adopts what is new. A
/// scan already in flight takes the request on when it lands.
pub fn request_device_scan() {
    let Some(w) = UI.get().cloned() else { return };
    let _ = slint::invoke_from_event_loop(move || spawn_background_scan(&w));
}

/// The units (row ids) whose live lighting stream is being refused, so a rebuilt row keeps its lamp.
static LIGHT_REFUSED: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn light_refused(unit: &str) -> bool {
    LIGHT_REFUSED.lock().is_ok_and(|s| s.contains(unit))
}

/// A unit's lighting stream started or stopped being refused: patch its row in place.
pub fn set_light_refused(unit: &str, refused: bool) {
    let changed =
        LIGHT_REFUSED.lock().is_ok_and(|mut s| if refused { s.insert(unit.to_string()) } else { s.remove(unit) });
    if !changed {
        return;
    }
    let Some(w) = UI.get().cloned() else { return };
    let unit = unit.to_string();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(app) = w.upgrade() else { return };
        let rows = app.global::<State>().get_devices();
        for i in 0..rows.row_count() {
            if let Some(mut r) = rows.row_data(i) {
                if r.id == unit.as_str() && !r.dialect.is_empty() && r.light_refused != refused {
                    r.light_refused = refused;
                    rows.set_row_data(i, r);
                }
            }
        }
    });
}

/// The check the drawer is showing, so a slower other one can't overwrite it.
static CHECK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Hands out each check's sequence number.
static CHECK_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Rows whose sweep is on the wire, with the sequence number each started under.
static CHECK_ACTIVE: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());
/// The newest check's result and the row it belongs to, for copy and report.
static LAST_CHECK: std::sync::Mutex<Option<(String, String, u16, neuron::devcheck::DeviceCheck)>> =
    std::sync::Mutex::new(None);

/// The open drawer's check, once it has landed.
fn open_check(st: &State) -> Option<(String, u16, neuron::devcheck::DeviceCheck)> {
    let id = st.get_check_id();
    LAST_CHECK.lock().ok().and_then(|l| {
        l.as_ref()
            .filter(|(row, ..)| id.as_str() == row)
            .map(|(_, dialect, pid, c)| (dialect.clone(), *pid, c.clone()))
    })
}

fn check_looks_reachable(dialect: &str, c: &neuron::devcheck::DeviceCheck) -> bool {
    if c.lines
        .iter()
        .any(|l| l.cells.iter().any(|&(_, s)| s == neuron::devcheck::TxState::Answered))
    {
        return true;
    }
    dialect != "razer"
        && !c.notes.is_empty()
        && !c.notes.iter().any(|n| {
            n.contains("not connected")
                || n.contains("couldn't be opened")
                || n.contains("no HID++")
                || n.contains("no VIA")
                || n.contains("no LampArray")
                || n.contains("nothing neuron")
        })
}

fn show_check(st: &State, c: &neuron::devcheck::DeviceCheck) {
    use neuron::devcheck::TxState;
    let lines: Vec<CheckLine> = c
        .lines
        .iter()
        .map(|l| CheckLine {
            label: l.label.as_str().into(),
            in_use: l.in_use,
            cells: ModelRc::new(VecModel::from(
                l.cells
                    .iter()
                    .map(|&(tx, state)| CheckCell {
                        tx: format!("{tx:02X}").into(),
                        state: match state {
                            TxState::Silent => 0,
                            TxState::Answered => 1,
                            TxState::Refused => 2,
                            TxState::Unclear => 3,
                        },
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect();
    st.set_check_lines(ModelRc::new(VecModel::from(lines)));
    let notes: Vec<slint::SharedString> = c.notes.iter().map(|n| n.as_str().into()).collect();
    st.set_check_notes(ModelRc::new(VecModel::from(notes)));
    st.set_check_busy(false);
}

/// Put the read-only device check to one row's device, off the UI thread.
fn start_device_check(app: &AppWindow, id: &str, dialect: &str, pid_hex: &str, name: &str) {
    let st = app.global::<State>();
    let Ok(pid) = u16::from_str_radix(pid_hex, 16) else { return };
    // Two sweeps of one device read each other's traffic as another app's, so a press while this
    // row's sweep runs starts nothing new: the drawer goes back to waiting on that sweep.
    let running = CHECK_ACTIVE.lock().ok().and_then(|a| a.iter().find(|(r, _)| r == id).map(|&(_, s)| s));
    if let Some(running_seq) = running {
        CHECK_SEQ.store(running_seq, std::sync::atomic::Ordering::SeqCst);
        st.set_check_id(id.into());
        st.set_check_busy(true);
        st.set_check_said("".into());
        st.set_check_lines(ModelRc::default());
        st.set_check_notes(ModelRc::default());
        return;
    }
    st.set_check_id(id.into());
    st.set_check_busy(true);
    st.set_check_said("".into());
    st.set_check_lines(ModelRc::default());
    st.set_check_notes(ModelRc::default());
    let seq = CHECK_NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    CHECK_SEQ.store(seq, std::sync::atomic::Ordering::SeqCst);
    if let Ok(mut a) = CHECK_ACTIVE.lock() {
        a.push((id.to_string(), seq));
    }
    let w = app.as_weak();
    let (row, dialect, name) = (id.to_string(), dialect.to_string(), name.to_string());
    let spawned = crate::worker::spawn_detached("neuron-device-check", move || {
        // A panic must still land and release the row, or its check would stay shut for good.
        let c = std::panic::catch_unwind(|| neuron::devcheck::check(&dialect, pid, &row, &name)).unwrap_or_else(|_| {
            let mut c = neuron::devcheck::DeviceCheck::default();
            c.notes.push("the check failed unexpectedly".into());
            c
        });
        if let Ok(mut a) = CHECK_ACTIVE.lock() {
            a.retain(|(r, _)| *r != row);
        }
        let _ = slint::invoke_from_event_loop(move || {
            if CHECK_SEQ.load(std::sync::atomic::Ordering::SeqCst) != seq {
                return;
            }
            let Some(app) = w.upgrade() else { return };
            show_check(&app.global::<State>(), &c);
            let answered = check_looks_reachable(&dialect, &c);
            if let Ok(mut last) = LAST_CHECK.lock() {
                *last = Some((row.clone(), dialect.clone(), pid, c));
            }
            if answered {
                let st = app.global::<State>();
                let is_unrecognized = (0..st.get_devices().row_count())
                    .filter_map(|i| st.get_devices().row_data(i))
                    .any(|r| r.id == row.as_str() && r.codename == "unrecognized");
                if is_unrecognized {
                    with_shared(|sh| sh.borrow_mut().rt.retry_adoption(&dialect, pid));
                    request_device_scan();
                }
            }
        });
    });
    if !spawned {
        if let Ok(mut a) = CHECK_ACTIVE.lock() {
            a.retain(|(r, _)| r != id);
        }
        st.set_check_busy(false);
        st.set_check_said("couldn't start the check".into());
    }
}

fn spawn_background_scan(w: &slint::Weak<AppWindow>) {
    if !crate::runtime::scan_bg_try_start() {
        // Don't drop it — record it, so the in-flight scan re-kicks when it lands.
        RESCAN_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
        return;
    }
    /// Releases the scan slot on drop — whichever exit path runs (worker panic, no result,
    /// dead event loop, dead window, normal application), the slot can never leak shut.
    struct SlotHeld;
    impl Drop for SlotHeld {
        fn drop(&mut self) {
            crate::runtime::scan_bg_finish();
        }
    }
    let slot = SlotHeld;
    let w2 = w.clone();
    // `slot` rides INSIDE the closure, so its Drop already releases the scan slot on a spawn
    // refusal (Builder::spawn drops the un-run closure, guard included) exactly as it does on
    // every in-body exit path below — a genuine fire-and-forget from the primitives' point of
    // view, nothing else to report.
    crate::worker::spawn_detached("neuron-glue-scan", move || {
        // Stamped before the hardware is touched, so anything the device pushes from here on is
        // provably newer than what this scan is about to report.
        let started = std::time::Instant::now();
        let scanned = std::panic::catch_unwind(crate::runtime::scan_hardware);
        let Ok(Some((infos, devs))) = scanned else {
            drop(slot); // no result will ever apply — free the slot for the next tick
            // A device that arrived during this scan still gets its scan.
            if RESCAN_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
                request_device_scan();
            }
            return;
        };
        // Hop back to the UI thread to touch Slint state / AppRuntime — neither is
        // Send, so `with_shared` (the UI-thread-local set up in `install`) replaces
        // moving `sh` into this worker. The slot rides INSIDE the closure: if the event
        // loop is gone (Err) or the window died, the dropped closure releases it.
        let _ = slint::invoke_from_event_loop(move || {
            let slot = slot;
            let Some(app) = w2.upgrade() else { return };
            let w3 = app.as_weak();
            with_shared(move |sh| {
                let (rows, stale) = sh.borrow_mut().rt.finish_background_scan(infos, devs);
                apply_scanned_devices(&app, sh, rows, started);
                // STALE: an adoption finished while this scan was in flight — the rows just
                // applied were resolved against the pre-adoption registry and may omit the
                // new device. The timer can NOT be trusted to correct this (the successful
                // adoption is what clears `adoption_pending()`, stopping the timer), so
                // answer it here with one more guarded scan against the now-fresh registry.
                // Release-then-claim is safe: this closure runs ON the UI thread, the same
                // thread the timer tick runs on — nothing can interleave between the drop
                // and the re-kick's try_start.
                let asked_again = RESCAN_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst);
                if stale || asked_again {
                    drop(slot);
                    spawn_background_scan(&w3);
                }
            });
        });
    });
}

pub fn refresh_devices(app: &AppWindow, sh: &SharedRt) {
    // 1) HID peripherals (registry-matched Razer devices), live-read on THIS thread — the
    // synchronous path for explicit refreshes and callbacks. The ADOPT_WATCH_TIMER's background
    // scan reaches the SAME row-building/selection tail below through `apply_scanned_devices`
    // with worker-computed rows — one tail, two drivers, so the paths can never drift apart.
    let started = std::time::Instant::now();
    let devs = sh.borrow_mut().rt.scan_devices(); // also heals a stale selected_pid
    apply_scanned_devices(app, sh, devs, started);
}

/// The shared row-building + selection-restore tail of a device scan: everything AFTER the rows
/// are known. Driven synchronously by [`refresh_devices`] (which scans on the calling thread) and
/// asynchronously by the `ADOPT_WATCH_TIMER` (whose worker thread computed the rows off-thread and
/// hopped them back — the UI-thread-stall fix; see the timer install). Pure UI-state application:
/// no enumeration, no device opens.
fn apply_scanned_devices(
    app: &AppWindow,
    sh: &SharedRt,
    devs: Vec<crate::runtime::DeviceState>,
    scan_started: std::time::Instant,
) {
    // keep the selection on the SAME control PLANE across a rescan, by (id, dialect): the unit id
    // (path instance / audio endpoint id) AND the plane's family. On a future multi-family unit the
    // id alone would ambiguously match either of the unit's two channel rows; the dialect pins the
    // exact plane. Today one plane per unit, so the dialect never changes the match — identical
    // restore behaviour. An audio row carries an empty dialect, which round-trips fine.
    let prev = {
        let st = app.global::<State>();
        use slint::Model;
        let i = st.get_selected_device();
        (i >= 0)
            .then(|| st.get_devices().row_data(i as usize))
            .flatten()
            .map(|r| (r.id.to_string(), r.dialect.to_string()))
            .unwrap_or_default()
    };
    let (prev_id, prev_dialect) = (prev.0, prev.1);
    {
        let mut cache = visual_spatial_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.clear();
        for d in &devs {
            if let Some(sp) = &d.spatial_3d {
                cache.insert(d.instance.clone(), sp.clone());
            }
        }
    }
    let mut rows: Vec<DeviceRow> = devs
        .iter()
        .map(|d| DeviceRow {
            name: d.name.clone().into(),
            codename: d.codename.clone().into(),
            pid: format!("{:04x}", d.pid).into(),
            mode: d.mode.clone().into(),
            connected: d.connected,
            firmware: d.firmware.clone().into(),
            // A push that landed WHILE this scan was in flight describes a newer device than the
            // scan read, so it wins. Without this the scan silently reverts it and nothing corrects
            // the view until the next change — the same stale readout this push path exists to fix,
            // reintroduced by the path that was supposed to be authoritative.
            dpi: match neuron::confirm::dpi_since_unit(d.pid, &d.instance, scan_started) {
                Some(v) => format!("{v}").into(),
                None => d.dpi.clone().into(),
            },
            polling: d.polling.clone().into(),
            brightness: d.brightness.clone().into(),
            battery: d.battery.clone().into(),
            battery_frac: d.battery_frac.unwrap_or(-1.0),
            charging: d.charging,
            storage: d.storage.clone().into(),
            icon: d.icon.into(),
            kind: d.icon.into(), // mouse/keyboard/device — the panel gate
            // the selection key is the PHYSICAL UNIT (path instance), so two identical devices
            // are two distinct, individually-selectable rows; the pid rides in `pid` above.
            id: d.instance.clone().into(),
            // the control PLANE's family — the third leg of the (pid, unit, dialect) selection
            // identity; today one plane per unit, so every real row carries its single family here.
            dialect: d.dialect.clone().into(),
            detail: "".into(),
            cap_dpi: d.cap_dpi,
            cap_poll: d.cap_poll,
            cap_light: d.cap_light,
            cap_bright: d.cap_bright,
            cap_bright_set: d.cap_bright_set,
            cap_scroll: d.cap_scroll,
            cap_store: d.cap_store,
            cap_idle: d.cap_idle,
            cap_plate: d.cap_plate,
            cap_game_mode: d.cap_game_mode,
            native_only: d.native_only,
            cap_fan: d.cap_fan,
            // SIDE PLATE (push-only, no getter): seed the row from THIS device's last pushed plate
            // (per-pid). A device-pushed swap patches it in place after this, via
            // `post_observation`. Non-plated devices show nothing.
            plate: if d.cap_plate {
                neuron::confirm::last_plate(d.pid).unwrap_or_default().into()
            } else {
                "".into()
            },
            adopting: d.adopting,
            learned: d.learned,
            lighting_trust: d.lighting_trust,
            light_refused: light_refused(&d.instance),
            lights_silent: d.lights_silent,
            lit_by_lamparray: d.lit_by_lamparray,
            led_rows: i32::from(d.led_rows),
            led_cols: i32::from(d.led_cols),
        })
        .collect();
    // 2) EMERGENT audio endpoints and connected controllers appended — generic over any hardware.
    rows.extend(audio_rows());
    rows.extend(pad_rows());
    let st = app.global::<State>();
    use slint::Model;
    st.set_devices(ModelRc::new(VecModel::from(rows)));
    // The UNCLAIMED footnote: our vendor's pipes that no dialect can frame (the audio sidecars),
    // rendered as ONE dim line under the deck rather than a row apiece — a row per pipe double-listed
    // hardware whose functional face (the Core-Audio mic/output rows) already sits in the list above
    // (DIALECT-RND's revised failed-adoption ruling, live complaint 2026-07-07). Product name, or
    // `pid XXXX` when the string is empty; `(NB)` is the pipe's feature_len (the recon-size hint).
    // "" when the ledger is empty; the view elides so it never wraps.
    let unclaimed_note = {
        let ledger = &sh.borrow().rt.unclaimed;
        if ledger.is_empty() {
            String::new()
        } else {
            // Plain words for an inventory fact: these are pipes neuron SEES but doesn't SPEAK.
            // The old string led with protocol jargon ("no shared protocol") and a per-pipe
            // feature-length suffix ("(0B)") that read as "this device is transferring zero
            // bytes" — the scariest-looking line on the page, for the least alarming fact.
            let names: Vec<String> = ledger
                .iter()
                .map(|u| {
                    if u.product.trim().is_empty() {
                        format!("pid {:04x}", u.pid)
                    } else {
                        u.product.trim().to_string()
                    }
                })
                .collect();
            let noun = if ledger.len() == 1 { "pipe" } else { "pipes" };
            format!(
                "{} more {noun} neuron sees but doesn't speak yet: {}",
                ledger.len(),
                names.join(" · ")
            )
        }
    };
    st.set_unclaimed_note(unclaimed_note.into());
    refresh_host_paint_devices(app);
    // MECHANICAL ADVANTAGES: seed Snap Tap support from the live keyboard list (honest gate).
    refresh_snap_tap(app, sh);
    // 3) restore selection by id, and seed its per-kind panel. A previously-selected id that still
    // has a row is restored as-is — adopting or not — so a learning row the USER chose stays chosen
    // (the carry-over to the real row is the whole point). Only the DEFAULT (nothing was selected,
    // or the prior id vanished) skips learning rows: it picks the first NON-adopting row, mirroring
    // the runtime's own auto-pick rule (scan_devices' `find(|d| !d.adopting)`) so the two selection
    // layers can't disagree. If EVERY row is adopting (fresh setup, single unknown mid-probe), -1 →
    // no auto-pick at all (select_device_at clears), matching runtime leaving selected_unit empty.
    let n = st.get_devices().row_count() as i32;
    let default_idx = (0..n)
        .find(|&i| {
            st.get_devices()
                .row_data(i as usize)
                .is_some_and(|r| !r.adopting)
        })
        .unwrap_or(-1);
    let idx = if prev_id.is_empty() {
        default_idx
    } else {
        (0..n)
            .find(|&i| {
                st.get_devices().row_data(i as usize).is_some_and(|r| {
                    // Match the whole PLANE identity (id + dialect), not just the unit id: the two
                    // together are what a multi-family unit needs to restore the exact channel row.
                    r.id == prev_id && r.dialect == prev_dialect
                })
            })
            .unwrap_or(default_idx)
    };
    select_device_at(app, sh, idx);
}

/// What every GUI rule editor says when the user acts on a PROVENANCE row. One constant because
/// three verbs (edit / remove / reorder) across two tiers all have to describe the same state — they
/// had drifted into three different sentences, two of which named only bindings.toml and cast.toml
/// when the read-only tier is actually folded from four-plus sources.
const PROVENANCE_ROW_NOTE: &str =
    "loaded from disk config, not gui.rules.toml — this panel can't touch it, edit the source file";

/// Map a VISIBLE rule-row index to that row's index among the GUI-authored rules of its tier, or
/// `None` when the row is read-only provenance that no GUI editor may touch.
///
/// Both tiers are assembled identically in [`refresh_rules`]: engine/TOML-sourced provenance rows
/// LEAD, and the GUI-authored (`gui.rules.toml`) rows are the removable TAIL. Every editor verb
/// addresses the authored tail by ITS OWN index ([`bind_target`] then splits it between the active
/// profile's binds and every profile's), so the leading provenance count must be subtracted before
/// handing an index across that boundary.
///
/// The HYPER tier used to skip this step entirely, on a comment asserting that `AppRuntime::rules()`
/// "contributes no hyper rows ... empty by construction". That invariant was never true:
/// `rules()` partitions the WHOLE spine on `layer.is_some()`, and `spine_rules()` folds in
/// bindings.toml, cast.toml, apps.toml and every live sidecar the bind page doesn't author
/// — any of which may hand-author a hypershift-layered rule (hand-editable TOML is
/// the app's stated config model, so this is a supported thing to do, not a hypothetical). With a
/// single such rule present, the raw row index was off by the number of leading provenance rows, so
/// the hyper verbs silently addressed the WRONG binding: edit opened another rule, reorder moved
/// another rule, and remove DELETED another rule. Routing every verb through one mapping is what
/// stops the two tiers drifting apart again.
fn gui_row_index(st: &State, row: i32, hyper: bool) -> Option<usize> {
    use slint::Model;
    let (total, editable) = if hyper {
        (
            st.get_hypershift_rules().row_count() as i32,
            st.get_editable_hyper_count(),
        )
    } else {
        (st.get_rules().row_count() as i32, st.get_editable_count())
    };
    gui_row_index_of(total, editable, row)
}

/// The mapping itself, over plain numbers.
///
/// Split out from [`gui_row_index`] so the contract can be tested WITHOUT standing up an
/// `AppWindow`. That is not a stylistic preference: Slint expects window/component work on one UI
/// thread, so a test that builds a window from a second test module races the ones in `apptest`,
/// and an earlier version of this test did exactly that — turning
/// `hidwatch::wake_burst_is_primed_silently_never_carded` into an intermittent failure that passed
/// alone, passed under `--test-threads=1`, and failed only in the parallel suite. Pure input, pure
/// output, no global state, no window.
fn gui_row_index_of(total: i32, editable: i32, row: i32) -> Option<usize> {
    // Refuse anything we cannot honestly map, rather than returning a confident-looking index.
    // Today's callers can't produce these (the row comes from a `for` over the very model we're
    // measuring, and `refresh_rules` publishes the model and its editable count in one synchronous
    // pass, so a callback can't observe them half-updated) — and the downstream verbs are defensive
    // anyway (`gui_rule_in_tier` -> None, `remove_gui_rule_in_tier` -> Err). But this function's
    // whole job is translating between two index spaces, and a translator that answers `Some` for
    // an input it cannot actually translate is how the hyper-tier bug above stayed invisible for so
    // long. An out-of-range or inconsistent input is a NO, not an arithmetic accident.
    if !(0..=total).contains(&editable) || !(0..total).contains(&row) {
        return None;
    }
    let first_editable = total - editable;
    (row >= first_editable).then(|| (row - first_editable) as usize)
}

/// The store and tier index behind an editable row: [`refresh_rules`] lists the active profile's
/// binds first, then every profile's.
fn bind_target(tail: usize, hyper: bool) -> (crate::editor::BindStore, usize) {
    match crate::editor::BindStore::active_profile() {
        Some(p) => {
            let n = crate::editor::tier_len_in(&p, hyper);
            if tail < n { (p, tail) } else { (crate::editor::BindStore::Every, tail - n) }
        }
        None => (crate::editor::BindStore::Every, tail),
    }
}

/// Re-read the glyph vault and the cast config after a core edit wrote them.
fn reload_glyphs(sh: &SharedRt) {
    let mut s = sh.borrow_mut();
    s.rt.vault = neuron::gesture::Vault::load();
    s.rt.cast = neuron::cast::CastConfig::load();
}

/// A device's badge as the view shows it; a device-any control (`None`) is the empty badge.
fn badge_view(pid: Option<neuron::registry::CanonicalPid>) -> BadgeView {
    let Some(pid) = pid else { return BadgeView::default() };
    let b = neuron::badge::of(pid);
    BadgeView {
        pid: pid.to_string().into(),
        emblem: b.emblem.key().into(),
        name: b.name.into(),
        own: b.own_name.into(),
        custom_emblem: b.custom_emblem,
        custom_name: b.custom_name,
    }
}

/// A control as the view names it: its own name (a pointer's buttons by their mouse names), its
/// device's emblem key and its device's badge name; emblem and name are "" for a device-any control.
/// The one place the view turns a control into words.
pub(crate) fn control_badge(c: neuron::controls::ControlRef) -> (String, &'static str, String) {
    match c.pid {
        Some(p) => {
            let b = neuron::badge::of(p);
            (c.name_as(b.emblem == neuron::badge::Emblem::Mouse), b.emblem.key(), b.name)
        }
        None => (c.name(), "", String::new()),
    }
}

/// [`control_badge`] as one line: "Pad south · couch pad".
pub(crate) fn control_text(c: neuron::controls::ControlRef) -> String {
    match control_badge(c) {
        (control, _, device) if device.is_empty() => control,
        (control, _, device) => format!("{control} \u{00b7} {device}"),
    }
}

/// A trigger as the view names it: a control by its badge, anything else by its own description.
pub(crate) fn trigger_text(t: &neuron::engine::Trigger) -> String {
    match t {
        neuron::engine::Trigger::Input { page, usage, pid } => control_text(neuron::controls::ControlRef { page: *page, usage: *usage, pid: *pid }),
        other => other.describe(),
    }
}

/// A rule row's trigger jack: the control's own name and its device's emblem and name. Emblem ""
/// for a trigger that isn't device-scoped, which the row draws as its `describe()` text.
fn rule_badge(t: &neuron::engine::Trigger) -> (String, String, String) {
    match t {
        neuron::engine::Trigger::Input { page, usage, pid: pid @ Some(_) } => {
            let (control, emblem, device) = control_badge(neuron::controls::ControlRef { page: *page, usage: *usage, pid: *pid });
            (control, emblem.to_string(), device)
        }
        _ => Default::default(),
    }
}

/// The cast trigger's well: its name (with its device's) and its device's emblem.
fn sync_cast_trigger(st: &State, ctl: neuron::controls::ControlRef) {
    let (_, emblem, _) = control_badge(ctl);
    st.set_cast_trigger_label(control_text(ctl).into());
    st.set_cast_trigger_emblem(emblem.into());
}

/// The pid (hex) a trigger is scoped to; "" when device-any.
fn trigger_pid(t: &neuron::engine::Trigger) -> String {
    match t {
        neuron::engine::Trigger::Input { pid: Some(p), .. } => p.to_string(),
        _ => String::new(),
    }
}

/// Redraw every surface that names a device by its badge. Rule rows are updated in place, so an
/// editor open inside the list (and a badge drawer in it) keeps its state.
pub fn refresh_badges(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    for model in [st.get_rules(), st.get_hypershift_rules()] {
        for i in 0..model.row_count() {
            let Some(mut row) = model.row_data(i) else { continue };
            let Ok(raw) = u16::from_str_radix(row.pid.as_str(), 16) else { continue };
            let b = neuron::badge::of(neuron::registry::CanonicalPid::of(raw));
            if row.emblem.as_str() != b.emblem.key() || row.device.as_str() != b.name {
                row.emblem = b.emblem.key().into();
                row.device = b.name.into();
                model.set_row_data(i, row);
            }
        }
    }
    let hold = crate::editor::load_gui_rules()
        .into_iter()
        .find(|r| r.layer.as_deref() == Some("hypershift") && r.action == neuron::action::Action::Noop);
    if let Some(r) = hold {
        st.set_hypershift_hold_label(trigger_text(&r.trigger).into());
    }
    let pid = CAPTURED_CONTROL.with(|cell| cell.borrow().and_then(|c| c.pid));
    st.set_bind_trigger_badge(badge_view(pid));
    sync_cast_trigger(&st, sh.borrow().rt.cast.trigger);
}

fn update_rule_model(existing: ModelRc<RuleRow>, rows: Vec<RuleRow>) -> ModelRc<RuleRow> {
    if let Some(model) = existing.as_any().downcast_ref::<VecModel<RuleRow>>() {
        while model.row_count() > rows.len() { model.remove(model.row_count() - 1); }
        for (i, row) in rows.into_iter().enumerate() {
            if i == model.row_count() { model.push(row); }
            else if model.row_data(i) != Some(row.clone()) { model.set_row_data(i, row); }
        }
        return existing;
    }
    ModelRc::new(VecModel::from(rows))
}

pub fn refresh_rules(app: &AppWindow, sh: &SharedRt) {
    let (base_views, hyper_views) = sh.borrow().rt.rules();
    // toml/cast-sourced rows are read-only provenance; GUI-authored rows (gui.rules.toml) are the
    // removable tail. HyperShift-layered authored rules land in the hyper list (all removable).
    let view_row = |r: crate::runtime::RuleView| {
        let (control, emblem, device) = rule_badge(&r.source);
        RuleRow {
            trigger: r.trigger.into(),
            control: control.into(),
            emblem: emblem.into(),
            device: device.into(),
            pid: trigger_pid(&r.source).into(),
            action: r.action.into(),
            layer: r.layer.into(),
            kind: r.kind.into(),
            removable: false,
            every: false,
            fair_play: r.fair_play,
        }
    };
    let mut base: Vec<RuleRow> = base_views.into_iter().map(view_row).collect();
    let mut hyper: Vec<RuleRow> = hyper_views.into_iter().map(view_row).collect();
    let mut editable_base = 0i32;
    let mut editable_hyper = 0i32;
    // the HOLD KEY — a Noop activator on the hypershift layer — is surfaced on its own (REACHED BY),
    // never as a shifted "binding"; pull it out so the list shows only real shifted actions.
    let mut hold_label: Option<String> = None;
    // The editable tail: the active profile's binds, then every profile's (marked as such only while
    // a profile is active). `bind_target` maps a tail index back the same way.
    let profile = crate::editor::BindStore::active_profile();
    let mut authored: Vec<(neuron::engine::Rule, bool)> = Vec::new();
    if let Some(p) = &profile {
        authored.extend(crate::editor::load_rules_in(p).into_iter().map(|r| (r, false)));
    }
    authored.extend(crate::editor::load_gui_rules().into_iter().map(|r| (r, profile.is_some())));
    for (r, every) in &authored {
        if r.layer.as_deref() == Some("hypershift") && r.action == neuron::action::Action::Noop {
            if *every || profile.is_none() {
                hold_label = Some(trigger_text(&r.trigger));
            }
            continue;
        }
        let (control, emblem, device) = rule_badge(&r.trigger);
        let row = RuleRow {
            trigger: r.trigger.describe().into(),
            control: control.into(),
            emblem: emblem.into(),
            device: device.into(),
            pid: trigger_pid(&r.trigger).into(),
            action: if r.pass_through {
                format!("{} · passes through", r.action.describe())
            } else {
                r.action.describe()
            }
            .into(),
            layer: if r.layer.is_some() {
                "hypershift"
            } else {
                "base"
            }
            .into(),
            kind: trigger_kind_str(&r.trigger).into(),
            removable: true,
            every: *every,
            fair_play: r.trigger.is_game_event() && r.action.is_feedback(),
        };
        if r.layer.is_some() {
            hyper.push(row);
            editable_hyper += 1;
        } else {
            base.push(row);
            editable_base += 1;
        }
    }
    let st = app.global::<State>();
    st.set_rules(update_rule_model(st.get_rules(), base));
    st.set_hypershift_rules(update_rule_model(st.get_hypershift_rules(), hyper));
    st.set_editable_count(editable_base);
    st.set_editable_hyper_count(editable_hyper);
    st.set_hypershift_hold_ready(hold_label.is_some());
    st.set_hypershift_hold_label(hold_label.unwrap_or_else(|| "—".to_string()).into());
    crate::binding_list::refresh(app, false);
    crate::binding_list::refresh(app, true);
}

/// A pocket's emergent sigil as a Slint `Path` commands string, in normalized [-1,1] space (the
/// panel draws it under a matching viewbox). Empty for an empty pocket.
fn sigil_commands(path: &[(f32, f32)]) -> String {
    if path.len() < 2 {
        return String::new();
    }
    let mut s = String::with_capacity(path.len() * 16);
    for (i, &(x, y)) in path.iter().enumerate() {
        s.push_str(if i == 0 { "M " } else { " L " });
        use std::fmt::Write as _;
        let _ = write!(s, "{x:.4} {y:.4}");
    }
    s.push_str(" Z");
    s
}

/// Rebuild the POCKETS strip from neuron-core: each portable clipboard with its emergent
/// content-sigil (drawn from the payload's bytes) + the legible summary + kind/durable flags.
/// Fill the pocket inspector with what pocket `name` holds now.
fn show_pocket(state: &State, name: &str) {
    let info = neuron::pocket::inspect_slot(name);
    let kind = match info.kind {
        neuron::pocket::PocketKind::Text => "text",
        neuron::pocket::PocketKind::Files => "files",
        neuron::pocket::PocketKind::Image => "image",
        neuron::pocket::PocketKind::Other => "other",
        neuron::pocket::PocketKind::Empty => "empty",
    };
    let formats = format!(
        "{} format{} \u{00b7} {}",
        info.format_count,
        if info.format_count == 1 { "" } else { "s" },
        if info.durable { "durable" } else { "ephemeral" }
    );
    state.set_pocket_inspect_name(name.into());
    state.set_pocket_inspect_kind(kind.into());
    state.set_pocket_inspect_summary(info.summary.into());
    state.set_pocket_inspect_formats(formats.into());
    state.set_pocket_inspect_body(info.body.into());
}

pub fn refresh_pockets(app: &AppWindow) {
    use neuron::pocket::PocketKind;
    let views = neuron::pocket::views();
    // an open inspector follows its pocket: new contents show, a pocket that went away closes it
    let state = app.global::<State>();
    if state.get_pocket_inspect_open() {
        let name = state.get_pocket_inspect_name();
        if views.iter().any(|(slot, ..)| slot.as_str() == name.as_str()) {
            show_pocket(&state, &name);
        } else {
            state.set_pocket_inspect_open(false);
        }
    }
    let cards: Vec<PocketCard> = views
        .into_iter()
        .map(|(slot, durable, v)| {
            let filled = !v.is_empty();
            let sigil = if filled {
                sigil_commands(&neuron::pocket::sigil_of(&slot, 220).path)
            } else {
                String::new()
            };
            let kind = match v.kind {
                PocketKind::Text => "text",
                PocketKind::Files => "files",
                PocketKind::Image => "image",
                PocketKind::Other => "other",
                PocketKind::Empty => "empty",
            };
            PocketCard {
                name: slot.into(),
                summary: v.summary.into(),
                kind: kind.into(),
                sigil: sigil.into(),
                durable,
                filled,
            }
        })
        .collect();
    app.global::<State>()
        .set_pockets(ModelRc::new(VecModel::from(cards)));
}

/// Rebuild the pockets strip only when a pocket actually changed (a move bumps the core's
/// generation counter), so a big image payload is never re-hashed for a sigil every frame.
pub fn refresh_pockets_if_changed(app: &AppWindow) {
    thread_local! { static LAST: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) }; }
    let g = neuron::pocket::generation();
    let changed = LAST.with(|l| {
        if l.get() == g {
            false
        } else {
            l.set(g);
            true
        }
    });
    if changed {
        refresh_pockets(app);
    }
}

/// Map a Trigger to its short kind tag (for the rule list's left mark). Mirrors `runtime::trigger_kind`.
fn trigger_kind_str(t: &neuron::engine::Trigger) -> &'static str {
    use neuron::engine::Trigger;
    match t {
        Trigger::Input { .. } => "input",
        Trigger::Gesture { .. } => "gesture",
        Trigger::RadialSector { .. } => "radial",
        Trigger::AppFocus { .. } => "app",
        Trigger::MicTap => "mic",
        Trigger::Hold { .. } => "hold",
        Trigger::Cast { .. } => "cast",
        Trigger::GameLight { .. } => "game",
    }
}

/// How many rules the profile's paired `<name>.rules.toml` carries (0 when it has none). Cheap
/// enough for a list refresh: a sidecar is a handful of lines and the sheet has a handful of rows.
fn profile_bind_count(name: &str) -> i32 {
    let path = neuron::profile::Profile::rules_path(name);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| toml::from_str::<neuron::engine::RuleDoc>(&s).ok())
        .map_or(0, |d| d.rules.len() as i32)
}

pub fn refresh_profiles(app: &AppWindow, sh: &SharedRt) {
    let s = sh.borrow();
    let active = s.rt.active_profile.clone();
    let mut rows: Vec<ProfileRow> =
        s.rt.profiles
            .iter()
            .map(|p| {
                // the card's readout strip: real captured values, not one prose summary string.
                let dpi = if p.dpi_stages.is_empty() {
                    p.dpi.map(|d| d.to_string()).unwrap_or_default()
                } else {
                    p.dpi_stages
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join("/")
                };
                ProfileRow {
                    name: p.name.clone().into(),
                    summary: p.summary().into(),
                    dpi: dpi.into(),
                    polling: p
                        .polling_hz
                        .map(|h| format!("{h} Hz"))
                        .unwrap_or_default()
                        .into(),
                    brightness: p
                        .brightness
                        .map(|b| format!("{b}%"))
                        .unwrap_or_default()
                        .into(),
                    // the lighting badge is the ONE lighting label (Profile::lighting_label): "custom"
                    // for a painted/imported frame, the preset name ("wave") for a lone procedural
                    // layer, "N fx" for a taller stack — identical to summary()/the LIVE row.
                    lighting: p.lighting_label().into(),
                    idle: p
                        .idle_secs
                        .map(|s| format!("{s}s"))
                        .unwrap_or_default()
                        .into(),
                    in_game: p
                        .in_game_polling
                        .map(|(wired, dongle)| format!("{wired}/{dongle}Hz"))
                        .unwrap_or_default()
                        .into(),
                    gaming: p.has_gaming(),
                    active: p.name == active,
                    binds: profile_bind_count(&p.name),
                    broken: false,
                    why: SharedString::new(),
                }
            })
            .collect();
    // unreadable profiles get a row of their own rather than silently missing from the list.
    rows.extend(s.rt.broken_profiles.iter().map(|(name, why)| ProfileRow {
        name: name.clone().into(),
        summary: SharedString::new(),
        dpi: SharedString::new(),
        polling: SharedString::new(),
        brightness: SharedString::new(),
        lighting: SharedString::new(),
        idle: SharedString::new(),
        in_game: SharedString::new(),
        gaming: false,
        active: false,
        binds: 0,
        broken: true,
        why: why.clone().into(),
    }));
    let names: Vec<SharedString> =
        s.rt.profiles
            .iter()
            .map(|p| p.name.clone().into())
            .collect();
    // the fallback picker's options: "stay put" first, then `names` — same order, one build site,
    // so the selected index and the list it indexes into are derived together and can't drift.
    let mut fallback: Vec<SharedString> = vec!["stay put".into()];
    fallback.extend(names.iter().cloned());
    let default_name = s.rt.app_rules.default.clone().unwrap_or_default();
    let fallback_idx = fallback
        .iter()
        .skip(1)
        .position(|n| n.as_str() == default_name)
        .map_or(0, |i| i as i32 + 1);
    let st = app.global::<State>();
    st.set_default_profile(default_name.into());
    st.set_fallback_options(ModelRc::new(VecModel::from(fallback)));
    st.set_fallback_index(fallback_idx);
    st.set_profiles(ModelRc::new(VecModel::from(rows)));
    st.set_profile_names(ModelRc::new(VecModel::from(names)));
    refresh_active_apply(&st);
    drop(s);
    // seed the low-friction save name (a device page write already told us what we're tuning —
    // never make the user re-type it) from the focused app, else a value descriptor.
    let focused = st.get_focused_app().to_string();
    refresh_profile_suggestion(app, &focused);
}

/// The bare app name for a save-name suggestion: the focused executable's filename, minus ".exe"
/// and ONLY the Unreal packaging suffix ("…-Win64-Shipping" → peel the config tag then the platform
/// tag as EXACT suffixes). NEVER a general hyphen/underscore cut — real names carry those
/// ("Counter-Strike", "`Apex_Legends`" must survive whole, or zero-typing capture mis-names them).
fn app_stem(focused: &str) -> &str {
    let base = focused
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(focused)
        .trim_end_matches(".exe")
        .trim_end_matches(".EXE");
    let base = ["-Shipping", "-Development", "-Test", "-DebugGame"]
        .iter()
        .find_map(|&s| base.strip_suffix(s))
        .unwrap_or(base);
    let base = ["-Win64", "-Win32", "-WinGDK", "-WinArm64", "-Linux", "-Mac"]
        .iter()
        .find_map(|&s| base.strip_suffix(s))
        .unwrap_or(base);
    base.trim()
}

/// Compute a non-colliding suggested profile name so "capture" needs zero typing: prefer the
/// focused app's bare name, else a value descriptor (dpi·effect), else "profile N". Never collides
/// with an existing profile (so the capture button stays "capture", never a surprise "overwrite").
pub fn refresh_profile_suggestion(app: &AppWindow, focused: &str) {
    let st = app.global::<State>();
    let existing: Vec<String> =
        with_shared_ret(|sh| sh.borrow().rt.profiles.iter().map(|p| p.name.clone()).collect())
            .unwrap_or_default();
    // de-collide on the on-disk KEY (sanitized + case-folded), the same key the overwrite check and
    // `Profile::path` use — so a "free" suggestion can't map to an existing profile's file.
    let taken = |n: &str| {
        let key = neuron::profile::Profile::file_key(n);
        existing
            .iter()
            .any(|e| neuron::profile::Profile::file_key(e) == key)
    };

    // 1. the focused app's bare name (see `app_stem`: filename minus ".exe" + the Unreal packaging
    //    suffix only — never a general hyphen/underscore cut that would maim a real name).
    let base = app_stem(focused);
    let mut seed = if !base.is_empty() && base != "—" {
        base.to_string()
    } else {
        // 2. a value descriptor from what's live right now.
        let dpi = st.get_dpi() as i32;
        let eff = st.get_light_effect().to_string();
        if eff.is_empty() {
            format!("{dpi} dpi")
        } else {
            format!("{dpi} {eff}")
        }
    };
    // 3. de-collide: "valorant", "valorant 2", ...
    if taken(&seed) {
        let root = seed.clone();
        let mut n = 2;
        while taken(&format!("{root} {n}")) {
            n += 1;
        }
        seed = format!("{root} {n}");
    }
    st.set_profile_name_suggested(seed.into());
}

pub fn refresh_app_rules(app: &AppWindow, sh: &SharedRt) {
    let s = sh.borrow();
    let saved: Vec<String> = s.rt.profiles.iter().map(|p| p.name.clone()).collect();
    let dangling = s.rt.app_rules.dangling(&saved);
    let rows: Vec<AppRuleRow> =
        s.rt.app_rules
            .rules
            .iter()
            .enumerate()
            .map(|(i, r)| AppRuleRow {
                app: r.app.clone().into(),
                profile: r.profile.clone().into(),
                dangling: dangling.contains(&i),
            })
            .collect();
    drop(s);
    app.global::<State>()
        .set_app_rules(ModelRc::new(VecModel::from(rows)));
    // the winning-rule lamp may have moved with the rule set.
    let focused = app.global::<State>().get_focused_app().to_string();
    note_focused_app(app, &focused);
}

/// Render the symbol label for a "N taps then hold" rhythm: ● per tap, ▬ for the closing hold.
fn rhythm_symbols(taps: u8) -> String {
    let mut out: Vec<&str> = vec!["●"; taps as usize];
    out.push("▬");
    out.join(" ")
}

/// Push the cast RHYTHM MAP rows into State: the bound rhythms from `cast.rhythm_actions` (taps>0)
/// PLUS the standard unbound rows (tap-hold / tap-tap-hold) so they're always there to bind. The
/// weave's own plain hold (taps=0) is NOT a row — it owns the dedicated rhythm recorder above.
pub fn refresh_rhythms(app: &AppWindow, sh: &SharedRt) {
    let s = sh.borrow();
    // bound rhythms first (in tap order), then any of the standard slots (1, 2) not already bound.
    let mut taps_seen: Vec<u8> = s
        .rt
        .cast
        .rhythm_actions
        .iter()
        .filter(|rb| rb.taps > 0 && rb.action != neuron::action::Action::Noop)
        .map(|rb| rb.taps)
        .collect();
    taps_seen.sort_unstable();
    taps_seen.dedup();
    let mut order = taps_seen.clone();
    for std_taps in [1u8, 2u8] {
        if !order.contains(&std_taps) {
            order.push(std_taps);
        }
    }
    let rows: Vec<RhythmBindRow> = order
        .iter()
        .map(|&taps| {
            let action = s
                .rt
                .cast
                .rhythm_actions
                .iter()
                .find(|rb| rb.taps == taps && rb.action != neuron::action::Action::Noop)
                .map(|rb| rb.action.describe());
            RhythmBindRow {
                taps: i32::from(taps),
                label: rhythm_symbols(taps).into(),
                desc: action.clone().unwrap_or_default().into(),
                bound: action.is_some(),
            }
        })
        .collect();
    app.global::<State>()
        .set_rhythm_binds(ModelRc::new(VecModel::from(rows)));
}

pub fn refresh_gestures(app: &AppWindow, sh: &SharedRt) {
    let s = sh.borrow();
    let chips: Vec<GlyphChip> =
        s.rt.vault
            .templates
            .iter()
            .map(|t| {
                let action = s.rt.cast.gestures.get(&t.name).map(neuron::action::Action::describe);
                GlyphChip {
                    name: t.name.clone().into(),
                    action: action.clone().unwrap_or_default().into(),
                    bound: action.is_some(),
                }
            })
            .collect();
    app.global::<State>()
        .set_glyphs(ModelRc::new(VecModel::from(chips)));
}

pub fn refresh_radial(app: &AppWindow, sh: &SharedRt) {
    let s = sh.borrow();
    let n = s.rt.cast.sectors.max(1);
    let st = app.global::<State>();
    st.set_pad_feel((s.rt.cast.haptics * 100.0).round() as i32);
    neuron::knob::set_intensity(s.rt.cast.haptics);
    // the editor authors EITHER the base radial or the HyperShift one — the flag retargets the view.
    let hyper = st.get_radial_edit_hyper();
    let set = if hyper {
        &s.rt.cast.hyper_radial
    } else {
        &s.rt.cast.radial
    };
    let rows: Vec<RadialSector> = (0..n)
        .map(|i| {
            let label = neuron::radial::compass(i, n);
            let action = set
                .get(i).map_or_else(|| "—".into(), neuron::action::Action::describe);
            RadialSector {
                label: label.into(),
                action: action.into(),
            }
        })
        .collect();
    st.set_radial_sectors(n as i32);
    // the wedge cap is DERIVED (arc at the commit radius vs hand jitter), never hand-decreed.
    st.set_radial_max(neuron::radial::max_sectors(s.rt.cast.deadzone) as i32);
    st.set_weave_assist(s.rt.cast.assist as f32);
    st.set_hyper_radial_on(s.rt.cast.hyper_radial_on);
    st.set_radial_items(ModelRc::new(VecModel::from(rows)));
    // a stale preview/edit index past the new count self-heals.
    if st.get_radial_preview_sector() >= n as i32 {
        st.set_radial_preview_sector(-1);
    }
    if st.get_editing_sector() >= n as i32 {
        st.set_editing_sector(-1);
    }
}

pub fn refresh_effects(app: &AppWindow, sh: &SharedRt) {
    let effs = sh.borrow().rt.effects();
    let rows: Vec<EffectRow> = effs
        .iter()
        .enumerate()
        .map(|(i, (name, native, uses_color))| EffectRow {
            idx: i as i32,
            name: name.clone().into(),
            native: *native,
            uses_color: *uses_color,
        })
        .collect();
    let fw: Vec<EffectRow> = rows.iter().filter(|e| e.native).cloned().collect();
    let sw: Vec<EffectRow> = rows.iter().filter(|e| !e.native).cloned().collect();
    let st = app.global::<State>();
    st.set_effects(ModelRc::new(VecModel::from(rows)));
    st.set_effects_fw(ModelRc::new(VecModel::from(fw)));
    st.set_effects_sw(ModelRc::new(VecModel::from(sw)));
}

// ── LIGHTING PERSISTENCE — survive a relaunch ──────────────────────────────────────────────────
// The applied effect/layer stack (or data mode) + the chosen stream fps are persisted PER-DEVICE in
// app.toml (see `prefs::DeviceLight`, keyed by pid) so a board RESUMES its effect on launch instead of
// sitting frozen on the device's last held frame. Saves are cheap + only on user changes (debounced so
// a slider drag doesn't thrash the disk) — NEVER from the animate loop. Restore re-applies through the
// SAME stream path the apply button uses, so the device actually resumes (not just the on-screen page).

/// Gate: the persisted lighting state has been restored (or confirmed absent) for the selected device.
/// Until this flips true at the end of [`restore_lighting`], [`save_lighting`] is a no-op — so the
/// install sequence (which runs the layer projection before restore) can never clobber a saved state
/// with the empty startup stack.
static HOST_SWITCH_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LIGHTING_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    /// Light poll (UI-thread) that re-renders the device list WHILE a background auto-adoption is
    /// learning a new device — so the transient "learning…" row resolves on its own — AND drives
    /// the SYNTH_RETRY re-probe cadence: a failed first probe (deep-asleep wireless mouse) leaves a
    /// due-retry marker that this tick picks up via `adoption_pending`, so the device adopts within
    /// ~a minute of waking with no user action. Idles as a per-second in-memory flag check when
    /// nothing is being adopted and no retry is due.
    static ADOPT_WATCH_TIMER: slint::Timer = slint::Timer::default();
    /// Redraws device badges when one changes (see `neuron::badge::generation`).
    static BADGE_TIMER: slint::Timer = slint::Timer::default();
    /// Debounce timer for the lighting-state disk write (UI-thread). Restarted on each change so a
    /// rapid gesture (dragging the speed slider) coalesces into ONE app.toml write ~400ms after the
    /// last edit, instead of one write per emitted value.
    static LIGHT_SAVE_TIMER: slint::Timer = slint::Timer::default();
    /// Latest pending snapshot per device; switching devices cannot discard another board's edit.
    /// Held ALONGSIDE the timer so the write can be FLUSHED early — on a structural edit or app exit —
    /// instead of being lost if the app quits before the 400ms settles (the "stacked layers collapse to
    /// base on relaunch" bug: a stack/re-theme made within the debounce window never reached disk).
    static LIGHT_PENDING: std::cell::RefCell<
        HashMap<u16, (u64, u32, std::sync::Arc<[neuron::pattern::LayerDef]>, bool)>,
    > = std::cell::RefCell::new(HashMap::new());
    static LIGHT_DESIRED: RefCell<HashMap<u16, (u64, u32, std::sync::Arc<[neuron::pattern::LayerDef]>, bool)>> = RefCell::new(HashMap::new());
    static LIGHT_SAVE_REVISION: Cell<u64> = const { Cell::new(0) };
    /// When set, `refresh_layers` PROJECTS + persists but does NOT schedule an auto-apply. Held by the pure
    /// STATE-LOAD / explicit-stream paths (device switch, profile apply) whose callers stream immediately
    /// themselves — so the debounced re-stream can't fire a redundant second write on top of their direct
    /// `apply_current_lighting`. A scoped [`SuppressApply`] guard sets/clears it (restore-safe).
    static SUPPRESS_LIGHT_APPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Scope guard: suppress `refresh_layers`' auto-apply for the duration (used by load/profile-apply paths
/// that project the stack then stream EXPLICITLY, so the debounce doesn't double-fire). Restores the prior
/// value on drop, so it's safe even if nested or if the guarded body unwinds.
struct SuppressApply(bool);
impl SuppressApply {
    fn new() -> Self {
        SuppressApply(SUPPRESS_LIGHT_APPLY.with(|s| s.replace(true)))
    }
}
impl Drop for SuppressApply {
    fn drop(&mut self) {
        SUPPRESS_LIGHT_APPLY.with(|s| s.set(self.0));
    }
}

/// Persist the SELECTED device's current lighting state (fps + layer stack), debounced. A no-op until
/// `LIGHTING_READY` (so restore/install can't overwrite a saved state) and when no device is selected.
/// Snapshots the state into `LIGHT_PENDING` now (cheap); the disk write fires once the debounce settles
/// — OR sooner via [`flush_lighting_save`] (structural edits / app exit), so a quick quit-and-relaunch
/// can never strand the change.
fn save_lighting(sh: &SharedRt) {
    if !LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let (pid, fps, layers, scene_set) = {
        let s = sh.borrow();
        (
            s.rt.selected_pid,
            s.rt.light_fps.load(std::sync::atomic::Ordering::Relaxed),
            library::persisted_layers(s.rt.selected_pid, s.layers_rev, s.light_layers.clone()),
            s.light_scene_set,
        )
    };
    if pid == 0 && !crate::host::remote_lighting_eligible() {
        return; // nothing selected → no per-device or remote key to write under
    }
    if let Err(error) = neuron::pattern::validate_scene(&layers, None) {
        if let Some(app) = UI.get().and_then(slint::Weak::upgrade) { app.global::<State>().set_status_line(format!("lighting save rejected: {error}").into()); }
        return;
    }
    remember_lighting_scene(pid, fps, layers, scene_set);
    LIGHT_SAVE_TIMER.with(|t| {
        t.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(400),
            flush_lighting_save,
        );
    });
}

#[cfg(test)]
fn remember_lighting(pid: u16, fps: u32, layers: Vec<neuron::pattern::LayerDef>) -> u64 {
    remember_lighting_scene(pid, fps, layers, true)
}

fn remember_lighting_scene(pid: u16, fps: u32, layers: Vec<neuron::pattern::LayerDef>, scene_set: bool) -> u64 {
    let revision = LIGHT_SAVE_REVISION.with(|r| { let next = r.get().wrapping_add(1); r.set(next); next });
    let layers: std::sync::Arc<[neuron::pattern::LayerDef]> = layers.into();
    LIGHT_DESIRED.with(|p| { p.borrow_mut().insert(pid, (revision, fps, layers.clone(), scene_set)); });
    LIGHT_PENDING.with(|p| { p.borrow_mut().insert(pid, (revision, fps, layers, scene_set)); });
    revision
}

fn acknowledge_lighting_save(pid: u16, revision: u64) {
    LIGHT_DESIRED.with(|p| {
        let mut p = p.borrow_mut();
        if p.get(&pid).is_some_and(|(current, _, _, _)| *current == revision) { p.remove(&pid); }
    });
}

fn load_lighting_snapshot(pid: u16) -> Option<crate::prefs::DeviceLight> {
    if pid != 0 {
        crate::prefs::device_light_snapshot(pid)
    } else if crate::host::remote_lighting_eligible() {
        crate::prefs::remote_light_snapshot()
    } else {
        None
    }
}

fn save_lighting_snapshot(pid: u16, state: crate::prefs::DeviceLight) -> Result<(), String> {
    if pid != 0 {
        crate::prefs::set_device_light(pid, state)
    } else {
        crate::prefs::set_remote_light(state)
    }
}

fn desired_lighting_snapshot(pid: u16) -> Option<crate::prefs::DeviceLight> {
    let committed = load_lighting_snapshot(pid);
    LIGHT_DESIRED.with(|p| match p.borrow().get(&pid) {
        Some((_, fps, layers, scene_set)) => Some(crate::prefs::DeviceLight { fps: *fps, scene_set: *scene_set, layers: layers.to_vec(), ..committed.unwrap_or_default() }),
        None => committed,
    })
}

#[cfg(test)]
pub fn reset_lighting_cache() { LIGHT_DESIRED.with(|p| p.borrow_mut().clear()); }

/// Cancel the UI debounce and enqueue each pending device snapshot for durable serial persistence.
/// Shutdown joins the metadata service after this UI-thread snapshot has been flushed.
pub fn shutdown_colour_journal() {
    colorsense::shutdown();
}

pub fn flush_lighting_save() {
    LIGHT_SAVE_TIMER.with(slint::Timer::stop);
    let pending = LIGHT_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    for (pid, (revision, fps, layers, scene_set)) in pending {
        if let Err(e) = crate::light_metadata::submit(
            move || {
                let result = save_lighting_snapshot(pid, crate::prefs::DeviceLight { fps, scene_set, layers: layers.to_vec(), ..Default::default() });
                if let Err(e) = &result { eprintln!("neuron: lighting save failed ({e})"); }
                result
            },
            move |result| {
                if result.is_ok() {
                    acknowledge_lighting_save(pid, revision);
                }
                if let Err(e) = result {
                    if let Some(app) = UI.get().and_then(slint::Weak::upgrade) {
                        app.global::<State>().set_status_line(format!("lighting save failed: {e}").into());
                    }
                }
            },
        ) { eprintln!("neuron: lighting save not accepted ({e})"); }
    }
}

/// A completed edit to the selected device's compositor stack, with the exact states needed by Undo.
#[derive(Clone, Debug, PartialEq)]
pub struct LightingCommit {
    pub pid: u16,
    pub unit: String,
    pub before: Vec<neuron::pattern::LayerDef>,
    pub after: Vec<neuron::pattern::LayerDef>,
}

fn on_ui<T: Send + 'static>(work: impl FnOnce(AppWindow) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let weak = UI.get().cloned().ok_or("lighting UI is unavailable")?;
    if UI_THREAD.get().is_some_and(|owner| *owner == std::thread::current().id()) {
        return work(weak.upgrade().ok_or("lighting UI was closed")?);
    }
    let ticket = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let callback_ticket = ticket.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    slint::invoke_from_event_loop(move || {
        if callback_ticket.compare_exchange(0, 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).is_err() {
            return;
        }
        let result = weak.upgrade().ok_or_else(|| "lighting UI was closed".to_string()).and_then(work);
        callback_ticket.store(3, std::sync::atomic::Ordering::Release);
        let _ = tx.send(result);
    }).map_err(|e| {
        ticket.store(2, std::sync::atomic::Ordering::Release);
        format!("could not schedule UI action: {e}")
    })?;
    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if ticket.compare_exchange(0, 2, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire).is_ok() {
                Err("UI action expired before it began".into())
            } else if matches!(ticket.load(std::sync::atomic::Ordering::Acquire), 1 | 3) {
                rx.recv().map_err(|_| String::from("UI action ended without a result"))?
            } else {
                Err("UI action did not complete".into())
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("UI action ended without a result".into()),
    }
}

/// Edit the UI-owned selected stack on its owning thread. Success is returned only after the
/// replacement stack has been persisted and committed to the shared runtime.
pub fn edit_selected_lighting(
    edit: neuron::action::LightingLayerOp,
) -> Result<LightingCommit, String> {
    if !neuron::safety::input_armed() {
        return Err("lighting action is disarmed".into());
    }
    if !LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire) {
        return Err("lighting target is not ready".into());
    }
    let target = lighting_target_snapshot().ok_or("no selected lighting target")?;
    on_ui(move |app| {
            let shared = UI_SHARED.with(|s| s.borrow().clone()).ok_or_else(|| "lighting target is unavailable".to_string())?;
            if !neuron::safety::input_armed() { return Err("lighting action is disarmed".into()); }
            if app.global::<State>().get_writes_paused() {
                return Err("writes are paused; lighting stack was not changed".into());
            }
            if !LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire) { return Err("lighting target is not ready".into()); }
            let (pid, unit, fps, before) = {
                let s = shared.borrow();
                (s.rt.selected_pid, s.rt.selected_unit.clone(), s.rt.light_fps.load(std::sync::atomic::Ordering::Relaxed), s.light_layers.clone())
            };
            if (pid, unit.clone()) != target {
                return Err("selected lighting target changed before the edit".into());
            }
            let after = neuron::layers::edit_stack(&before, &edit)?;
            if before == after {
                return Err("lighting edit made no change".into());
            }
            let mut saved = load_lighting_snapshot(pid).unwrap_or_default().migrated();
            saved.fps = fps;
            saved.layers.clone_from(&after);
            saved.scene_set = true;
            save_lighting_snapshot(pid, saved)?;
            {
                let mut s = shared.borrow_mut();
                s.light_layers.clone_from(&after);
                s.selected_layer = s.selected_layer.min(after.len().saturating_sub(1));
                s.layers_rev = s.layers_rev.wrapping_add(1);
            }
            refresh_layers(&app, &shared);
            let commit = LightingCommit { pid, unit, before, after };
            crate::undo::record_lighting(commit.clone());
            Ok(commit)
    })
}

pub fn restore_selected_lighting(
    pid: u16,
    unit: &str,
    expected: &[neuron::pattern::LayerDef],
    replacement: Vec<neuron::pattern::LayerDef>,
) -> Result<(), String> {
    if !neuron::safety::input_armed() {
        return Err("undo is disarmed".into());
    }
    let expected = expected.to_vec();
    let unit = unit.to_string();
    on_ui(move |app| {
            let shared = UI_SHARED.with(|s| s.borrow().clone()).ok_or_else(|| "lighting target is unavailable".to_string())?;
            if !neuron::safety::input_armed() { return Err("undo is disarmed".into()); }
            if app.global::<State>().get_writes_paused() {
                return Err("writes are paused".into());
            }
            if neuron::layers::check_stack(&replacement).iter().any(|i| i.severity == neuron::authoring::Severity::Error) {
                return Err("saved lighting state failed validation".into());
            }
            let (selected, selected_unit, fps, current) = {
                let s = shared.borrow();
                (s.rt.selected_pid, s.rt.selected_unit.clone(), s.rt.light_fps.load(std::sync::atomic::Ordering::Relaxed), s.light_layers.clone())
            };
            if selected != pid || selected_unit != unit || current != expected {
                return Err("selected lighting target changed since the edit".into());
            }
            let mut saved = load_lighting_snapshot(pid).unwrap_or_default().migrated();
            saved.fps = fps;
            saved.layers.clone_from(&replacement);
            saved.scene_set = true;
            save_lighting_snapshot(pid, saved)?;
            {
                let mut s = shared.borrow_mut();
                s.light_layers = replacement;
                s.selected_layer = s.selected_layer.min(s.light_layers.len().saturating_sub(1));
                s.layers_rev = s.layers_rev.wrapping_add(1);
            }
            refresh_layers(&app, &shared);
            Ok(())
    })
}

/// Load the SELECTED device's saved lighting state into the shared runtime + the UI (the fps atomic,
/// the layer stack, and the projected page), WITHOUT starting the device stream. A legacy data-mode save
/// is MIGRATED into a `vitals` layer here (`DeviceLight::migrated`), so a pre-unification save resumes
/// with zero user action. Returns true when there's a non-empty stack to resume. Authoritative: a device
/// with nothing saved is reset to a blank surface, so per-device state never bleeds across a switch.
fn load_lighting_into_state(app: &AppWindow, sh: &SharedRt) -> bool {
    let pid = sh.borrow().rt.selected_pid;
    // `.migrated()` folds a legacy `data = "mouse-battery"` record into a vitals LAYER (one-way compat).
    let saved = desired_lighting_snapshot(pid).unwrap_or_default().migrated();
    // fps: honour the user's saved pick; fall back to whatever the per-device default already seeded
    // (init_grid) only when nothing's saved (saved.fps == 0).
    if saved.fps >= 1 {
        sh.borrow()
            .rt
            .light_fps
            .store(saved.fps.clamp(1, 30), std::sync::atomic::Ordering::Relaxed);
    }
    let fps_now = sh
        .borrow()
        .rt
        .light_fps
        .load(std::sync::atomic::Ordering::Relaxed);
    app.global::<State>().set_light_fps(fps_now as f32);
    let has_surface = saved.has_managed_scene();
    {
        let mut s = sh.borrow_mut();
        s.light_layers = saved.layers;
        let previous = s.rt.base_scene(s.rt.selected_pid, &s.rt.selected_unit).map(|handle| handle.accepted_definitions());
        if let Some(previous) = previous { let _ = neuron::layers::normalize_against(&mut s.light_layers, &previous); }
        else { let _ = neuron::layers::normalize_ids(&mut s.light_layers); }
        let Shared { projected_scene, light_layers, .. } = &mut *s;
        projected_scene.clone_from(light_layers);
        s.light_scene_set = has_surface;
        s.selected_layer = s.light_layers.len().saturating_sub(1);
        s.layers_rev += 1;
    }
    // project the restored stack into both the legacy layer model and the unified tile surface. SUPPRESS
    // auto-apply here: a pure state-load must not itself stream (this fn's contract) — the CALLERS decide
    // when to stream (restore + device-switch each do an immediate `apply_current_lighting`), so the
    // debounce can't fire a redundant second write on top of that direct apply.
    {
        let _suppress = SuppressApply::new();
        refresh_layers(app, sh);
    }
    has_surface
}

/// Stream the CURRENT lighting composite live to the selected device — the shared body behind the GUI's
/// apply button AND startup restore, so a resumed board streams through the EXACT path a manual pick
/// uses. Vitals rides this too (it's just a `vitals` layer in the stack now, not a sidecar). Honours the
/// writes-paused kill-switch. Returns a status.
fn apply_current_lighting(app: &AppWindow, sh: &SharedRt) -> String {
    let st = app.global::<State>();
    if st.get_writes_paused() {
        return "writes paused — composite not applied".into();
    }
    if !sh.borrow().light_scene_set && sh.borrow().light_layers.is_empty() { return "nothing to apply".into(); }
    let (pid, unit, defs, hint) = {
        let mut s = sh.borrow_mut();
        (
            s.rt.selected_pid,
            s.rt.selected_unit.clone(),
            s.light_layers.clone(),
            std::mem::take(&mut s.light_transition),
        )
    };
    let msg = stream_board(app, sh, pid, unit.clone(), defs, hint, true);
    let animating = sh.borrow().rt.animating(pid, &unit);
    st.set_compositing(animating);
    msg
}

/// Stream ONE board's composite live on its writer, with the standard end-of-stream callback —
/// the shared body behind [`apply_current_lighting`] (the selected board, from the live stack)
/// and [`reapply_all_boards`] (every other board, from its persisted stack). `unit` is the
/// board's physical identity (`DeviceRow.id`), so the stream lands on exactly that board even
/// when an identical twin shares its pid. `start_layers` routes to the host base layer when the
/// host is active (else a local stream) and stops THIS board's prior local stream first, so this
/// one call is correct in both modes and migrates a board cleanly when the host comes up.
/// Returns a status string.
fn stream_board(
    app: &AppWindow,
    sh: &SharedRt,
    pid: u16,
    unit: String,
    defs: Vec<neuron::pattern::LayerDef>,
    hint: neuron::pattern::TransitionHint,
    mirror_remotes: bool,
) -> String {
    if HOST_SWITCH_PENDING.load(std::sync::atomic::Ordering::Acquire) {
        return "lighting ownership handoff pending".into();
    }
    let back = app.as_weak();
    let mut s = sh.borrow_mut();
    let unit_arg = unit.clone();
    s.rt.start_layers_with_remote_mirror(defs, pid, &unit_arg, hint, mirror_remotes, move |reason, token| {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = back.upgrade() {
                with_shared(|sh| {
                    // ignore a STALE end: this stream was superseded, or already stopped+removed.
                    if !sh.borrow().rt.anim_is_current(&unit, &token) {
                        return;
                    }
                    sh.borrow_mut().rt.anim_clear(&unit, &token);
                    let st = app.global::<State>();
                    // only clear the indicator if we're VIEWING the board that ended.
                    if sh.borrow().rt.selected_unit == unit {
                        st.set_compositing(false);
                    }
                    st.set_status_line(
                        match reason {
                            Some(r) => format!("composite ended: {r}"),
                            None => "composite finished".into(),
                        }
                        .into(),
                    );
                });
            }
        });
    })
}

/// Every light-capable board as `(pid, unit)`, read from the device model — the DURABLE set of
/// boards the host may manage, available even after a global stop has cleared every live stream
/// (unlike the `anim`/base maps). One entry per PHYSICAL unit, so two identical boards each get
/// their own stream. Audio endpoints (unparseable pid) drop out.
fn light_capable_units(app: &AppWindow) -> Vec<(u16, String)> {
    use slint::Model;
    let rows = app.global::<State>().get_devices();
    (0..rows.row_count())
        .filter_map(|i| rows.row_data(i))
        .filter(|r| r.cap_light)
        .filter_map(|r| {
            let pid = u16::from_str_radix(r.pid.as_str(), 16).ok()?;
            (pid != 0).then(|| (pid, r.id.to_string()))
        })
        .collect()
}

/// Re-establish EVERY configured board's lighting — the correct unit of work for a host
/// transition, where the single-board [`apply_current_lighting`] leaves the others behind. The
/// selected board streams from its LIVE in-memory stack (unsaved edits and all); every other
/// light-capable board streams from its PERSISTED stack (non-selected boards aren't held in
/// memory). Because `stream_board` → `start_layers` stops each board's prior LOCAL stream before
/// (re)claiming, this MIGRATES every board onto the host on enable — closing the double-writer
/// window on non-selected boards — and RESTORES every board (not just the one on screen) after a
/// "who wins" flip, a resume from pause/Observe, a profile apply (success OR failure — the stop
/// side of profile-apply parks every board, so the resume side must wake all of them back up), or
/// startup restore. Returns the selected board's status ([`apply_current_lighting`]'s message) so
/// callers that narrate that one board (startup's status line) don't need a second call.
fn reapply_all_boards(app: &AppWindow, sh: &SharedRt) -> String {
    if app.global::<State>().get_writes_paused() {
        return "writes paused — composite not applied".into(); // mirrors apply_current_lighting's own gate
    }
    if crate::host::remote_lighting_eligible() {
        if let Some(remote_saved) = crate::prefs::remote_light_snapshot()
            .map(crate::prefs::DeviceLight::migrated)
            .filter(crate::prefs::DeviceLight::has_managed_scene)
        {
            let _ = crate::host::set_remote_lighting(
                remote_saved.layers,
                remote_saved.fps.clamp(1, 30),
                neuron::pattern::TransitionHint::Switch,
            );
        }
    }
    let selected_unit = sh.borrow().rt.selected_unit.clone();
    // The selected board first, from the live stack (this also sets the compositing indicator).
    let msg = apply_current_lighting(app, sh);
    // Then every OTHER light-capable board, each from its own persisted stack + pace. The saved
    // stack is per-pid (config is per-model); two identical boards each stream it on their OWN
    // unit — explicit per-board application, not first-match-wins.
    let sel_fps = sh.borrow().rt.light_fps.load(std::sync::atomic::Ordering::Relaxed);
    for (pid, unit) in light_capable_units(app) {
        if unit == selected_unit {
            continue;
        }
        let saved = crate::prefs::device_light_snapshot(pid).unwrap_or_default().migrated();
        if !saved.has_managed_scene() { continue; }
        // start_layers seeds the new stream's pace from the shared `light_fps` atomic (as a COPY
        // — see start_layers), so pose THIS board's saved pace across the start, then restore the
        // selected board's live pace below. Without this every migrated board would inherit
        // whichever board happens to be selected.
        if saved.fps >= 1 {
            sh.borrow()
                .rt
                .light_fps
                .store(saved.fps.clamp(1, 30), std::sync::atomic::Ordering::Relaxed);
        }
        let _ = stream_board(app, sh, pid, unit.clone(), saved.layers, neuron::pattern::TransitionHint::Switch, false);
        maybe_settle(sh, pid, &unit, false);
    }
    sh.borrow()
        .rt
        .light_fps
        .store(sel_fps, std::sync::atomic::Ordering::Relaxed);
    msg
}

#[cfg(test)]
pub(crate) fn restore_during_handoff_for_test(app: &AppWindow, sh: &SharedRt) -> String {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) { HOST_SWITCH_PENDING.store(self.0, std::sync::atomic::Ordering::Release); }
    }
    let _reset = Reset(HOST_SWITCH_PENDING.swap(true, std::sync::atomic::Ordering::AcqRel));
    load_lighting_into_state(app, sh);
    reapply_all_boards(app, sh)
}

/// Publish immediately to the selected physical owner; persistence keeps its independent debounce.
fn schedule_lighting_apply(app: &AppWindow, sh: &SharedRt) {
    if !LIGHTING_READY.load(std::sync::atomic::Ordering::Acquire)
        || HOST_SWITCH_PENDING.load(std::sync::atomic::Ordering::Acquire) || SUPPRESS_LIGHT_APPLY.with(std::cell::Cell::get) || app.global::<State>().get_writes_paused() { return; }
    let _ = apply_current_lighting(app, sh);
}

/// Restore + RE-APPLY every configured board's persisted lighting ONCE at startup: load the
/// selected device's saved fps + stack/data into state, and — if there's a surface to resume —
/// re-establish it via [`reapply_all_boards`] so a multi-board desk boots with EVERY board's
/// lighting resumed, not just the one on screen (the selected board streams from the state just
/// loaded; every other light-capable board streams from its own persisted stack, same as the
/// other host transitions). Flips `LIGHTING_READY` so user edits from here on persist. Respects
/// the writes-paused gate (the state is still restored; it just isn't streamed until writes
/// resume — un-pausing re-applies the stack; there is no manual apply now).
pub fn restore_lighting(app: &AppWindow, sh: &SharedRt) {
    load_lighting_into_state(app, sh);
    {
        let msg = reapply_all_boards(app, sh);
        let (sel, sel_unit) = {
            let s = sh.borrow();
            (s.rt.selected_pid, s.rt.selected_unit.clone())
        };
        if sh.borrow().rt.animating(sel, &sel_unit) {
            app.global::<State>()
                .set_status_line(format!("lighting resumed · {msg}").into());
        }
    }
    LIGHTING_READY.store(true, std::sync::atomic::Ordering::Release);
}

/// Commit the painted canvas as a FIRST-CLASS `custom` layer (survives relaunch, rides into a captured
/// profile) rather than a transient device-only write. A pushed frame is a FULL, opaque snapshot of
/// every LED, so anything beneath it is occluded dead weight — the push therefore COLLAPSES the stack
/// to the single layer it now IS. What you painted becomes the lighting, whole and unified: no ghost
/// effect riding invisibly underneath. The caller follows with `refresh_layers`, whose AUTO-APPLY streams
/// this custom layer to the board as a `StaticFrame` — so the commit IS the paint reaching the device, with
/// no separate one-shot write (the old `rt.push_frame` path this used to ride alongside is gone).
fn commit_custom_layer(sh: &SharedRt, frame: &[Rgb]) {
    let cells: Vec<[u8; 3]> = frame.iter().map(|c| [c.r, c.g, c.b]).collect();
    {
        let mut s = sh.borrow_mut();
        let id = if s.light_layers.len() == 1 && s.light_layers[0].pattern == "custom" { s.light_layers[0].id } else { None };
        s.light_layers = vec![neuron::pattern::LayerDef {
            id,
            pattern: "custom".into(),
            frame: cells,
            ..Default::default()
        }];
        s.selected_layer = 0;
        s.layers_rev += 1;
    }
    save_lighting(sh);
}

/// The chokepoint every lighting mutation funnels through: clamp the selection, re-project the stack
/// into the unified surface (tiles + params + spectrum editor), persist (debounced), AND auto-apply the
/// stack to the board (debounced). Because EVERY edit path routes here — tile pick, param knobs, the whole
/// spectrum editor, stack add/select/remove, place/reset region, import, paint commit — this one hook is
/// what makes lighting AUTO-STREAM: no manual apply. Both side effects are debounced + gated (see
/// `save_lighting` / `schedule_lighting_apply`), so a knob drag collapses to one disk write + one restream.
pub fn refresh_layers(app: &AppWindow, sh: &SharedRt) {
    let edited = {
        let mut s = sh.borrow_mut();
        let mut next = s.lighting_id_highwater.max(s.light_layers.iter().filter_map(|d| d.id).map(|id| id.0).max().unwrap_or(0));
        let missing = s.light_layers.iter().filter(|d| d.id.is_none()).count() as u64;
        if next.checked_add(missing).is_none() { app.global::<State>().set_status_line("layer identity space exhausted".into()); return; }
        for layer in s.light_layers.iter_mut().filter(|d| d.id.is_none()) {
            next += 1; layer.id = Some(neuron::pattern::LayerInstanceId(next));
        }
        if let Err(error) = neuron::layers::normalize_ids(&mut s.light_layers) {
            app.global::<State>().set_status_line(format!("invalid lighting scene: {error}").into());
            return;
        }
        s.lighting_id_highwater = next;
        let changed = s.projected_scene != s.light_layers;
        if changed && !SUPPRESS_LIGHT_APPLY.with(std::cell::Cell::get) { s.light_scene_set = true; }
        let Shared { projected_scene, light_layers, .. } = &mut *s;
        projected_scene.clone_from(light_layers);
        changed
    };
    let (layers, sel) = {
        let s = sh.borrow();
        (s.light_layers.clone(), s.selected_layer)
    };
    let n = layers.len();
    let st = app.global::<State>();
    st.set_selected_layer(if n == 0 { -1 } else { sel.min(n - 1) as i32 });
    refresh_default_chip(app, sh);
    colorsense::refresh(app, sh);
    update_value_model(st.get_lighting_layer_choices(), layers.iter().enumerate().map(|(index, _layer)| {
        LightingLayerChoice { index_text: index.to_string().into() }
    }).collect(), |model| st.set_lighting_layer_choices(model));
    update_value_model(st.get_lighting_layer_labels(), layers.iter().enumerate().map(|(index, layer)| {
        let name = neuron::pattern::preset_by_slug(&layer.pattern).map_or(layer.pattern.as_str(), |preset| preset.label);
        format!("{index} \u{00b7} {name}").into()
    }).collect(), |model| st.set_lighting_layer_labels(model));
    if st.get_lighting_preset_choices().row_count() == 0 {
        st.set_lighting_preset_choices(ModelRc::new(VecModel::from(neuron::pattern::presets().into_iter().map(|preset| {
            LightingPresetChoice { slug: preset.slug.into() }
        }).collect::<Vec<_>>())));
        st.set_lighting_preset_labels(ModelRc::new(VecModel::from(neuron::pattern::presets().into_iter().map(|preset| preset.label.into()).collect::<Vec<_>>())));
    }
    // the unified page + the spectrum editor are projections of the SAME stack — keep them in lockstep.
    refresh_light_unified(app, sh);
    // It's a no-op until restore has run (LIGHTING_READY) and is never reached from the animate loop —
    // only user edits + the tile/data picks — so the disk write stays cheap (and debounced).
    save_lighting(sh);
    // …and push the edit to the physical board — debounced, gated on LIGHTING_READY + !writes_paused, and
    // skipped when a load/profile path suppressed it (those stream explicitly). fps doesn't route here.
    if edited { schedule_lighting_apply(app, sh); } else { sh.borrow_mut().light_transition = neuron::pattern::TransitionHint::Edit; }
}

// ── THE UNIFIED LIGHTING SURFACE — tiles + auto-rendered knobs over the layer stack ───────────
// The page is render-first and tile-driven, but the BACKEND is the proven compositor: a single effect
// is just `light_layers` with one entry, stacking adds entries, the "active effect" is the selected
// layer. These helpers project that truth into the tile grid + the schema-rendered param model.

/// The tile CATALOG, in grid order: every PRESET (the single source — [`neuron::pattern::presets`]).
/// `(slug, name, kind)` — `kind` is `"data"` for a READOUT preset (vitals: it shows your device, not a
/// light show, so the tile draws a "DATA" corner glyph) and `"effect"` for every decorative preset.
/// Registry-driven (`pattern_is_readout`), so a new readout preset self-marks. Adding a look is a preset
/// entry in core — zero UI code.
/// One catalog row the tile grid renders: slug, label, SHELF group ("effect" | "input" | "data"),
/// the plain-words blurb, and the named real-world feed ("" for a pure light show). All straight
/// off the preset table — the registry is the taxonomy, the UI just shelves it.
struct TileSpec {
    slug: &'static str,
    name: &'static str,
    group: &'static str,
    blurb: &'static str,
    source: &'static str,
}

fn light_tile_catalog() -> Vec<TileSpec> {
    neuron::pattern::presets()
        .iter()
        .map(|p| TileSpec {
            slug: p.slug,
            name: p.label,
            group: p.group(),
            blurb: p.blurb,
            source: p.source,
        })
        .collect()
}

/// The tile-slug prefix that marks a shelf row as a USER-SAVED effect rather than a built-in preset.
///
/// A saved effect's slug is derived from the user's own name, so it can collide with a preset slug
/// ("aurora" is a preset AND a legal name). Namespacing the TILE slug — never the stored effect's own
/// identity — keeps the two shelves unambiguous at the one place that dispatches on it ([`on_pick_tile`])
/// without changing anything the store persists. Strip it and the value is the effect's real slug.
const USER_TILE_PREFIX: &str = "user:";

#[derive(Clone)]
struct ReceivedShare {
    id: String,
    share: neuron::share::Share,
}

thread_local! {
    /// The share open in the receiving strip: held in memory only, dropped on dismiss or exit.
    static RECEIVED_SHARE: std::cell::RefCell<Option<ReceivedShare>> = const { std::cell::RefCell::new(None) };
    /// The content of the share last shown or copied here, so the clipboard watch never re-opens it.
    static SEEN_SHARE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// The clipboard's change counter when the watch last looked; None until it has.
    static CLIPBOARD_SEEN: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static CLIPBOARD_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Note a share as already seen here: copied out, or shown in the strip.
pub(crate) fn mark_share_seen(share: &neuron::share::Share) {
    SEEN_SHARE.with(|s| *s.borrow_mut() = Some(neuron::share::content_id(&share.creation)));
}

/// A saved effect's name by its slug, for words a person reads; the slug if it can't be loaded.
fn saved_name(slug: &str) -> String {
    neuron::user_effects::load(slug).map_or_else(|_| slug.to_string(), |e| e.name)
}

// CF_UNICODETEXT uses two bytes per UTF-16 unit, including its terminator.
const SHARE_CLIPBOARD_BYTES: usize = 2 * (neuron::share::MAX_INPUT_BYTES + 1);

/// A share someone copied (a link or a code) wakes in neuron while its window is up: the counter is
/// cheap to read, and clipboard reads + decode + plan run off the UI thread so large or crafted
/// clipboard text cannot stall the Slint event loop.
pub(crate) fn watch_clipboard(app: &AppWindow) {
    let st = app.global::<State>();
    let seq = neuron::pocket::clipboard_sequence();
    if seq == 0 {
        // no change counter here: paste stays live and reads on demand
        return;
    }
    if !st.get_clipboard_watched() {
        st.set_clipboard_watched(true);
    }
    let before = CLIPBOARD_SEEN.with(std::cell::Cell::get);
    if before == Some(seq) || CLIPBOARD_PENDING.with(std::cell::Cell::get) {
        return;
    }
    let weak = app.as_weak();
    let accepted = crate::light_metadata::submit(
        move || -> Result<Option<PreparedShare>, String> {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(text) = neuron::pocket::clipboard_text_within(SHARE_CLIPBOARD_BYTES)
                    .filter(|t| neuron::share::holds_share(t))
                else {
                    return Ok(None);
                };
                let share = neuron::share::decode(&text).map_err(|e| e.to_string())?;
                Ok(Some(prepare_received_share(share)))
            }))
            .unwrap_or_else(|_| Err("clipboard share check failed unexpectedly".into()))
        },
        move |result| {
            CLIPBOARD_PENDING.with(|pending| pending.set(false));
            if neuron::pocket::clipboard_sequence() != seq {
                return;
            }
            let Some(app) = weak.upgrade() else { return };
            let st = app.global::<State>();
            if !st.get_window_shown() {
                return;
            }
            CLIPBOARD_SEEN.with(|seen| seen.set(Some(seq)));
            match result {
                Ok(Some(prepared)) => {
                    st.set_share_on_clipboard(true);
                    let id = &prepared.received.id;
                    // on the clipboard when neuron started: a look left by the share page's "get neuron"
                    // opens, but one already kept (often your own copied link) only lights paste
                    if before.is_none() && prepared.already_saved {
                        SEEN_SHARE.with(|s| *s.borrow_mut() = Some(id.clone()));
                        return;
                    }
                    if SEEN_SHARE.with(|s| s.borrow().as_deref() == Some(id.as_str())) {
                        return;
                    }
                    st.invoke_goto_page(1); // LIGHTING
                    show_prepared_share(&app, prepared);
                }
                Ok(None) => st.set_share_on_clipboard(false),
                Err(e) => {
                    st.set_share_on_clipboard(false);
                    st.set_status_line(format!("the share on your clipboard: {e}").into());
                }
            }
        },
    );
    if accepted.is_ok() {
        CLIPBOARD_PENDING.with(|pending| pending.set(true));
    }
}

/// Import a Synapse `.ChromaEffects` / `.synapse3` export into the lighting being edited, off the UI
/// thread. Skipped, and said so, if that lighting changed while the file was read.
fn import_lighting_file(app: &AppWindow, sh: &SharedRt, path: String) {
    let st = app.global::<State>();
    let weak = app.as_weak();
    let target = (sh.borrow().rt.selected_pid, sh.borrow().rt.selected_unit.clone(), sh.borrow().layers_rev);
    let accepted = crate::light_metadata::submit(
        move || neuron::import::import_export(std::path::Path::new(&path)).map_err(|e| e.to_string()),
        move |result| {
            let Some(app) = weak.upgrade() else { return; };
            UI_SHARED.with(|s| {
                if let Some(sh) = s.borrow().as_ref() {
                    let current = sh.borrow();
                    if (current.rt.selected_pid, current.rt.selected_unit.clone(), current.layers_rev) != target {
                        app.global::<State>().set_status_line("import skipped: the lighting being edited changed meanwhile".into());
                        return;
                    }
                    drop(current);
                    apply_imported_lighting(&app, sh, result);
                }
            });
        },
    );
    if let Err(e) = accepted { st.set_status_line(format!("import not accepted: {e}").into()); }
}

struct PreparedShare {
    received: ReceivedShare,
    plan_text: String,
    kept: bool,
    keepable: bool,
    already_saved: bool,
}

fn prepare_received_share(share: neuron::share::Share) -> PreparedShare {
    let (kind, shelf) = match &share.creation {
        neuron::share::Creation::Effect(_) => ("effect", "your effects"),
        neuron::share::Creation::Spectrum { .. } => ("spectrum", "your palettes"),
    };
    let (plan_text, kept, keepable, already_saved) = match neuron::share::plan(&share, None) {
        Ok(neuron::share::Plan::AlreadySaved { slug }) => {
            let name = if kind == "effect" { saved_name(&slug) } else { slug };
            (format!("already in {shelf}, as '{name}'"), true, true, true)
        }
        Ok(neuron::share::Plan::Save { name, renamed: true }) => {
            (format!("keeps it in {shelf} as '{name}'"), false, true, false)
        }
        Ok(neuron::share::Plan::Save { .. }) => (format!("keep puts it in {shelf}"), false, true, false),
        Err(e) => (e.to_string(), false, false, false),
    };
    let id = neuron::share::content_id(&share.creation);
    PreparedShare { received: ReceivedShare { id, share }, plan_text, kept, keepable, already_saved }
}

/// Open a decoded share in the receiving strip. Effects can be tried and kept, a spectrum used and
/// kept. Everything here is already decoded and checked; the arrival only plays it in.
#[cfg(test)]
pub(crate) fn show_received_share(app: &AppWindow, share: neuron::share::Share) {
    show_prepared_share(app, prepare_received_share(share));
}

fn show_prepared_share(app: &AppWindow, prepared: PreparedShare) {
    let PreparedShare { received, plan_text: plan, kept, keepable, .. } = prepared;
    let ReceivedShare { id, share } = &received;
    let st = app.global::<State>();
    SEEN_SHARE.with(|s| *s.borrow_mut() = Some(id.clone()));
    // the same share arriving twice (copied, then opened as a link) is already here
    let showing = RECEIVED_SHARE.with(|r| r.borrow().as_ref().is_some_and(|s| &s.id == id));
    if st.get_share_received() && showing {
        return;
    }
    // a look still on trial from the share before goes back before this one arrives
    if let Some(sh) = UI_SHARED.with(|s| s.borrow().clone()) {
        library::end_try(app, &sh);
    }
    // what it needs comes first; the sender's own words get a line of their own
    let needs = neuron::share::needs(share);
    let mut words = Vec::new();
    if let Some(c) = &share.credit {
        words.push(format!("from {c}"));
    }
    if let Some(n) = &share.note {
        words.push(format!("\u{201c}{}\u{201d}", n.split_whitespace().collect::<Vec<_>>().join(" ")));
    }
    let kind = match &share.creation {
        neuron::share::Creation::Effect(_) => "effect",
        neuron::share::Creation::Spectrum { .. } => "spectrum",
    };
    st.set_share_received_kind(kind.into());
    st.set_share_received_trying(false);
    st.set_share_received_name(share.creation.name().into());
    // the name is the strip's title; this line says what it is
    let summary = match &share.creation {
        neuron::share::Creation::Effect(e) => {
            let n = e.layers.len();
            let patterns: Vec<&str> = e.layers.iter().map(|l| l.pattern.as_str()).collect();
            format!("effect \u{b7} {n} layer{}: {}", if n == 1 { "" } else { "s" }, patterns.join(", "))
        }
        neuron::share::Creation::Spectrum { spectrum, .. } => match spectrum.seq.len() {
            1 => "palette".to_string(),
            n => format!("palette \u{b7} {n} frames, played in turn"),
        },
    };
    st.set_share_received_summary(summary.into());
    st.set_share_received_detail(needs.join(" \u{b7} ").into());
    st.set_share_received_words(words.join(" \u{b7} ").into());
    st.set_share_received_plan(plan.into());
    st.set_share_received_kept(kept);
    st.set_share_received_keepable(keepable);
    // its colour: the spectrum itself, or the effect's top layer (what you'd see first)
    let frame = match &share.creation {
        neuron::share::Creation::Effect(e) => e.layers.iter().rev().find(|l| l.enabled).or(e.layers.last()).and_then(|l| l.spectrum.seq.first()),
        neuron::share::Creation::Spectrum { spectrum, .. } => spectrum.seq.first(),
    };
    st.set_share_received_ramp(frame.map(|f| palette_strip_image(&f.palette)).unwrap_or_default());
    let stops: Vec<SpectrumStop> = frame.map_or_else(Vec::new, |f| {
        f.palette.stops.iter().enumerate().map(|(i, s)| SpectrumStop {
            idx: i as i32,
            hex: s.col.to_hex().to_lowercase().into(),
            col: rgb_to_color(s.col),
            at: s.at.clamp(0.0, 1.0),
        }).collect()
    });
    st.set_share_received_stops(ModelRc::new(VecModel::from(stops)));
    // from the top: reset every beat, then wake on the next frame so the strip plays in
    st.set_share_received_wake(false);
    st.set_share_received(true);
    RECEIVED_SHARE.with(|r| *r.borrow_mut() = Some(received));
    let weak = app.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(16), move || {
        if let Some(app) = weak.upgrade() {
            let st = app.global::<State>();
            if st.get_share_received() {
                st.set_share_received_wake(true);
            }
        }
    });
}

/// Consume the launch inbox and prepare its newest share on the lighting metadata worker.
pub(crate) fn open_share_inbox(app: &AppWindow) -> bool {
    let weak = app.as_weak();
    let accepted = crate::light_metadata::submit(
        || neuron::share::take_latest_inbox().map(|result| result.map(prepare_received_share)),
        move |result| {
            let Some(result) = result else { return };
            let Some(app) = weak.upgrade() else { return };
            let st = app.global::<State>();
            match result {
                Ok(prepared) => {
                    st.invoke_goto_page(1); // LIGHTING
                    show_prepared_share(&app, prepared);
                }
                Err(e) => st.set_status_line(e.to_string().into()),
            }
        },
    );
    if let Err(e) = &accepted {
        app.global::<State>().set_status_line(format!("couldn't open share: {e}").into());
    }
    accepted.is_ok()
}

/// Build the [`neuron::pattern::LayerDef`] a preset slug describes (the look the tile picker applies),
/// falling back to a benign default for an unknown slug.
fn preset_layer(slug: &str) -> neuron::pattern::LayerDef {
    neuron::pattern::preset_layer(slug).unwrap_or_default()
}

fn apply_imported_lighting(app: &AppWindow, sh: &SharedRt, result: Result<neuron::import::Imported, String>) {
    let st = app.global::<State>();
    match result {
        Ok(imp) => {
            // Lighting now flows as ONE representation: the profile's compositor stack
            // (`Vec<LayerDef>`). Import pours that stack straight into the live
            // compositor. If the stack carries a `custom` hand-painted/imported frame
            // layer, ALSO drop its cells on the paint canvas so the user can edit it.
            let layers: Vec<neuron::pattern::LayerDef> =
                imp.profile.lighting.clone();
            if layers.is_empty() {
                let note = imp.notes.first().cloned().unwrap_or_default();
                st.set_status_line(
                    format!("no lighting in that export{}", if note.is_empty() { String::new() } else { format!(" — {note}") }).into(),
                );
            } else {
                let n = layers.len();
                // the raw cells of a `custom` layer, if one rode in (edit on the canvas).
                let custom_cells: Option<Vec<[u8; 3]>> = layers
                    .iter()
                    .find(|l| l.pattern == "custom")
                    .map(|l| l.frame.clone());
                {
                    let mut s = sh.borrow_mut();
                    s.light_layers = neuron::layers::instantiate(&s.light_layers, &layers).unwrap_or(layers);
                    s.selected_layer = s.light_layers.len().saturating_sub(1);
                    s.active_frame = 0;
                    s.layers_rev += 1;
                }
                if let Some(cells) = custom_cells {
                    // paint the custom frame onto the canvas.
                    let (rows, cols) = (st.get_grid_rows(), st.get_grid_cols());
                    let count = (rows.max(0) * cols.max(0)) as usize;
                    let mut px: Vec<slint::Color> = cells
                        .iter()
                        .take(count)
                        .map(|c| grid_display(c[0], c[1], c[2]))
                        .collect();
                    while px.len() < count {
                        px.push(GRID_OFF);
                    }
                    st.set_grid_px(ModelRc::new(VecModel::from(px)));
                }
                refresh_layers(app, sh);
                st.set_status_line(format!("imported {n} layer(s)").into());
            }
        }
        Err(e) => st.set_status_line(format!("import failed: {e}").into()),
    }
}

fn refresh_user_effect_tiles(app: &AppWindow, sh: &SharedRt) {
    poll_saved_effects(app, sh, true);
}

#[derive(Default)]
struct LightPreview {
    desired: crate::light_render::DesiredSurfaceState,
    saved: crate::light_metadata::SavedCatalog,
    last_rgb: HashMap<crate::light_render::SurfaceId, std::sync::Arc<[Rgb]>>,
    live_seen: Option<(neuron::pattern::SurfaceIdentity, u64, u64)>,
    rejected_seen: Option<(u64, u64)>,
    saved_images: HashMap<crate::light_render::SurfaceId, (usize, std::time::Instant)>,
    boosted_params: std::collections::HashSet<String>,
    last_catalog_check: Option<std::time::Instant>,
    catalog_pending: bool,
}

thread_local! {
    static LIGHT_PREVIEW: RefCell<LightPreview> = RefCell::new(LightPreview::default());
}

fn synthetic_param_layer_id(key: &str, option: usize) -> neuron::pattern::LayerInstanceId {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash ^= option as u64;
    hash = hash.wrapping_mul(0x1000_0000_01b3);
    neuron::pattern::LayerInstanceId((1u64 << 63) | hash)
}

/// Transitive `only_when` visibility check (max depth 4 to guard against cycles):
/// a parameter is visible only if its gate key's value is allowed AND that gate key itself is visible.
fn param_visible(
    p: &neuron::effects::Param,
    all: &[neuron::effects::Param],
    bag: &neuron::pattern::Params,
) -> bool {
    let mut cur = p;
    for _ in 0..4 {
        let Some((gate_key, allowed)) = cur.only_when else {
            return true;
        };
        let gate_default = all
            .iter()
            .find(|q| q.key == gate_key)
            .and_then(|q| match q.kind {
                neuron::effects::ParamKind::Enum { default, .. } => Some(default),
                _ => None,
            })
            .unwrap_or(0);
        if !allowed.contains(&bag.u8(gate_key, gate_default)) {
            return false;
        }
        let Some(parent) = all.iter().find(|q| q.key == gate_key) else {
            return true;
        };
        cur = parent;
    }
    true
}

fn build_param_previews(
    active: Option<&neuron::pattern::LayerDef>,
    boosted: &std::collections::HashSet<String>,
) -> Vec<crate::light_render::ParamPreview> {
    use neuron::effects::{Blend, ParamKind};
    let Some(layer) = active else { return Vec::new(); };
    let mut out = Vec::new();
    let all_params = neuron::pattern::pattern_params(&layer.pattern);
    for p in &all_params {
        if !param_visible(p, &all_params, &layer.params) {
            continue;
        }
        let ParamKind::Enum { options, default } = p.kind else { continue; };
        let selected_idx = usize::from(layer.params.u8(p.key, default));
        let is_boosted = boosted.contains(p.key);
        for (opt_idx, _) in options.iter().enumerate() {
            let mut preview_layer = layer.clone();
            preview_layer.id = Some(synthetic_param_layer_id(p.key, opt_idx));
            preview_layer.params.set(p.key, opt_idx as f32);
            preview_layer.region.clear();
            preview_layer.enabled = true;
            preview_layer.opacity = 1.0;
            preview_layer.blend = Blend::Normal;
            out.push(crate::light_render::ParamPreview {
                id: crate::light_render::SurfaceId::ParamOption(p.key.to_string(), opt_idx),
                layers: vec![preview_layer].into(),
                dims: crate::light_render::PARAM_PREVIEW_DIMS,
                active: opt_idx == selected_idx,
                boosted: is_boosted,
            });
        }
    }
    out
}

fn init_light_tile_metadata(app: &AppWindow, _sh: &SharedRt) {
    let st = app.global::<State>();
    for (group, existing, swatches, install, install_swatches) in [
        ("effect", st.get_light_tiles(), st.get_light_swatches(), Box::new(|m| st.set_light_tiles(m)) as Box<dyn Fn(ModelRc<EffectTileMeta>)>, Box::new(|m| st.set_light_swatches(m)) as Box<dyn Fn(ModelRc<Image>)>),
        ("input", st.get_light_input_tiles(), st.get_light_input_swatches(), Box::new(|m| st.set_light_input_tiles(m)), Box::new(|m| st.set_light_input_swatches(m))),
        ("data", st.get_light_data_tiles(), st.get_light_data_swatches(), Box::new(|m| st.set_light_data_tiles(m)), Box::new(|m| st.set_light_data_swatches(m))),
    ] {
        let rows: Vec<_> = light_tile_catalog().into_iter().filter(|t| t.group == group).collect();
        if existing.row_count() != rows.len() {
            install_swatches(ModelRc::new(VecModel::from(vec![Image::default(); rows.len()])));
            install(ModelRc::new(VecModel::from(rows.iter().map(|t| EffectTileMeta {
                name: t.name.into(), slug: t.slug.into(), kind: t.group.into(), blurb: t.blurb.into(),
                source: t.source.into(), pairs: pair_chips(t.slug), pair_widest: widest_pair(&pair_chips(t.slug)),
                origin: "built-in".into(), credit: "".into(),
            }).collect::<Vec<_>>())));
        } else if swatches.row_count() != rows.len() {
            install_swatches(ModelRc::new(VecModel::from(vec![Image::default(); rows.len()])));
        }
    }
    LIGHT_PREVIEW.with(|p| rebuild_preview_tiles(&mut p.borrow_mut()));
}

fn rebuild_preview_tiles(p: &mut LightPreview) {
    use crate::light_render::{SurfaceId, Tile};
    let mut counts = [0; 4];
    let mut tiles: Vec<Tile> = light_tile_catalog().into_iter().map(|t| {
        let shelf = match t.group { "input" => 1, "data" => 2, _ => 0 };
        let row = counts[shelf];
        counts[shelf] += 1;
        Tile { id: SurfaceId::Preset(t.slug.into()), shelf, row, layers: vec![preset_layer(t.slug)].into() }
    }).collect();
    tiles.extend(p.saved.iter().enumerate().map(|(row, (slug, effect))| Tile {
        id: SurfaceId::Saved(slug.clone()), shelf: 3, row, layers: effect.layers.clone(),
    }));
    for tile in tiles.iter_mut().filter(|tile| matches!(tile.id, SurfaceId::Preset(_))) {
        let previous = p.desired.tiles.iter().find(|old| old.id == tile.id).map_or(&[][..], |old| old.layers.as_ref());
        tile.layers = crate::light_render::identify_layers(previous, &tile.layers);
    }
    p.desired.tiles = tiles.into();
}

fn ui_grid_dims(st: &State) -> (u8, u8) {
    (st.get_grid_rows().clamp(0, i32::from(u8::MAX)) as u8,
        st.get_grid_cols().clamp(0, i32::from(u8::MAX)) as u8)
}

fn request_light_render(app: &AppWindow, sh: &SharedRt) {
    let _timing = crate::ui_prof::Scope::new("light_request");
    let st = app.global::<State>();
    let dims = ui_grid_dims(&st);
    let mut shared = sh.borrow_mut();
    LIGHT_PREVIEW.with(|p| {
        let mut p = p.borrow_mut();
        let target_changed = p.desired.target.pid != shared.rt.selected_pid
            || p.desired.target.unit != shared.rt.selected_unit || p.desired.dims != dims;
        if target_changed {
            p.desired.target = crate::light_render::Target {
                pid: shared.rt.selected_pid, unit: shared.rt.selected_unit.clone(),
                epoch: p.desired.target.epoch.wrapping_add(1),
            };
            p.desired.dims = dims;
            p.last_rgb.clear();
        }
        if target_changed || p.desired.content_rev != shared.layers_rev || p.desired.layers.len() != shared.light_layers.len() {
            let old = &p.desired.layers;
            let next = &shared.light_layers;
            let identified = crate::light_render::identify_layers(old, next);
            if !old.iter().map(|d| d.id).eq(identified.iter().map(|d| d.id))
                || !old.iter().map(|d| &d.pattern).eq(identified.iter().map(|d| &d.pattern)) {
                p.desired.structure_generation = p.desired.structure_generation.wrapping_add(1);
            }
            for (layer, identity) in shared.light_layers.iter_mut().zip(identified.iter()) { layer.id = identity.id; }
            p.desired.layers = identified;
            p.desired.content_rev = shared.layers_rev;
        }
        let active_layer = (!shared.light_layers.is_empty())
            .then(|| &shared.light_layers[shared.selected_layer.min(shared.light_layers.len() - 1)]);
        let param_previews = build_param_previews(active_layer, &p.boosted_params);
        p.boosted_params.retain(|key| param_previews.iter().any(|pv| matches!(&pv.id, crate::light_render::SurfaceId::ParamOption(k, _) if k == key)));
        if p.desired.param_previews.as_ref() != param_previews.as_slice() {
            p.last_rgb.retain(|id, _| !matches!(id, crate::light_render::SurfaceId::ParamOption(_, _)));
            p.desired.param_previews = param_previews.into();
        }
        p.desired.selected = if !st.get_light_user_effect().is_empty() {
            Some(crate::light_render::SurfaceId::Saved(st.get_light_user_effect().to_string()))
        } else if !st.get_light_effect().is_empty() {
            Some(crate::light_render::SurfaceId::Preset(st.get_light_effect().to_string()))
        } else { None };
        p.desired.active = st.get_window_shown() && st.get_page() == 1;
        p.desired.hero = st.get_light_hero_visible() && !st.get_light_brush_on()
            && !shared.rt.animating(shared.rt.selected_pid, &shared.rt.selected_unit);
        p.desired.fps = shared.rt.light_fps.load(std::sync::atomic::Ordering::Relaxed);
        crate::light_render::request(p.desired.clone());
    });
}

fn refresh_live_base(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    if !st.get_window_shown() || st.get_page() != 1 || !st.get_light_hero_visible() || st.get_light_brush_on() { return; }
    let s = sh.borrow();
    let Some(handle) = s.rt.base_scene(s.rt.selected_pid, &s.rt.selected_unit) else { return; };
    if let Some((revision, error)) = handle.rejected() {
        LIGHT_PREVIEW.with(|preview| {
            let mut p = preview.borrow_mut();
            if p.rejected_seen != Some((handle.generation(), revision)) {
                st.set_status_line(format!("lighting scene rejected: {error}").into());
                p.rejected_seen = Some((handle.generation(), revision));
            }
        });
    }
    let Some(frame) = handle.latest() else { return; };
    if frame.target.pid != s.rt.selected_pid || frame.target.unit != s.rt.selected_unit || frame.target.dimensions != ui_grid_dims(&st) { return; }
    LIGHT_PREVIEW.with(|preview| {
        let mut p = preview.borrow_mut();
        let identity = (frame.target.clone(), frame.owner_generation, frame.frame_id);
        if p.last_rgb.contains_key(&crate::light_render::SurfaceId::Hero)
            && p.live_seen.as_ref().is_some_and(|old| old.0 == identity.0 && old.1 == identity.1 && old.2 >= identity.2) { return; }
        let id = crate::light_render::SurfaceId::Hero;
        // a stack-sense fix playing on the board holds it until it stops
        if stacksense::previewing() { return; }
        if p.last_rgb.get(&id).is_none_or(|old| **old != *frame.pixels) {
            update_grid_model(&st, frame.pixels.iter().map(|c| grid_display(c.r, c.g, c.b)).collect());
            p.last_rgb.insert(id, frame.pixels.clone());
        }
        p.live_seen = Some(identity);
    });
}

/// Ownership maintenance also runs when paint or scrolling suspends the hero.
fn refresh_light_owner(app: &AppWindow, sh: &SharedRt) {
    let _timing = crate::ui_prof::Scope::new("light_owner");
    thread_local! {
        static LAST: RefCell<Option<std::time::Instant>> = const { RefCell::new(None) };
        static SEEN: Cell<u64> = const { Cell::new(0) };
    }
    let dirty = SEEN.with(crate::host::take_host_events_dirty);
    let due = LAST.with(|last| {
        let mut last = last.borrow_mut();
        if !dirty && last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) { return false; }
        *last = Some(std::time::Instant::now());
        true
    });
    if !due { return; }
    let (pid, unit) = { let s = sh.borrow(); (s.rt.selected_pid, s.rt.selected_unit.clone()) };
    use crate::host::BoardOwner::{Yours, Painting, Suppressed};
    let (painting, suppressed, name) = match crate::host::board_owner(pid, &unit) {
        Yours => (false, false, String::new()),
        Painting(name) => (true, false, name),
        Suppressed(name) => (false, true, name),
    };
    let st = app.global::<State>();
    if st.get_light_foreign() != painting {
        st.set_light_foreign(painting);
    }
    if st.get_light_suppressed() != suppressed {
        st.set_light_suppressed(suppressed);
    }
    if st.get_light_foreign_app().as_str() != name {
        st.set_light_foreign_app(name.into());
    }
}

fn install_saved_catalog(app: &AppWindow, result: Result<crate::light_metadata::SavedCatalog, String>) {
    LIGHT_PREVIEW.with(|p| {
        let mut p = p.borrow_mut();
        p.catalog_pending = false;
        match result {
            Ok(saved) if !std::sync::Arc::ptr_eq(&p.saved, &saved) => {
                let st = app.global::<State>();
                let rows = saved.iter().map(|(slug, effect)| EffectTileMeta {
                    name: effect.name.clone().into(), slug: format!("{USER_TILE_PREFIX}{slug}").into(),
                    kind: "effect".into(), blurb: effect.blurb.clone().into(),
                    source: "".into(), pairs: ModelRc::default(), pair_widest: "".into(),
                    origin: effect.origin.into(), credit: effect.credit.clone().unwrap_or_default().into(),
                }).collect::<Vec<_>>();
                let old_meta = st.get_light_user_tiles();
                let old_swatches = st.get_light_user_swatches();
                let same_order = p.saved.iter().map(|(slug, _)| slug)
                    .eq(saved.iter().map(|(slug, _)| slug));
                if same_order {
                    if let Some(model) = old_meta.as_any().downcast_ref::<VecModel<EffectTileMeta>>() {
                        for (index, next) in rows.into_iter().enumerate() {
                            if model.row_data(index).is_none_or(|old| old.name != next.name || old.blurb != next.blurb
                                || old.origin != next.origin || old.credit != next.credit) {
                                model.set_row_data(index, next);
                            }
                        }
                    }
                } else {
                    let images = saved.iter().map(|(slug, _)| {
                        p.saved.iter().position(|(old, _)| old == slug)
                            .and_then(|index| old_swatches.row_data(index)).unwrap_or_default()
                    }).collect::<Vec<_>>();
                    st.set_light_user_swatches(ModelRc::new(VecModel::from(images)));
                    st.set_light_user_tiles(ModelRc::new(VecModel::from(rows)));
                }
                p.last_rgb.retain(|id, _| match id {
                    crate::light_render::SurfaceId::Saved(slug) => saved.iter().any(|(current, _)| current == slug),
                    _ => true,
                });
                p.saved_images.retain(|id, _| match id {
                    crate::light_render::SurfaceId::Saved(slug) => saved.iter().any(|(current, _)| current == slug),
                    _ => false,
                });
                p.saved = saved;
                p.desired.layout_generation = p.desired.layout_generation.wrapping_add(1);
                rebuild_preview_tiles(&mut p);
            }
            Err(e) => eprintln!("neuron: saved lighting catalog unavailable ({e})"),
            _ => {}
        }
    });
    UI_SHARED.with(|s| { if let Some(sh) = s.borrow().as_ref() { request_light_render(app, sh); } });
}

fn poll_saved_effects(app: &AppWindow, _sh: &SharedRt, force: bool) {
    let due = LIGHT_PREVIEW.with(|p| {
        let mut p = p.borrow_mut();
        if !force && (p.catalog_pending || p.last_catalog_check.is_some_and(|t| t.elapsed().as_secs() < 2)) { return false; }
        p.catalog_pending = true;
        p.last_catalog_check = Some(std::time::Instant::now());
        true
    });
    if !due { return; }
    let weak = app.as_weak();
    let accepted = crate::light_metadata::submit(
        || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(crate::light_metadata::catalog))
                .unwrap_or_else(|_| Err("saved lighting catalog check failed unexpectedly".into()))
        },
        move |result| {
            let Some(app) = weak.upgrade() else { return; };
            install_saved_catalog(&app, result);
        },
    );
    if let Err(e) = accepted {
        LIGHT_PREVIEW.with(|p| p.borrow_mut().catalog_pending = false);
        eprintln!("neuron: saved lighting catalog request failed ({e})");
    }
}

/// Complete frames are diffed against acknowledged UI state, never unpresented worker history.
pub(crate) fn publish_light_frames() {
    let started = std::time::Instant::now();
    let frames = crate::light_render::take_completed();
    let Some(app) = UI.get().and_then(slint::Weak::upgrade) else { return; };
    let acknowledged = apply_light_frames(&app, frames);
    crate::light_render::record_publication(started.elapsed(), acknowledged);
}

fn apply_light_frames(app: &AppWindow, frames: Vec<crate::light_render::CompletedFrame>) -> Option<std::time::Instant> {
    let _timing = crate::ui_prof::Scope::new("light_publish");
    let st = app.global::<State>();
    let live_owner = UI_SHARED.with(|s| s.borrow().as_ref().is_some_and(|sh| {
        let s = sh.borrow(); s.rt.animating(s.rt.selected_pid, &s.rt.selected_unit)
    }));
    let mut acknowledged: Option<std::time::Instant> = None;
    LIGHT_PREVIEW.with(|p| {
        let mut p = p.borrow_mut();
        let mut inserted_saved = false;
        for frame in frames {
            if !p.desired.active || frame.target != p.desired.target { continue; }
            if let crate::light_render::SurfaceId::ParamOption(ref key, opt_idx) = frame.id {
                if frame.dims != crate::light_render::PARAM_PREVIEW_DIMS
                    || frame.content_rev != p.desired.content_rev
                    || !p.desired.param_previews.iter().any(|pv| pv.id == frame.id) {
                    continue;
                }
                acknowledged = Some(acknowledged.map_or(frame.requested, |old| old.max(frame.requested)));
                if p.last_rgb.get(&frame.id).is_some_and(|rgb| std::sync::Arc::ptr_eq(rgb, &frame.rgb) || **rgb == *frame.rgb) { continue; }
                let params = st.get_light_params();
                let mut shown = false;
                if let (Some(row), Some(buffer)) = (
                    (0..params.row_count()).find_map(|i| params.row_data(i).filter(|r| r.key.as_str() == key.as_str())),
                    frame.overlay,
                ) {
                    if let Some(model) = row.previews.as_any().downcast_ref::<VecModel<Image>>() {
                        if opt_idx < model.row_count() {
                            model.set_row_data(opt_idx, Image::from_rgba8_premultiplied(buffer));
                            shown = true;
                        }
                    }
                }
                // only a frame that reached the screen counts as shown; any other is drawn next time
                if shown {
                    p.last_rgb.insert(frame.id, frame.rgb);
                }
                continue;
            }
            if frame.dims != p.desired.dims { continue; }
            let hero = frame.id == crate::light_render::SurfaceId::Hero;
            let tile_pos = if hero {
                if live_owner || !p.desired.hero || st.get_light_brush_on() || frame.content_rev != p.desired.content_rev
                    || stacksense::previewing() { continue; }
                None
            } else {
                let Some(tile) = p.desired.tiles.iter().find(|t| t.id == frame.id) else { continue; };
                // The tile is re-resolved by id above and demand is checked now, so a frame rendered under an
                // older layout generation (every scroll bumps it) still lands on the right row.
                if frame.content_rev != p.desired.content_rev || !p.desired.demand[tile.shelf].warm(tile.row) && !p.desired.demand[tile.shelf].visible(tile.row) { continue; }
                Some((tile.shelf, tile.row))
            };
            acknowledged = Some(acknowledged.map_or(frame.requested, |old| old.max(frame.requested)));
            if p.last_rgb.get(&frame.id).is_some_and(|rgb| std::sync::Arc::ptr_eq(rgb, &frame.rgb) || **rgb == *frame.rgb) { continue; }
            if hero {
                update_grid_model(&st, frame.rgb.iter().map(|c| grid_display(c.r, c.g, c.b)).collect());
            } else if let Some((shelf, row)) = tile_pos {
                let model = match shelf {
                    0 => st.get_light_swatches(), 1 => st.get_light_input_swatches(),
                    2 => st.get_light_data_swatches(), _ => st.get_light_user_swatches(),
                };
                if let (Some(model), Some(buffer)) = (model.as_any().downcast_ref::<VecModel<Image>>(), frame.swatch) {
                    if row < model.row_count() {
                        if matches!(frame.id, crate::light_render::SurfaceId::Saved(_)) {
                            p.saved_images.insert(frame.id.clone(), (buffer.as_slice().len() * 3, std::time::Instant::now()));
                            inserted_saved = true;
                        }
                        model.set_row_data(row, Image::from_rgb8(buffer));
                    }
                }
            }
            p.last_rgb.insert(frame.id, frame.rgb);
        }
        if inserted_saved {
            evict_saved_images(&st, &mut p);
        }
    });
    acknowledged
}

#[cfg(test)]
pub(crate) fn apply_preview_test_frames(app: &AppWindow, desired: &crate::light_render::DesiredSurfaceState, frames: Vec<crate::light_render::CompletedFrame>) {
    LIGHT_PREVIEW.with(|preview| preview.borrow_mut().desired = desired.clone());
    let _ = apply_light_frames(app, frames);
}

/// Release dormant image references once the saved-thumbnail cache exceeds its budget.
fn evict_saved_images(st: &State, preview: &mut LightPreview) {
    while preview.saved_images.len() > 128 || preview.saved_images.values().map(|(bytes, _)| bytes).sum::<usize>() > 8 * 1024 * 1024 {
        let oldest = preview.saved_images.iter().filter(|(id, _)| {
            preview.desired.tiles.iter().find(|tile| tile.id == **id).is_none_or(|tile|
                !preview.desired.demand[tile.shelf].visible(tile.row) && !preview.desired.demand[tile.shelf].warm(tile.row))
        }).min_by_key(|(_, (_, used))| used).map(|(id, _)| id.clone());
        let Some(id) = oldest else { break; };
        preview.saved_images.remove(&id);
        preview.last_rgb.remove(&id);
        crate::light_render::invalidate_thumbnail(id.clone());
        if let Some(tile) = preview.desired.tiles.iter().find(|tile| tile.id == id) {
            let images = st.get_light_user_swatches();
            if let Some(model) = images.as_any().downcast_ref::<VecModel<Image>>() {
                if tile.row < model.row_count() { model.set_row_data(tile.row, Image::default()); }
            }
        }
    }
}

/// What a saved effect's tile says it is, in plain words: how many layers it stacks, naming the presets
/// behind them so a multi-layer look reads as recognisable ("heat + comet"). Derived on read from the
/// saved layers, never a second stored description that could drift from the stack it describes.
pub(crate) fn layers_blurb(layers: &[neuron::pattern::LayerDef]) -> String {
    if layers.is_empty() {
        return "no layers".into();
    }
    let names: Vec<&str> = layers
        .iter()
        .map(|l| neuron::pattern::slug_for_layer(l).unwrap_or(l.pattern.as_str()))
        .collect();
    if names.len() == 1 {
        format!("1 layer · {}", names[0])
    } else {
        format!("{} layers · {}", names.len(), names.join(" + "))
    }
}

/// A saved effect's blurb: the stack it holds, then its tags when it has any. An untagged effect reads
/// as the bare stack description — no empty "·" tail for a fact the author never stated.
pub(crate) fn user_effect_blurb(stack: &str, tags: &[String]) -> String {
    let tags: Vec<&str> = tags.iter().map(String::as_str).filter(|t| !t.is_empty()).collect();
    if tags.is_empty() {
        stack.to_string()
    } else {
        format!("{stack} · {}", tags.join(" "))
    }
}

/// Build the `EffectParam` controls for a layer from its PATTERN's declared schema, filling each row's
/// live value from the layer's param bag. Patterns carry NO colour params (colour is the Spectrum), so
/// the colour kind never appears — the SPECTRUM editor is the colour authority.
fn params_for(def: &neuron::pattern::LayerDef) -> Vec<EffectParam> {
    use neuron::effects::ParamKind;
    let mut out = Vec::new();
    let no_opts = ModelRc::default;
    let all_params = neuron::pattern::pattern_params(&def.pattern);
    for p in &all_params {
        // conditional visibility (schema-driven, transitive): a knob gated on another knob
        // (e.g. `peaks` on `mode` = eq/mirror, which is itself gated on `source` = speakers/mic)
        // is simply not rendered when any ancestor gate fails.
        if !param_visible(p, &all_params, &def.params) {
            continue;
        }
        match p.kind {
            ParamKind::Color => {} // patterns never declare colour (it lives in the spectrum)
            ParamKind::Range { min, max, default } => out.push(EffectParam {
                key: p.key.into(),
                label: p.label.into(),
                kind: "range".into(),
                fval: def.params.f32(p.key, default),
                fmin: min,
                fmax: max,
                options: no_opts(),
                previews: ModelRc::default(),
                ival: 0,
                hex: "".into(),
                col: slint::Color::default(),
                bval: false,
            }),
            ParamKind::Enum { options, default } => {
                let opts: Vec<SharedString> = options.iter().map(|o| (*o).into()).collect();
                let count = opts.len();
                out.push(EffectParam {
                    key: p.key.into(),
                    label: p.label.into(),
                    kind: "enum".into(),
                    fval: 0.0,
                    fmin: 0.0,
                    fmax: 0.0,
                    options: ModelRc::new(VecModel::from(opts)),
                    previews: ModelRc::new(VecModel::from(vec![Image::default(); count])),
                    ival: i32::from(def.params.u8(p.key, default)),
                    hex: "".into(),
                    col: slint::Color::default(),
                    bval: false,
                });
            }
            ParamKind::Toggle { default } => out.push(EffectParam {
                key: p.key.into(),
                label: p.label.into(),
                kind: "toggle".into(),
                fval: 0.0,
                fmin: 0.0,
                fmax: 0.0,
                options: no_opts(),
                previews: ModelRc::default(),
                ival: 0,
                hex: "".into(),
                col: slint::Color::default(),
                bval: def.params.bool(p.key, default),
            }),
        }
    }
    out
}

/// The tile slug to highlight + keep the inspector open for: the preset the active layer EXACTLY
/// matches, else the first preset using the layer's pattern (so a customised layer still shows a
/// representative tile and the inspector stays open — `light-effect` must stay non-empty).
fn tile_slug_for_layer(def: &neuron::pattern::LayerDef) -> &'static str {
    // a hand-painted frame is its OWN thing — no representative preset tile (it's reached via the brush,
    // not the gallery). Keep `light-effect` non-empty with a dedicated sentinel so the inspector + PAINT
    // tools stay open, instead of mis-highlighting an unrelated preset (the fallthrough would pick "static").
    if def.pattern == "custom" {
        return "custom";
    }
    neuron::pattern::slug_for_layer(def).unwrap_or_else(|| {
        neuron::pattern::presets()
            .into_iter()
            .find(|p| p.pattern == def.pattern)
            .map_or("static", |p| p.slug)
    })
}

/// A layer's DISPLAY NAME for the STACK selector — the preset label behind it (e.g. "Vitals",
/// "Breathing", "Heat"), so each stack cell is identifiable (the vitals readout included). Falls back to
/// the pattern's own label, then its raw key. A hand-painted frame reads as "Painted".
fn layer_label(def: &neuron::pattern::LayerDef) -> String {
    if def.pattern == "custom" {
        return "Painted".into();
    }
    let slug = tile_slug_for_layer(def);
    neuron::pattern::presets()
        .into_iter()
        .find(|p| p.slug == slug)
        .map(|p| p.label.to_string())
        .or_else(|| neuron::pattern::pattern_def(&def.pattern).map(|d| d.label.to_string()))
        .unwrap_or_else(|| def.pattern.clone())
}

/// The EFFECT header's painted name, one string per character (Slint cannot split a string, so the
/// glue does) — capped because a per-character row cannot `overflow: elide` the way a single Text can.
fn effect_name_chars(label: &str) -> Vec<SharedString> {
    const MAX_CHARS: usize = 24;
    let capped = if label.chars().count() > MAX_CHARS {
        label.chars().take(MAX_CHARS).chain(std::iter::once('…')).collect::<String>()
    } else {
        label.to_string()
    };
    capped.chars().map(|c| SharedString::from(c.to_string())).collect()
}

/// Project the SELECTED layer's PLACEMENT into the State surface: the honest badge (`light-place-label`
/// + `light-layer-placed`) and the render's persistent outline corners (`light-place-r0..c1`, inclusive
/// grid cells; -1 = full board). An empty region reads as the whole board (no outline); a sub-region's
/// bounding box drives the badge size + the outline corners.
fn project_placement(app: &AppWindow, region: &[u32], rows: u8, cols: u8) {
    let st = app.global::<State>();
    if region.is_empty() {
        st.set_light_layer_placed(false);
        st.set_light_place_label("full board".into());
        st.set_light_place_r0(-1);
        st.set_light_place_c0(-1);
        st.set_light_place_r1(-1);
        st.set_light_place_c1(-1);
        return;
    }
    let b = neuron::pattern::Bounds::from_region(region, rows, cols);
    st.set_light_layer_placed(true);
    st.set_light_place_label(format!("{}×{} block", b.rows, b.cols).into());
    st.set_light_place_r0(i32::from(b.row0));
    st.set_light_place_c0(i32::from(b.col0));
    st.set_light_place_r1(i32::from(b.row0) + i32::from(b.rows) - 1);
    st.set_light_place_c1(i32::from(b.col0) + i32::from(b.cols) - 1);
}

/// Project the layer stack into the unified surface: the active tile slug (the selected layer), the
/// auto-rendered PATTERN param model, the stack size, and the SPECTRUM editor surface. A full-colour
/// pattern (Screen / custom / the vitals readout) reports no spectrum (honest: nothing to edit).
fn refresh_light_unified(app: &AppWindow, sh: &SharedRt) {
    let _timing = crate::ui_prof::Scope::new("light_editor");
    let st = app.global::<State>();
    let (grows, gcols) = ui_grid_dims(&st);
    let (defs, sel, active_frame) = {
        let s = sh.borrow();
        (s.light_layers.clone(), s.selected_layer, s.active_frame)
    };
    request_light_render(app, sh);
    let empty_params = || ModelRc::new(VecModel::from(Vec::<EffectParam>::new()));
    if defs.is_empty() {
        st.set_light_effect("".into());
        st.set_light_params(empty_params());
        st.set_light_has_spectrum(false);
        st.set_light_is_readout(false); // no selection → not a readout (the RATE control always applies now)
        st.set_light_stack_count(0);
        st.set_light_stack_rows(ModelRc::new(VecModel::from(Vec::<LightingStackRow>::new())));
        stacksense::refresh(app, sh);
        st.set_light_stack_labels(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        project_placement(app, &[], 0, 0); // no layer → full-board readout, no outline
        clear_spectrum_surface(app);
        return;
    }
    let sel = sel.min(defs.len() - 1);
    let active = &defs[sel];
    st.set_light_layer_blend(match active.blend {
        neuron::effects::Blend::Normal => 0, neuron::effects::Blend::Screen => 1,
        neuron::effects::Blend::Add => 2, neuron::effects::Blend::Multiply => 3, neuron::effects::Blend::Cut => 4,
    });
    st.set_light_layer_opacity(active.opacity * 100.0);
    update_value_model(st.get_light_stack_rows(), stacksense::rows(&defs), |model| st.set_light_stack_rows(model));
    st.set_light_effect(tile_slug_for_layer(active).into());
    // the selected layer's honesty flag: a READOUT (vitals) is a live device gauge, not a tunable light
    // show — the inspector swaps the tunable-effect knobs for a short "what this is" note. Registry-driven
    // (no pattern-key string-matching); an empty stack has no selection, so it's false in the branch above.
    st.set_light_is_readout(neuron::pattern::pattern_is_readout(&active.pattern));
    let param_target = LIGHT_PREVIEW.with(|preview| {
        let preview = preview.borrow();
        preview.desired.layers.get(sel).and_then(|layer| layer.id).map(|id| (preview.desired.target.clone(), id))
    });
    update_param_model(&st, params_for(active), param_target);
    st.set_light_stack_count(defs.len() as i32);
    // STACK selector labels — each layer's display name (bottom→top) so the strip reads as its effects /
    // readouts and the user can SEE + pick which layer to place (the vitals readout included).
    let labels: Vec<SharedString> = defs.iter().map(|d| layer_label(d).into()).collect();
    update_value_model(st.get_light_stack_labels(), labels, |model| st.set_light_stack_labels(model));
    // the SELECTED layer's placement — the honest badge (`light-place-label`) + the render's persistent
    // outline corners. An empty region reads as the whole board; a sub-rect drives the outline.
    project_placement(app, &active.region, grows, gcols);
    // the SPECTRUM editor — capability-driven (registry `has_spectrum`), so the full-colour patterns
    // (Screen/Ambient, a hand-painted `custom` frame, the vitals readout) that own their pixels directly
    // hide the ramp editor, and every scalar pattern shows it — no app-side pattern-key string-matching.
    let has_spectrum = neuron::pattern::pattern_has_spectrum(&active.pattern);
    st.set_light_has_spectrum(has_spectrum);
    if has_spectrum {
        // the EFFECT header wears the applied palette too: the layer's name per character, painted
        // from the same ramp as the spectrum line's palette name (one instrument, two callers).
        update_value_model(st.get_light_effect_chars(), effect_name_chars(&layer_label(active)), |model| st.set_light_effect_chars(model));
        project_spectrum(app, &active.spectrum, active_frame);
    } else {
        clear_spectrum_surface(app);
    }
    // last, so a reading that lands at once (tests read inline) projects over the rows above
    stacksense::refresh(app, sh);
}

/// Clear the spectrum-editor surface (no stops / no sequence) — used for data + full-colour Screen layers.
fn clear_spectrum_surface(app: &AppWindow) {
    SPECTRUM_PROJECTION.with(|cache| *cache.borrow_mut() = None);
    let st = app.global::<State>();
    if st.get_light_stops().row_count() > 0 {
        st.set_light_stops(ModelRc::new(VecModel::from(Vec::<SpectrumStop>::new())));
    }
    if st.get_light_seq().row_count() > 0 {
        st.set_light_seq(ModelRc::new(VecModel::from(Vec::<SpectrumFrame>::new())));
    }
    st.set_light_active_frame(0);
    st.set_light_motion("hold".into());
    st.set_light_interp("rgb".into());
    if st.get_light_name_chars().row_count() > 0 {
        st.set_light_name_chars(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    }
    // the ramp and header chars too: a stale gradient would paint the next header in the PREVIOUS
    // effect's colours once this layer's name falls back to plain ink
    if st.get_light_name_ramp().row_count() > 0 {
        st.set_light_name_ramp(ModelRc::new(VecModel::from(Vec::<slint::Color>::new())));
    }
    if st.get_light_effect_chars().row_count() > 0 {
        st.set_light_effect_chars(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    }
}

thread_local! {
    static SPECTRUM_PROJECTION: RefCell<Option<(neuron::spectrum::Spectrum, usize, ModelRc<SpectrumFrame>)>> = const { RefCell::new(None) };
}

/// Project a spectrum into the State spectrum-editor surface: the ACTIVE frame's palette stops +
/// motion, plus the whole sequence (timeline chips), the loop policy, and the scrubber index.
fn project_spectrum(app: &AppWindow, sp: &neuron::spectrum::Spectrum, active_frame: usize) {
    use neuron::spectrum::Motion;
    let st = app.global::<State>();
    if SPECTRUM_PROJECTION.with(|cache| cache.borrow().as_ref().is_some_and(|(old, frame, model)|
        old == sp && *frame == active_frame && *model == st.get_light_seq())) { return; }
    let previous = SPECTRUM_PROJECTION.with(|cache| cache.borrow().clone());
    // A Spectrum always carries ≥1 frame (every constructor guarantees it), but guard the index for
    // REAL instead of leaning on a `.max(1)` that quietly wouldn't protect `seq[fr]` if that invariant
    // ever broke: clamp, then `get` — an empty seq clears the surface rather than panicking.
    let fr = active_frame.min(sp.seq.len().saturating_sub(1));
    let Some(frame) = sp.seq.get(fr) else {
        clear_spectrum_surface(app);
        return;
    };
    let palette = &frame.palette;
    // gradient strip — the active frame's stops
    let stops: Vec<SpectrumStop> = palette
        .stops
        .iter()
        .enumerate()
        .map(|(i, s)| SpectrumStop {
            idx: i as i32,
            hex: s.col.to_hex().to_lowercase().into(),
            col: rgb_to_color(s.col),
            at: s.at,
        })
        .collect();
    update_value_model(st.get_light_stops(), stops, |model| st.set_light_stops(model));
    // motion row
    let (kind, speed, depth, chaos) = match palette.motion {
        Motion::Hold => ("hold", 1.0, 0.5, 0.5),
        Motion::Drift { speed } => ("drift", speed, 0.5, 0.5),
        Motion::Cycle { speed } => ("cycle", speed, 0.5, 0.5),
        Motion::Breathe { speed, depth } => ("breathe", speed, depth, 0.5),
        Motion::Flow { speed, chaos } => ("flow", speed, 0.5, chaos),
    };
    st.set_light_motion(kind.into());
    st.set_light_motion_speed(speed.abs());
    st.set_light_motion_reversed(speed.is_sign_negative());
    st.set_light_motion_depth(depth);
    st.set_light_motion_chaos(chaos);
    // gradient interpolation space (rgb default | hsv perceptual)
    st.set_light_interp(palette.interp.as_str().into());
    // the palette's name, drawn in the palette: one string per char + the palette sampled forward then
    // back (a seamless loop for the hover flow)
    update_value_model(st.get_light_name_chars(),
        neuron::spectrum::palette_name(palette).chars().map(|c| SharedString::from(c.to_string())).collect::<Vec<_>>(),
        |model| st.set_light_name_chars(model));
    const RAMP: usize = 24;
    // a letter is lifted to at least this OKLab lightness, its hue kept: a navy stop drawn as is
    // would be all but invisible on the dark ground (about 5:1 against it from here)
    const READABLE: f32 = 0.62;
    let ramp: Vec<slint::Color> = (0..RAMP)
        .chain((0..RAMP).rev())
        .map(|j| {
            let mut lch = neuron::assist::Lch::of(palette.sample(j as f32 / (RAMP - 1) as f32));
            if lch.l < READABLE {
                lch.l = READABLE;
                lch.c = lch.c.min(neuron::assist::Lch::max_chroma(READABLE, lch.h));
            }
            let c = lch.rgb();
            slint::Color::from_rgb_u8(c.r, c.g, c.b)
        })
        .collect();
    update_value_model(st.get_light_name_ramp(), ramp, |model| st.set_light_name_ramp(model));
    // timeline — one chip per frame (a live strip of its palette)
    let seq: Vec<SpectrumFrame> = sp
        .seq
        .iter()
        .enumerate()
        .map(|(i, f)| SpectrumFrame {
            idx: i as i32,
            hold: f.hold,
            fade: f.fade,
            ease: f.ease.as_str().into(),
            swatch: previous.as_ref().filter(|(old, _, model)| *model == st.get_light_seq()
                && old.seq.get(i).is_some_and(|old_frame| old_frame.palette == f.palette))
                .and_then(|(_, _, model)| model.row_data(i)).map_or_else(|| palette_strip_image(&f.palette), |row| row.swatch),
        })
        .collect();
    update_value_model(st.get_light_seq(), seq, |model| st.set_light_seq(model));
    st.set_light_active_frame(fr as i32);
    st.set_light_loop(sp.play.as_str().into());
    SPECTRUM_PROJECTION.with(|cache| *cache.borrow_mut() = Some((sp.clone(), active_frame, st.get_light_seq())));
}

thread_local! {
    /// The pairing (index into `pairings_for(slug)`) a `pick-pair` is applying, read once by the
    /// `pick-tile` it triggers.
    static PAIR_PICK: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Per-effect suggestion chips, built once so a tile's row rewrite reuses the same model.
    static PAIR_CHIPS: std::cell::RefCell<std::collections::HashMap<&'static str, ModelRc<PairChip>>> = RefCell::default();
}

/// The suggested-gradient chips for an effect slug (empty model when it has none).
fn pair_chips(slug: &'static str) -> ModelRc<PairChip> {
    PAIR_CHIPS.with(|c| {
        c.borrow_mut()
            .entry(slug)
            .or_insert_with(|| {
                let chips: Vec<PairChip> = neuron::pairing::pairings_for(slug)
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, p)| {
                        let pal = neuron::spectrum::gradient_preset(p.gradient)?;
                        Some(PairChip { name: p.label().into(), swatch: palette_strip_image(&pal), pair: i as i32 })
                    })
                    .collect();
                ModelRc::new(VecModel::from(chips))
            })
            .clone()
    })
}

/// The longest name among a tile's pairing chips: the pill is sized for it so no name is cut short.
pub(crate) fn widest_pair(pairs: &ModelRc<PairChip>) -> slint::SharedString {
    use slint::Model;
    pairs.iter().map(|p| p.name).max_by_key(|name| name.chars().count()).unwrap_or_default()
}

pub(crate) mod colorsense;
pub(crate) mod library;
pub(crate) mod stacksense;

fn selected_layer_pattern(sh: &SharedRt) -> String {
    let s = sh.borrow();
    s.light_layers.get(s.selected_layer).map(|l| l.pattern.clone()).unwrap_or_default()
}

/// The effect's shipped look: its preset's palette, else its pattern's default.
fn default_palette_for(slug: &str) -> Option<neuron::spectrum::Palette> {
    let spectrum = neuron::pattern::preset_by_slug(slug)
        .map(|p| (p.spectrum)())
        .or_else(|| neuron::pattern::default_spectrum(slug))?;
    spectrum.seq.into_iter().next().map(|f| f.palette)
}

/// Reserve the selected effect's default look as the LAST chip of its row (a solid ends the colour
/// row, a gradient the gradient row); the generic chips never move. Only rebuilds when the selected
/// effect changes, so hover state on the chips survives edits.
fn refresh_default_chip(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    let slug = selected_layer_pattern(sh);
    if st.get_default_chip_key() == slug.as_str() { return; }
    let Some(pal) = default_palette_for(&slug) else {
        st.set_default_chip_key("".into());
        return;
    };
    let solid = pal.stops.windows(2).all(|w| w[0].col == w[1].col);
    if let Some(first) = pal.stops.first() {
        st.set_default_chip_col(slint::Color::from_rgb_u8(first.col.r, first.col.g, first.col.b));
    }
    st.set_default_chip_swatch(palette_strip_image(&pal));
    st.set_default_chip_solid(solid);
    st.set_default_chip_key(slug.as_str().into());
}

/// Render a small horizontal strip of a palette (the timeline frame chip) — samples the gradient across
/// the width so a frame reads as its colour program at a glance.
fn palette_strip_image(palette: &neuron::spectrum::Palette) -> Image {
    let (w, h) = (96usize, 14usize);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    {
        let px = buf.make_mut_slice();
        for x in 0..w {
            let u = if w > 1 { x as f32 / (w as f32 - 1.0) } else { 0.0 };
            let c = palette.sample(u);
            for y in 0..h {
                px[y * w + x] = Rgba8Pixel { r: c.r, g: c.g, b: c.b, a: 255 };
            }
        }
    }
    Image::from_rgba8(buf)
}

/// Mutate the active layer's spectrum (the closure also gets the clamped active-frame index), then
/// bump the revision + re-project + persist through the one chokepoint.
fn edit_active_spectrum(
    app: &AppWindow,
    sh: &SharedRt,
    f: impl FnOnce(&mut neuron::spectrum::Spectrum, usize),
) {
    {
        let mut s = sh.borrow_mut();
        let sel = s.selected_layer;
        let fr = s.active_frame;
        if let Some(d) = s.light_layers.get_mut(sel) {
            let fr = fr.min(d.spectrum.seq.len().saturating_sub(1));
            f(&mut d.spectrum, fr);
        }
        s.layers_rev += 1;
    }
    refresh_layers(app, sh);
}

/// Mutate the active layer's ACTIVE-FRAME palette (the gradient strip / motion editors).
fn edit_active_palette(app: &AppWindow, sh: &SharedRt, f: impl FnOnce(&mut neuron::spectrum::Palette)) {
    edit_active_spectrum(app, sh, |sp, fr| {
        if let Some(frame) = sp.seq.get_mut(fr) {
            f(&mut frame.palette);
        }
    });
}

/// Rebuild the active palette's Motion from the State motion knobs (kind/speed/depth/chaos) so a
/// motion-kind switch keeps the other knobs.
fn rebuild_motion(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    let kind = st.get_light_motion().to_string();
    let speed = if st.get_light_motion_reversed() { -st.get_light_motion_speed() } else { st.get_light_motion_speed() };
    let depth = st.get_light_motion_depth();
    let chaos = st.get_light_motion_chaos();
    edit_active_palette(app, sh, |pal| {
        pal.motion = neuron::spectrum::Motion::from_parts(&kind, speed, Some(depth), Some(chaos));
    });
}

pub fn init_grid(app: &AppWindow, sh: &SharedRt) {
    let (rows, cols) = sh.borrow().rt.grid_dims();
    let kind = sh.borrow().rt.grid_kind();
    let n = rows as usize * cols as usize;
    let px: Vec<slint::Color> = vec![GRID_OFF; n];
    let st = app.global::<State>();
    st.set_grid_rows(i32::from(rows));
    st.set_grid_cols(i32::from(cols));
    st.set_grid_kind(kind.into());
    st.set_grid_px(ModelRc::new(VecModel::from(px)));
    // seed the streamed-effect fps from the selected device's protocol default (30 for both — the
    // legacy-6 folklore was falsified by the live wire probe) and flag legacy so the page shows its
    // protocol note. The shared atomic is what a running stream reads each frame; the property
    // drives the slider + preview. The data/vitals surface ignores this — it paints on-demand, not
    // through the streamer.
    let (fps, legacy) = sh.borrow().rt.light_fps_default().unwrap_or((30, false));
    sh.borrow()
        .rt
        .light_fps
        .store(fps, std::sync::atomic::Ordering::Relaxed);
    st.set_light_fps(fps as f32);
    st.set_light_fps_legacy(legacy);
    // seed the tile grid so the live previews appear the moment a lit device is selected (the page's
    // ~90ms timer keeps them animating after that).
    init_light_tile_metadata(app, sh);
    refresh_user_effect_tiles(app, sh);
    refresh_light_unified(app, sh);
}

/// Render an activation phrase as instrument symbols for the rhythm readout:
/// ● tap · ▬ hold · ↔ appended to a pure-tap (toggle) phrase. (↔ not ⇄: Consolas renders ↔, the
/// double-bar arrow tofus.)
fn phrase_symbols(pattern: &str) -> String {
    let phrase =
        neuron::feel::Phrase::parse(pattern).unwrap_or_else(|_| neuron::feel::Phrase::hold());
    let mut out: Vec<&str> = phrase
        .0
        .iter()
        .map(|s| match s {
            neuron::feel::Sym::Tap => "●",
            neuron::feel::Sym::Hold => "▬",
        })
        .collect();
    if !phrase.ends_in_hold() {
        out.push("↔");
    }
    out.join(" ")
}

/// Push an activation pattern into all its view properties (the raw string, the symbol readout,
/// and the engine's own tap count for that phrase). `weave-taps` is derived the SAME way the
/// engine derives it in `CastConfig::mode_slots` (`phrase().taps_then_hold().unwrap_or(0)`) so a
/// non-hold-terminated phrase (e.g. "tap tap") reports 0, exactly like the engine — never the
/// `SplitToggle`'s preset INDEX, which only coincidentally lines up for presets 0/1/2.
fn sync_activation_view(st: &State, pattern: &str) {
    st.set_activation_pattern(pattern.into());
    st.set_activation_display(phrase_symbols(pattern).into());
    let phrase =
        neuron::feel::Phrase::parse(pattern).unwrap_or_else(|_| neuron::feel::Phrase::hold());
    st.set_weave_taps(i32::from(phrase.taps_then_hold().unwrap_or(0)));
}

/// Set true to ABORT an in-flight weave capture (glyph recorder or radial preview) — the capture
/// loop polls it like ESC. The record button's toggle raises it to stop a stuck stroke; each fresh
/// capture lowers it before starting. Global because there is only ever one capture in flight.
static CANCEL_CAPTURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Monotonic capture generation — bumped (on the UI thread) each time a capture claims the UI flags.
/// `run_guarded`'s RAII cleanup only clears the flags when its generation is still the latest, so an
/// OLD worker's deferred cleanup can't clobber a NEWER capture that started right after it.
static CAPTURE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The ONE weave capture path — used by BOTH the glyph recorder and the radial preview, so the
/// overlay behaves byte-for-byte identically for either facet of spellweaving (the only difference
/// is the [`crate::overlay::WeaveMode`] passed in). Waits for the configured activation RHYTHM,
/// spawns the live sigil, streams the accumulated stroke, flares/fizzles on release per
/// `recognized`, and returns the captured path. The sigil's fade-out is DETACHED so the return is
/// immediate — spamming weaves re-arms within one poll tick, never gated on an animation.
/// Blocking — call it on a worker thread.
///
/// CANCEL: the capture polls [`CANCEL_CAPTURE`] every tick (same path as ESC), so the record button
/// can stop an in-flight (or wedged) stroke by setting it — see [`record_gesture`]'s toggle.
fn weave_capture(
    trigger: neuron::controls::ControlRef,
    phrase: &neuron::feel::Phrase,
    feel: &neuron::feel::FeelConfig,
    mode: crate::overlay::WeaveMode,
    mut on_pts: impl FnMut(&[neuron::glyph::C]),
    recognized: impl Fn(&[neuron::glyph::C]) -> bool,
) -> Vec<neuron::glyph::C> {
    // the editor owns the trigger for this weave: any pending beacon stands down until we're done
    // (one press must never feed both this capture and an ask's answer wheel).
    let _editor = crate::beacon::EditorWeave::engage();
    let overlay = crate::overlay::SpellOverlay::spawn();
    overlay.begin(mode);
    let path = neuron::glyph::capture_phrase_until(
        trigger,
        phrase,
        feel,
        600,
        &|| CANCEL_CAPTURE.load(std::sync::atomic::Ordering::Relaxed),
        |pts| {
            let rel: Vec<(f32, f32)> = pts.iter().map(|c| (c.re as f32, c.im as f32)).collect();
            overlay.push(rel);
            on_pts(pts);
        },
    );
    overlay.recognized(recognized(&path));
    overlay.end();
    // let the sigil fade on its own time — the capture (and the user's next weave) doesn't wait.
    // fire-and-forget: `overlay` is dropped INSIDE the closure, so a spawn refusal drops it
    // (and fades it) immediately instead of leaking — nothing else to report.
    #[cfg(windows)]
    crate::worker::spawn_detached("neuron-glue-fade", move || {
        std::thread::sleep(std::time::Duration::from_millis(350));
        drop(overlay);
    });
    path
}

/// First free auto-name for a new glyph. After deletes, `len+1` can collide with a survivor and
/// upsert would silently OVERWRITE that template — scan for the first unused index instead.
fn free_glyph_name(vault: &neuron::gesture::Vault) -> String {
    for i in 1..=vault.templates.len() {
        let name = format!("glyph_{i}");
        if !vault.templates.iter().any(|t| t.name == name) {
            return name;
        }
    }
    format!("glyph_{}", vault.templates.len() + 1)
}

/// The armor EVERY GUI capture worker runs inside — the resilience the live cast-weave already has
/// (beacon.rs:272 wraps its cycle the same way). It makes a stranded "recording" state structurally
/// impossible, so no capture worker can ever leave the UI wedged:
///
///   1. RAII cleanup via [`crate::worker::spawn_guarded`]: the release (clearing
///      `capturing-gesture` / `rich-capturing` / `gesture-predict`) runs on EVERY exit of `body` —
///      normal return, early return, panic (Drop runs during unwind; the crate is deliberately
///      `panic = "unwind"`, see the root Cargo.toml) — AND on a spawn failure (OS thread exhaustion),
///      since the guard travels inside the very closure `Builder::spawn` would otherwise drop
///      silently. The flags become a CONSEQUENCE of this call's lifetime, not a bool someone must
///      remember to reset on each path.
///   2. Panic containment. A panic in `body` is caught, traced to the flight log (so it localizes like
///      every other weave event), and surfaced as a friendly status instead of silently killing the
///      worker thread.
///
/// `name` is the worker's thread name; `w` is the UI handle for the release-cleanup + the failure
/// status; `body` is the worker's real work (capture → analyze → save → status), which owns its own
/// weak(s) for the happy-path UI posts. Which status line a capture worker's panic message lands in —
/// so a radial-wheel failure surfaces by the wheel (`radial-status`), not in the glyph panel
/// (`gesture-status`) the user wasn't looking at.
#[derive(Clone, Copy)]
enum CaptureChannel {
    Gesture,
    Radial,
}

fn run_guarded(
    name: &str,
    w: slint::Weak<AppWindow>,
    channel: CaptureChannel,
    generation: u64,
    body: impl FnOnce() + Send + 'static,
) {
    let release_w = w.clone();
    crate::worker::spawn_guarded(
        name,
        move || {
            let _ = slint::invoke_from_event_loop(move || {
                // GENERATION GUARD: only clear if THIS capture is still the latest. A newer capture
                // that started right after us (the cancel-then-restart race: a sync cancel frees the
                // flag, the next capture claims it) already owns these flags, and our stale deferred
                // cleanup must not flip it back to not-capturing. The bump (entry point) and this
                // check both run on the UI thread, so the event loop serializes them either way.
                if CAPTURE_GEN.load(std::sync::atomic::Ordering::SeqCst) != generation {
                    return;
                }
                if let Some(app) = release_w.upgrade() {
                    let st = app.global::<State>();
                    st.set_capturing_gesture(false);
                    st.set_rich_capturing(false);
                    st.set_gesture_predict("".into());
                }
            });
        },
        move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_err() {
                crate::flight::trace("weave", "GUI capture worker panicked \u{2014} recovered", 0);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = w.upgrade() {
                        let st = app.global::<State>();
                        let msg: slint::SharedString =
                            "capture hiccup \u{2014} nothing saved, try again".into();
                        match channel {
                            CaptureChannel::Gesture => st.set_gesture_status(msg),
                            CaptureChannel::Radial => st.set_radial_status(msg),
                        }
                    }
                });
            }
        },
    );
}

/// Capture a gesture on a worker thread (blocking hold-to-draw), analyze it, store it, and post
/// the result back to the UI.
fn record_gesture(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    // TOGGLE — a second press while a capture is in flight (or stuck) STOPS it instead of being
    // ignored: cancel any live capture AND clear the UI, so the recorder can never strand in
    // "recording". (A worker that died mid-analysis leaves the cursor free but this flag set, with
    // the old enabled-gate the button was dead; resetting here is the always-available way out.)
    if st.get_capturing_gesture() {
        CANCEL_CAPTURE.store(true, std::sync::atomic::Ordering::Relaxed);
        st.set_capturing_gesture(false);
        st.set_gesture_predict("".into());
        st.set_gesture_status("recording stopped".into());
        return;
    }
    // lower any STALE cancel before arming a fresh recording — a prior capture's cancel (or a
    // toggle-stop) must not abort this one. The REAL race this guards: the worker spawned below
    // polls this same flag every tick, so a cancel arriving between that spawn and the worker's
    // first read would (correctly) stop it; clearing here ensures only a NEW cancel can do so.
    CANCEL_CAPTURE.store(false, std::sync::atomic::Ordering::Relaxed);
    st.set_capturing_gesture(true);
    st.set_stroke_saved(false); // a normal glyph record clears any prior rich-save reveal link
    let capture_gen = CAPTURE_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let (trigger, phrase) = {
        let s = sh.borrow();
        (s.rt.cast.trigger, s.rt.cast.phrase())
    };
    // the prompt names the user's ACTUAL trigger + rhythm and the way out.
    st.set_gesture_status(
        format!(
            "{} {} and draw — ESC cancels",
            if phrase == neuron::feel::Phrase::hold() {
                "hold".to_string()
            } else {
                format!("[{}] on", phrase.describe())
            },
            st.get_cast_trigger_label()
        )
        .into(),
    );
    let cfg = sh.borrow().rt.vault.config;
    let next_name = free_glyph_name(&sh.borrow().rt.vault);
    // a snapshot of the vault rides along for LIVE AUTOPREDICT: while the stroke forms, the
    // closest spell is named in the status line ("≈ circle_cw · 74%") — the engine thinking
    // out loud, every ~80ms, off the UI thread.
    let vault = sh.borrow().rt.vault.clone();
    let w = app.as_weak();
    let predict_w = app.as_weak();
    run_guarded("neuron-glue-gesture", w.clone(), CaptureChannel::Gesture, capture_gen, move || {
        let feel = neuron::feel::FeelConfig::load();
        let mut last_pred_len = 0usize;
        let path = weave_capture(
            trigger,
            &phrase,
            &feel,
            crate::overlay::WeaveMode::Glyph { hint: None },
            |pts| {
                // throttle: every ~14 new points (≈80ms of motion) stream the LIVE TRAIL onto
                // the panel canvas and re-run the autopredict — the panel is the instrument
                // (the stroke forms on it as you draw), not a replay after the fact.
                // SATURATING: `compact()` can SHRINK the buffer mid-stroke (it thins to ~half when it
                // hits max_pts), so `pts.len()` is NOT monotonic — a plain `-` underflowed usize and
                // panicked the worker (the stranded-recorder bug). Saturating makes a shrink a no-op tick.
                if pts.len() >= 4 && pts.len().saturating_sub(last_pred_len) >= 14 {
                    last_pred_len = pts.len();
                    let trail = normalize_trail(pts);
                    let predicted = if !vault.templates.is_empty() && pts.len() >= 8 {
                        let word = neuron::glyph::analyze(pts, &vault.config);
                        vault.predict(&word).map(|(name, score, _)| {
                            let conf = if vault.config.threshold > 0.0 {
                                ((1.0 - score / (vault.config.threshold * 2.0)).clamp(0.0, 0.99)
                                    * 100.0) as i32
                            } else {
                                0
                            };
                            (name, conf)
                        })
                    } else {
                        None
                    };
                    let ui = predict_w.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = ui.upgrade() {
                            let st = app.global::<State>();
                            st.set_trail(ModelRc::new(VecModel::from(trail)));
                            if let Some((name, conf)) = predicted {
                                // the engine thinking out loud: name it AND light its chip.
                                st.set_gesture_status(format!("≈ {name} · {conf}%").into());
                                st.set_gesture_predict(name.into());
                            }
                        }
                    });
                }
            },
            |p| p.len() >= 3,
        );
        let captured = path.len();

        let word = neuron::glyph::analyze(&path, &cfg);
        // the drawable exemplar (centered unit polyline) rides with the template, so the live
        // weave can ghost this exact shape as you draw toward it.
        let exemplar = neuron::glyph::exemplar_path(&path, &cfg);
        // build a normalized trail for the visualizer
        let trail = normalize_trail(&path);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // capturing-gesture + gesture-predict are cleared by run_guarded's RAII guard on exit
                if captured == 0 {
                    // a cancel is a cancel — not a user failure.
                    st.set_gesture_status("cancelled".into());
                    return;
                }
                if captured < 3 {
                    st.set_gesture_status("too short — try again".into());
                    return;
                }
                let err = with_shared_ret(|sh| {
                    let e = {
                        let mut s = sh.borrow_mut();
                        s.rt.vault.upsert_with(&next_name, word, exemplar);
                        // don't swallow a failed disk write — the glyph is live in the vault, but the
                        // status line must not claim it was saved if it wasn't.
                        s.rt.vault.save().err()
                    };
                    refresh_gestures(&app, sh);
                    e
                })
                .flatten();
                st.set_trail(ModelRc::new(VecModel::from(trail)));
                match err {
                    Some(e) => st.set_gesture_status(
                        format!("recorded '{next_name}' but not saved: {e}").into(),
                    ),
                    None => st.set_gesture_status(
                        format!("recorded '{next_name}' ({captured} pts) — click its chip to bind it")
                            .into(),
                    ),
                }
            }
        });
    });
}

/// Like [`weave_capture`], but uses the **timestamped, un-thinned** capture ([`neuron::glyph::
/// capture_phrase_until_stamped`]) for strokelab research dumps — returns the raw path AND its
/// per-sample timestamps. Same overlay + cancel wiring, so drawing feels identical to recording.
#[allow(clippy::too_many_arguments)]
fn weave_capture_stamped(
    trigger: neuron::controls::ControlRef,
    phrase: &neuron::feel::Phrase,
    feel: &neuron::feel::FeelConfig,
    mode: crate::overlay::WeaveMode,
    mut on_pts: impl FnMut(&[neuron::glyph::C]),
) -> (Vec<neuron::glyph::C>, Vec<u32>) {
    let _editor = crate::beacon::EditorWeave::engage();
    let overlay = crate::overlay::SpellOverlay::spawn();
    overlay.begin(mode);
    let (path, stamps) = neuron::glyph::capture_phrase_until_stamped(
        trigger,
        phrase,
        feel,
        crate::strokelab::RICH_MAX_PTS,
        &|| CANCEL_CAPTURE.load(std::sync::atomic::Ordering::Relaxed),
        |pts| {
            let rel: Vec<(f32, f32)> = pts.iter().map(|c| (c.re as f32, c.im as f32)).collect();
            overlay.push(rel);
            on_pts(pts);
        },
    );
    overlay.recognized(path.len() >= 3);
    overlay.end();
    // fire-and-forget: `overlay` is dropped INSIDE the closure, so a spawn refusal drops it
    // (and fades it) immediately instead of leaking — nothing else to report.
    #[cfg(windows)]
    crate::worker::spawn_detached("neuron-glue-fade", move || {
        std::thread::sleep(std::time::Duration::from_millis(350));
        drop(overlay);
    });
    (path, stamps)
}

/// strokelab: Shift+Record. Capture a FULL rich weave at sensor fidelity (with per-sample
/// timestamps, never thinned) and write the whole eigenmotion bundle to `./strokes/` — the vault is
/// NOT touched. The capture path is byte-identical to [`record_gesture`]'s; only the destination
/// Does OUR process own the foreground window right now? The gate for GLOBAL input reads
/// (`GetAsyncKeyState`) that feed pure UI affordances — a mode preview answers "what would this
/// click do", and a click can only land on a focused window. Checked per poll, uncached: two
/// syscalls at ~9Hz, and focus can change between any two ticks.
#[cfg(windows)]
fn app_window_focused() -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &raw mut pid);
        pid == GetCurrentProcessId()
    }
}

/// Non-Windows: no global key reads exist to gate (`glyph::key_down` is already a stub there), so
/// the answer only has to keep the caller's expression well-formed.
#[cfg(not(windows))]
fn app_window_focused() -> bool {
    false
}

/// differs (a research file instead of a learned gesture). A second press cancels, same as record.
fn record_rich_stroke(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    // TOGGLE — a press while capturing stops it (mirrors record_gesture; the flag is shared).
    if st.get_capturing_gesture() {
        CANCEL_CAPTURE.store(true, std::sync::atomic::Ordering::Relaxed);
        st.set_capturing_gesture(false);
        st.set_rich_capturing(false);
        st.set_gesture_predict("".into());
        st.set_gesture_status("recording stopped".into());
        return;
    }
    CANCEL_CAPTURE.store(false, std::sync::atomic::Ordering::Relaxed);
    st.set_capturing_gesture(true);
    st.set_rich_capturing(true); // drives the panel's distinct "different mode" treatment
    st.set_stroke_saved(false); // no reveal link until this capture actually writes a file
    let capture_gen = CAPTURE_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let (trigger, phrase) = {
        let s = sh.borrow();
        (s.rt.cast.trigger, s.rt.cast.phrase())
    };
    st.set_gesture_status(
        format!(
            "RICH STROKE → file · {} and draw — ESC cancels",
            st.get_cast_trigger_label()
        )
        .into(),
    );
    let cfg = sh.borrow().rt.vault.config;
    // a snapshot of the vault rides along so the dump can record what this stroke MATCHED (read
    // off the existing fingerprints) — research metadata, never a write.
    let vault = sh.borrow().rt.vault.clone();
    let w = app.as_weak();
    let trail_w = app.as_weak();
    run_guarded("neuron-glue-stroke", w.clone(), CaptureChannel::Gesture, capture_gen, move || {
        let feel = neuron::feel::FeelConfig::load();
        let mut last_trail_len = 0usize;
        let (path, stamps) = weave_capture_stamped(
            trigger,
            &phrase,
            &feel,
            crate::overlay::WeaveMode::Glyph { hint: None },
            |pts| {
                // stream the live trail onto the panel canvas (~every 14 new points), exactly like
                // record_gesture, so the rich stroke forms on screen as you draw it.
                // SATURATING (see record_gesture): a shrinking buffer must never underflow the throttle.
                if pts.len() >= 4 && pts.len().saturating_sub(last_trail_len) >= 14 {
                    last_trail_len = pts.len();
                    let trail = normalize_trail(pts);
                    let ui = trail_w.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = ui.upgrade() {
                            app.global::<State>()
                                .set_trail(ModelRc::new(VecModel::from(trail)));
                        }
                    });
                }
            },
        );
        let captured = path.len();
        let trail = normalize_trail(&path);
        // write the bundle off the UI thread (file I/O + engram encode can take a beat on a long stroke).
        let saved = if captured >= 3 {
            Some(crate::strokelab::dump_stroke(&path, &stamps, &cfg, &vault))
        } else {
            None
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // capturing-gesture / rich-capturing / gesture-predict cleared by run_guarded's guard
                st.set_stroke_saved(false); // only a genuine save (below) lights the reveal link
                if captured == 0 {
                    st.set_gesture_status("cancelled".into());
                    return;
                }
                if captured < 3 {
                    st.set_gesture_status("too short — try again".into());
                    return;
                }
                st.set_trail(ModelRc::new(VecModel::from(trail)));
                match saved {
                    Some(Ok((json, _gwyph, n))) => {
                        let name = json
                            .file_name().map_or_else(|| "stroke.json".into(), |s| s.to_string_lossy().into_owned());
                        st.set_gesture_status(
                            format!("saved strokes/{name} ({n} pts) + .gwyph · click to reveal").into(),
                        );
                        st.set_stroke_saved(true); // the status line is now a clickable reveal link
                    }
                    Some(Err(e)) => {
                        st.set_gesture_status(format!("stroke save failed: {e}").into());
                    }
                    None => st.set_gesture_status("too short — try again".into()),
                }
            }
        });
    });
}

/// Test the wheel: hold the cast trigger and flick. Goes through the EXACT same [`weave_capture`]
/// path as glyph recording — only the overlay mode differs (the sector wheel instead of the rune
/// ring) — so the radial flick and the rich glyph really are one system. Feedback lands in
/// `radial-status`, beside the wheel the user is looking at.
fn preview_radial(app: &AppWindow, sh: &SharedRt) {
    let st = app.global::<State>();
    CANCEL_CAPTURE.store(false, std::sync::atomic::Ordering::Relaxed); // a prior cancel must not abort this
    st.set_capturing_gesture(true);
    st.set_editing_sector(-1); // a flick is navigation, not an edit continuation
    let capture_gen = CAPTURE_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let (trigger, sectors, deadzone, phrase, widgets) = {
        let s = sh.borrow();
        let sectors = s.rt.cast.sectors.max(1);
        // the same live instrument cards the runtime wheel shows (icons + values + tone)
        #[cfg(windows)]
        let widgets = crate::beacon::radial_widgets(&s.rt.cast);
        #[cfg(not(windows))]
        let widgets: Vec<crate::overlay::WedgeView> = Vec::new();
        (
            s.rt.cast.trigger,
            sectors,
            s.rt.cast.deadzone,
            s.rt.cast.phrase(),
            widgets,
        )
    };
    st.set_radial_status(
        format!(
            "{} {} and flick a direction — ESC cancels",
            if phrase == neuron::feel::Phrase::hold() {
                "hold".to_string()
            } else {
                format!("[{}] on", phrase.describe())
            },
            st.get_cast_trigger_label()
        )
        .into(),
    );
    let menu = neuron::radial::RadialMenu {
        sectors,
        deadzone,
        items: Vec::new(),
    };
    let w = app.as_weak();
    run_guarded("neuron-glue-radial", w.clone(), CaptureChannel::Radial, capture_gen, move || {
        let feel = neuron::feel::FeelConfig::load();
        let menu_for_hit = menu.clone();
        let path = weave_capture(
            trigger,
            &phrase,
            &feel,
            crate::overlay::WeaveMode::Radial {
                sectors: sectors as u8,
                widgets,
                fans: vec![],
            },
            |_| {},
            move |p| menu_for_hit.select(p).is_some(),
        );
        let pick = menu.select(&path);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = w.upgrade() {
                let st = app.global::<State>();
                // (capturing-gesture is cleared by run_guarded's RAII guard on worker exit)
                if let Some(s) = pick {
                    st.set_radial_preview_sector(s as i32);
                    let name = neuron::radial::compass(s, sectors);
                    st.set_radial_status(format!("flick → wedge {s} ({name})").into());
                } else {
                    st.set_radial_preview_sector(-1);
                    st.set_radial_status(
                        "flick too short — move further from center, then release".into(),
                    );
                }
            }
        });
    });
}

/// Map a captured complex path into normalized interleaved (x,y) in 0..1 for the trail canvas,
/// decimated to ≤128 points (a 600-dot stroke is hundreds of alpha-blended elements in the
/// software renderer for information that saturates around a hundred).
fn normalize_trail(path: &[neuron::glyph::C]) -> Vec<f32> {
    if path.is_empty() {
        return Vec::new();
    }
    let (mut minx, mut maxx, mut miny, mut maxy) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for c in path {
        minx = minx.min(c.re);
        maxx = maxx.max(c.re);
        miny = miny.min(c.im);
        maxy = maxy.max(c.im);
    }
    let sx = (maxx - minx).max(1.0);
    let sy = (maxy - miny).max(1.0);
    let s = sx.max(sy);
    const MAX_DOTS: usize = 128;
    let step = path.len().div_ceil(MAX_DOTS);
    let mut out = Vec::with_capacity(MAX_DOTS * 2 + 2);
    for (i, c) in path.iter().enumerate() {
        // keep the stride plus the LAST point, so the head (the brightest dot) stays anchored.
        if i % step != 0 && i != path.len() - 1 {
            continue;
        }
        out.push((((c.re - minx) / s) as f32).clamp(0.0, 1.0));
        out.push((((c.im - miny) / s) as f32).clamp(0.0, 1.0));
    }
    out
}

/// Open a path in the OS file manager. The ONE cross-platform reveal seam — Windows `explorer`,
/// macOS `open`, everything else `xdg-open` — so the GUI never hardcodes a Windows-only spawn. Best
/// effort: a missing handler just no-ops (the caller already ensured the path exists).
fn open_in_file_manager(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Open a web link in the default browser. Best effort, like [`open_in_file_manager`]. Tests never
/// open anything.
///
/// Windows goes through the URL's protocol handler, not `explorer.exe`: Explorer opens Documents
/// instead of the browser when handed a long link (a filled-in device report runs to ~6 KB).
pub(crate) fn open_external(url: &str) {
    if !url.starts_with("https://") || cfg!(test) {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (verb, file) = (wide("open"), wide(url));
        // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; a null window and
        // null parameters/directory are permitted by ShellExecuteW.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
        // a value of 32 or less is a failure code; the URL protocol handler is the second route
        if r as usize <= 32 {
            let _ = std::process::Command::new("rundll32").arg("url.dll,FileProtocolHandler").arg(url).spawn();
        }
    }
    #[cfg(not(windows))]
    open_in_file_manager(std::path::Path::new(url));
}

fn open_config_dir() {
    // The config home is the RUN ROOT (exe dir / NEURON_RUN_DIR) — never the process CWD,
    // which is whatever directory the user's shell or the task scheduler happened to hold.
    open_in_file_manager(&neuron::runroot::run_root());
}

/// Reveal the macros folder (`macros/scripts/` in the run root) in the OS file manager — the
/// Workshop's "drop a .py here" affordance. CREATE it if missing, so reveal works on a fresh
/// install and a user can drop scripts in before any macro has been saved.
fn reveal_macros_folder() {
    let dir = neuron::macros::macro_host::macros_dir();
    let _ = std::fs::create_dir_all(&dir);
    open_in_file_manager(&dir);
}

/// Reveal the strokelab output folder (`strokes/` in the run root) in the OS file manager —
/// clicking a "saved strokes/…" line jumps you to the exported `.gwyph` + `.json`. Create it if
/// missing, so reveal works even before the first capture.
fn reveal_strokes_folder() {
    let dir = crate::strokelab::strokes_dir();
    let _ = std::fs::create_dir_all(&dir);
    open_in_file_manager(&dir);
}

/// Format an uptime in ms as a compact human readout: "3d 04h", "1h 23m", "12m 03s", "45s".
fn fmt_uptime(ms: u64) -> String {
    let s = ms / 1000;
    let (d, h, m, sec) = (s / 86400, (s % 86400) / 3600, (s % 3600) / 60, s % 60);
    if d > 0 {
        format!("{d}d {h:02}h")
    } else if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {sec:02}s")
    } else {
        format!("{sec}s")
    }
}

/// Push the flight recorder's live state into the RELIABILITY panel — uptime, per-organ heartbeats,
/// and the on-disk crash record. Called ~1s from the main heartbeat tick (cheap: a few relaxed
/// atomic reads), so a stalled organ / a fresh crash shows the instant it happens.
/// CONNECTIONS truth → the System card: pref gates into the toggles, PORT truth into the
/// per-protocol lines (a bind that failed — real Synapse holding the socket, a second
/// instance — reads as busy, never green), and the bridged-device count underneath.
fn trigger_confetti(app: &AppWindow) {
    let accent = app.global::<Theme>().get_accent();
    let logical = app.window().size().to_logical(app.window().scale_factor());
    let ox = (logical.width * 0.55).max(160.0);
    let oy = (logical.height * 0.32).max(120.0);
    crate::particles::burst(
        crate::particles::ParticleKind::Confetti,
        ox,
        oy,
        42,
        [accent.red(), accent.green(), accent.blue()],
    );
    app.global::<State>().set_particles_active(true);
}

struct WyvrnDisplay {
    live: bool,
    label: String,
    detail: String,
    needs_runtime: bool,
    syn_running: bool,
    syn_label: String,
}

fn wyvrn_display_overlay(preview_missing: bool, real: WyvrnDisplay) -> WyvrnDisplay {
    if !preview_missing {
        return real;
    }
    WyvrnDisplay {
        live: false,
        label: "WYVRN (preview)".into(),
        detail: "[preview] simulated missing RzChromatic64.dll >= 2.0.2.0 — real runtime untouched".into(),
        needs_runtime: true,
        syn_running: true,
        syn_label: "[preview] simulated Razer software running (3 svc, 7 proc) — stop Razer is inert in preview".into(),
    }
}

fn refresh_host_paint_devices(app: &AppWindow) {
    let status = crate::host::status_cached();
    refresh_host_paint_devices_with(app, &status);
}

fn refresh_host_paint_devices_with(app: &AppWindow, status: &crate::host::Status) {
    let st = app.global::<State>();
    let out: Vec<ChromaDeviceRow> = if status.active {
        status
            .game_devices
            .iter()
            .map(|d| ChromaDeviceRow {
                id: d.id.clone().into(),
                name: d.name.clone().into(),
                enabled: crate::prefs::host_paint_device_enabled(&d.id),
            })
            .collect()
    } else {
        let rows = st.get_devices();
        (0..rows.row_count())
            .filter_map(|i| rows.row_data(i))
            .filter(|d| d.cap_light && !d.native_only && d.kind != "mic" && d.kind != "output")
            .map(|d| ChromaDeviceRow {
                id: d.id.clone(),
                name: d.name.clone(),
                enabled: crate::prefs::host_paint_device_enabled(&d.id),
            })
            .collect()
    };
    update_value_model(st.get_host_paint_devices(), out, |m| {
        st.set_host_paint_devices(m);
    });
}

pub fn refresh_host_status(app: &AppWindow) {
    let s = crate::host::status_cached();
    refresh_host_status_from(app, &s);
}

/// Project cached host status immediately and kick a coalesced off-thread probe on
/// `neuron-host-ops` so the 1 Hz System-page tick never acquires `HOST` on the UI thread.
pub fn refresh_host_status_async(app: &AppWindow) {
    refresh_host_status(app);
    let back = app.as_weak();
    crate::host::request_status_refresh(Some(Box::new(move |status| {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = back.upgrade() {
                refresh_host_status_from(&app, &status);
            }
        });
    })));
}

fn refresh_host_status_from(app: &AppWindow, s: &crate::host::Status) {
    let st = app.global::<State>();
    // The master toggle shows the LIVE host state, never the saved preference: a bring-up can
    // fail (election lost to another neuron instance, registry error) while the pref still
    // says "on" — the pref is INTENT (kept, so the next launch retries; both the boot path and
    // the live toggle persist intent), the toggle is TRUTH.
    st.set_host_enabled(s.active);
    st.set_host_chroma(crate::prefs::host_chroma());
    st.set_host_openrgb(crate::prefs::host_openrgb());
    st.set_host_openrgb_client(crate::prefs::host_openrgb_client());
    st.set_host_obs(crate::prefs::host_obs());
    st.set_host_chroma_mode(crate::prefs::host_chroma_paint_mode_index());
    st.set_host_chroma_strength(f32::from(crate::prefs::host_chroma_paint_strength()));
    st.set_host_chroma_fade(crate::prefs::host_chroma_paint_fade_ms() as f32);
    st.set_host_openrgb_mode(crate::prefs::host_openrgb_paint_mode_index());
    st.set_host_openrgb_strength(f32::from(crate::prefs::host_openrgb_paint_strength()));
    st.set_host_openrgb_fade(crate::prefs::host_openrgb_paint_fade_ms() as f32);
    st.set_host_base_always_wins(crate::prefs::host_base_always_wins());
    refresh_host_paint_devices_with(app, s);
    // NB: the password field is deliberately NOT touched here. This runs ~1s while the System
    // page is up, and "empty" is indistinguishable from "the user just cleared the field to
    // remove/replace the secret" — reseeding on empty would let the poller fight that edit and
    // repopulate the old password. The field is seeded ONCE at startup (in `install`, right after
    // the first `refresh_host_status`) and is user-owned thereafter; the saved secret only
    // changes on accept/Save.
    let line = |gate: bool, serving: bool, port: u16, err: Option<&str>| -> String {
        match (gate, s.active, serving) {
            (false, _, _) => "off".into(),
            (true, false, _) => "waiting for connections to open".into(),
            (true, true, true) => format!("ready on 127.0.0.1:{port}"),
            (true, true, false) => match err {
                Some(reason) if !reason.is_empty() => format!("port {port} unavailable ({reason})"),
                _ => format!("port {port} is already in use"),
            },
        }
    };
    // Once a client is actually connected, the row stops talking about ports and starts
    // talking about WHO: "Overwatch is painting your keyboard + mouse". Read from the same
    // leased arbiter claims the boards obey, so the line can never describe paint that
    // isn't happening (a vanished game ages out with its lease).
    let client_line = |clients: &[crate::host::ClientStatus]| -> Option<String> {
        if clients.is_empty() {
            return None;
        }
        // Quoted = self-reported (a Chroma init title, an OpenRGB SET_CLIENT_NAME — the client
        // just says who it is, unverified); unquoted = the "an unnamed app" fallback, which
        // isn't a name at all.
        let name = |c: &crate::host::ClientStatus| -> String {
            if c.name.is_empty() {
                "an unnamed app".into()
            } else {
                format!("\u{201c}{}\u{201d}", c.name)
            }
        };
        let join = |cs: &[&crate::host::ClientStatus]| -> String {
            cs.iter().map(|c| name(c)).collect::<Vec<_>>().join(" + ")
        };
        let painting: Vec<&crate::host::ClientStatus> =
            clients.iter().filter(|c| !c.painting.is_empty()).collect();
        let all: Vec<&crate::host::ClientStatus> = clients.iter().collect();
        // MUTED first: the face is dialled to strength 0, so every connected client is here and
        // honestly invisible — say so rather than implying paint (a strength-0 layer never shows
        // in the arbiter's claims, so it can't read as "painting" anyway).
        Some(if clients.iter().any(|c| c.muted) {
            let verb = if all.len() == 1 { "is" } else { "are" };
            format!("{} {verb} connected but muted (strength 0%)", join(&all))
        } else if !painting.is_empty() {
            let verb = if painting.len() == 1 { "is" } else { "are" };
            let mut kinds: Vec<String> = Vec::new();
            for c in &painting {
                for k in &c.painting {
                    if !kinds.iter().any(|x| x == k) {
                        kinds.push(k.clone());
                    }
                }
            }
            format!("{} {verb} painting your {}", join(&painting), kinds.join(" + "))
        } else if clients.iter().any(|c| c.has_claim) {
            format!("{} is waiting underneath your lighting", join(&all))
        } else {
            format!("{} is connected, not painting yet", join(&all))
        })
    };
    // Chroma status, most-specific first: a native game ON THE KEYS reads as pure
    // telemetry (`overwatch · 3 dev · custom`); else a REST client's line; else the two
    // faces at rest, each reporting its OWN bind state — the SHM (native) and REST faces
    // bind independently, so a squatted REST port must not read as served just because the
    // native server came up.
    let mut chroma_streams = Vec::<ChromaStreamRow>::new();
    let chroma_status = if let Some(g) = &s.chroma_native_game {
        chroma_streams = g
            .streams
            .iter()
            .map(|stream| {
                let mut colors = stream.colors.clone();
                colors.resize(3, (0, 0, 0));
                ChromaStreamRow {
                    device: stream.device.clone().into(),
                    effect: stream.effect.clone().into(),
                    detail: format!(
                        "{} / {} lit · boot tick {} ms",
                        stream.lit, stream.total, stream.timestamp_ms
                    )
                    .into(),
                    first: slint::Color::from_rgb_u8(colors[0].0, colors[0].1, colors[0].2),
                    second: slint::Color::from_rgb_u8(colors[1].0, colors[1].1, colors[1].2),
                    third: slint::Color::from_rgb_u8(colors[2].0, colors[2].1, colors[2].2),
                }
            })
            .collect();
        let base = format!("{} · {} dev · {}", g.game, g.devices, g.effect);
        // The telemetry above is honest about what the game is PAINTING, but says nothing about
        // who's actually WINNING the board — cross-referenced against the arbiter's live claims
        // (`covered_by`), so a game fully out-prioritized by a REST/OpenRGB client reads as such
        // instead of implying it's the thing on screen.
        match &g.covered_by {
            Some(name) => format!("{base} \u{2014} underneath {name}"),
            None => base,
        }
    } else {
        client_line(&s.chroma_clients).unwrap_or_else(|| {
            if s.chroma_native_serving {
                let wyvrn_suffix = if s.wyvrn_ready {
                    ""
                } else {
                    " · update broker for wyvrn"
                };
                if s.chroma_serving {
                    format!("native sdk · rest :54235{wyvrn_suffix}")
                } else {
                    // native up, REST port taken (usually real Synapse) — say so, don't imply :54235 is ours.
                    format!("native sdk · rest :54235 busy{wyvrn_suffix}")
                }
            } else if let Some(reason) = &s.chroma_native_error {
                // The native (SHM) face declined and we know why — surface the fix (elevation) or
                // the honest "Razer already owns it", alongside the REST face's own bind truth.
                // `s.chroma_setup_status` is rendered inline right below and stays cross-platform.
                if s.chroma_serving {
                    format!("rest :54235 · native {reason}")
                } else {
                    format!("native {reason}")
                }
            } else {
                line(crate::prefs::host_chroma(), s.chroma_serving, 54235, s.chroma_http_error.as_deref())
            }
        })
    };
    st.set_host_chroma_status(chroma_status.into());
    update_value_model(st.get_host_chroma_streams(), chroma_streams, |m| {
        st.set_host_chroma_streams(m);
    });
    st.set_host_openrgb_status(
        client_line(&s.openrgb_clients)
            .unwrap_or_else(|| line(crate::prefs::host_openrgb(), s.openrgb_serving, 6742, None))
            .into(),
    );
    // The live lamps: lit only when the gate is on AND it's actually up. Games/tools light when the
    // port is bound; OBS lights when the websocket authenticates. Dark otherwise (off, port busy, or
    // still looking), so the lamp coming on is the honest "it connected" moment.
    let chroma_on = crate::prefs::host_chroma();
    st.set_host_chroma_live(
        chroma_on && (s.chroma_serving || s.chroma_native_serving || s.wyvrn.active),
    );
    st.set_host_chroma_http_live(chroma_on && s.chroma_serving);
    st.set_host_chroma_http_label(
        if !chroma_on {
            "HTTP :54235 off".into()
        } else if !s.active {
            "HTTP :54235 waiting".into()
        } else if s.chroma_serving {
            "HTTP :54235".into()
        } else {
            "HTTP :54235 unavailable".into()
        },
    );
    let (present_sec, total_sec) = s.chroma_shm_sections;
    st.set_host_chroma_shm_live(chroma_on && s.chroma_native_serving);
    st.set_host_chroma_shm_label(if total_sec > 0 {
        format!("SHM {present_sec}/{total_sec}").into()
    } else if s.chroma_native_serving {
        "SHM live".into()
    } else {
        "SHM".into()
    });
    let broker_upgrade = total_sec > 0 && present_sec > 0 && present_sec < total_sec;
    let broker_missing = total_sec > 0 && present_sec == 0 && !s.chroma_native_serving;
    let needs_broker_action = chroma_on && s.active && (broker_upgrade || broker_missing);
    st.set_host_chroma_broker_needs_action(needs_broker_action);
    st.set_host_chroma_broker_action_label(if broker_upgrade {
        "upgrade broker".into()
    } else if broker_missing {
        "install broker".into()
    } else {
        "".into()
    });
    st.set_host_chroma_setup_status(s.chroma_setup_status.as_str().into());
    st.set_host_chroma_setup_busy(s.chroma_setup_busy);
    st.set_host_chroma_roster(s.chroma_shm_roster.join(" · ").into());

    let wyvrn_ready_end_to_end =
        s.wyvrn_ready && (s.wyvrn.active || (s.wyvrn.runtime_ok && s.wyvrn.catalog_games > 0));
    let real_live = chroma_on && s.chroma_native_serving && wyvrn_ready_end_to_end;
    let real_label = if s.wyvrn.active {
        format!("WYVRN · {}", s.wyvrn.active_game)
    } else if broker_upgrade {
        "WYVRN (upgrade broker)".to_string()
    } else if s.wyvrn_ready && !s.wyvrn.runtime_ok && !s.wyvrn.runtime_label.is_empty() {
        format!("WYVRN ({})", s.wyvrn.runtime_label)
    } else if s.wyvrn.catalog_games > 0 {
        format!("WYVRN · {} games", s.wyvrn.catalog_games)
    } else if s.wyvrn_ready {
        "WYVRN (no catalog)".to_string()
    } else {
        "WYVRN".to_string()
    };
    let wyvrn_detail = if s.wyvrn.active {
        let mut parts = vec![format!("{} (pid {})", s.wyvrn.active_game, s.wyvrn.pid)];
        if s.wyvrn.event_count > 0 {
            parts.push(format!("{} events", s.wyvrn.event_count));
        }
        if !s.wyvrn.last_event.is_empty() {
            parts.push(format!("last: {}", s.wyvrn.last_event));
        }
        parts.join(" · ")
    } else if broker_upgrade {
        format!("broker has {present_sec}/{total_sec} sections — upgrade broker to enable the WYVRN event ring")
    } else if s.wyvrn_ready {
        let mut parts: Vec<String> = Vec::new();
        if !s.wyvrn.runtime_detail.is_empty() {
            parts.push(s.wyvrn.runtime_detail.clone());
        }
        if s.wyvrn.catalog_games > 0 {
            let src = if !s.wyvrn.catalog_source.is_empty() {
                format!(" ({})", s.wyvrn.catalog_source)
            } else if s.wyvrn.overlay_present {
                " (overlay)".into()
            } else {
                String::new()
            };
            parts.push(format!("{} games indexed{src}", s.wyvrn.catalog_games));
            if s.wyvrn.runtime_ok {
                parts.push("waiting for game events".into());
            }
        } else {
            parts.push("no WYVRN catalog yet · fetch Razer's public pack or add overlays in %APPDATA%\\neuron\\wyvrn".into());
        }
        parts.join(" · ")
    } else {
        String::new()
    };
    let needs_runtime = chroma_on
        && s.active
        && s.wyvrn_ready
        && !broker_upgrade
        && !s.wyvrn.runtime_ok
        && !s.wyvrn.runtime_label.is_empty();
    let syn_running = chroma_on
        && s.active
        && s.wyvrn_ready
        && !broker_upgrade
        && (s.wyvrn.synapse_running_services > 0 || s.wyvrn.synapse_running_procs > 0);
    let real_syn_label = if syn_running {
        format!(
            "Razer software running ({} svc, {} proc) — stop it so it doesn't fight Neuron (keeps RzChromatic64.dll)",
            s.wyvrn.synapse_running_services, s.wyvrn.synapse_running_procs
        )
    } else {
        String::new()
    };
    let preview_missing = st.get_host_wyvrn_preview_missing();
    let disp = wyvrn_display_overlay(
        preview_missing,
        WyvrnDisplay {
            live: real_live,
            label: real_label,
            detail: wyvrn_detail,
            needs_runtime,
            syn_running,
            syn_label: real_syn_label,
        },
    );
    st.set_host_wyvrn_live(disp.live);
    st.set_host_wyvrn_label(disp.label.into());
    st.set_host_wyvrn_detail(disp.detail.into());
    st.set_host_wyvrn_runtime_needs_update(disp.needs_runtime);
    st.set_host_wyvrn_synapse_running(disp.syn_running);
    st.set_host_wyvrn_synapse_label(disp.syn_label.into());
    // Edge-triggered milestone confetti always tracks real runtime truth, never preview flips.
    thread_local! {
        static PREV_RUNTIME_OK: Cell<Option<bool>> = const { Cell::new(None) };
        static SAW_SYNAPSE_RUNNING: Cell<bool> = const { Cell::new(false) };
    }
    if chroma_on && s.active && s.wyvrn_ready && !broker_upgrade && !s.wyvrn.runtime_label.is_empty() {
        let prev = PREV_RUNTIME_OK.with(|c| c.replace(Some(s.wyvrn.runtime_ok)));
        if !preview_missing && prev == Some(false) && s.wyvrn.runtime_ok {
            trigger_confetti(app);
        }
    }
    if syn_running {
        SAW_SYNAPSE_RUNNING.with(|c| c.set(true));
    } else if SAW_SYNAPSE_RUNNING.with(|c| c.replace(false)) && !preview_missing {
        trigger_confetti(app);
        if st.get_purge_status().starts_with("requesting admin") {
            let done_msg = "Razer software stopped — services set to Manual (RzChromatic64.dll kept)";
            st.set_purge_status(done_msg.into());
            st.set_status_line(done_msg.into());
        }
    }
    let has_cached_catalog = s.wyvrn.catalog_source.split(" + ").any(|p| p.starts_with("cached "));
    let show_catalog_btn =
        chroma_on && s.active && s.wyvrn_ready && !broker_upgrade && (s.wyvrn.catalog_games == 0 || has_cached_catalog);
    st.set_host_wyvrn_can_fetch_catalog(show_catalog_btn);
    st.set_host_wyvrn_fetch_label(if s.wyvrn.catalog_games == 0 {
        "fetch catalog".into()
    } else {
        "update catalog".into()
    });
    st.set_host_wyvrn_fetch_busy(s.wyvrn.catalog_fetch_busy);
    st.set_host_wyvrn_fetch_status(s.wyvrn.catalog_fetch_status.as_str().into());

    let mut haptic_parts: Vec<String> = Vec::new();
    if !s.wyvrn.wideband_sinks.is_empty() {
        haptic_parts.push(format!("wideband: {}", s.wyvrn.wideband_sinks.join(", ")));
    }
    if !s.wyvrn.gamepad_sinks.is_empty() {
        haptic_parts.push(format!("gamepad: {}", s.wyvrn.gamepad_sinks.join(", ")));
    }
    let haptics_wideband = !s.wyvrn.wideband_sinks.is_empty();
    let haptics_available = haptics_wideband || !s.wyvrn.gamepad_sinks.is_empty();
    st.set_host_haptics_wideband(haptics_wideband);
    st.set_host_haptics_available(haptics_available);
    st.set_host_haptics_active(s.wyvrn.haptic_active);
    st.set_host_haptics_line(haptic_parts.join(" \u{00b7} ").into());
    {
        let next_rows: Vec<HapticDeviceRow> = s
            .wyvrn
            .haptic_devices
            .iter()
            .map(|d| HapticDeviceRow {
                id: d.id.as_str().into(),
                name: d.name.as_str().into(),
                kind: d.kind.as_str().into(),
                gated: d.gated,
                enabled: d.enabled,
                gain: d.gain,
            })
            .collect();
        let cur = st.get_host_haptic_devices();
        let same_shape = cur.row_count() == next_rows.len()
            && next_rows
                .iter()
                .enumerate()
                .all(|(i, nr)| cur.row_data(i).is_some_and(|cr| cr.id == nr.id));
        if same_shape {
            if let Some(vec) = cur.as_any().downcast_ref::<VecModel<HapticDeviceRow>>() {
                for (i, nr) in next_rows.into_iter().enumerate() {
                    if vec.row_data(i).is_some_and(|cr| {
                        cr.name != nr.name
                            || cr.kind != nr.kind
                            || cr.gated != nr.gated
                            || cr.enabled != nr.enabled
                            || (cr.gain - nr.gain).abs() > 0.002
                    }) {
                        vec.set_row_data(i, nr);
                    }
                }
            } else {
                st.set_host_haptic_devices(ModelRc::new(VecModel::from(next_rows)));
            }
        } else {
            st.set_host_haptic_devices(ModelRc::new(VecModel::from(next_rows)));
        }
    }
    st.set_pad_haptics_connected(
        !s.wyvrn.gamepad_sinks.is_empty()
            || s.wyvrn
                .wideband_sinks
                .iter()
                .any(|label| !label.contains("NEURON_SENSA_WRITE")),
    );
    if st.get_selected_device_kind() == "pad" {
        let idx = st.get_selected_device();
        if idx >= 0 {
            if let Some(vec) = st.get_devices().as_any().downcast_ref::<VecModel<DeviceRow>>() {
                if let Some(mut row) = vec.row_data(idx as usize) {
                    if row.kind == "pad" {
                        refresh_selected_pad_readouts(&st, row.id.as_str());
                        let (bat, frac, chg) = match pad_battery_for(row.id.as_str()) {
                            Some((lvl, c)) => (format!("{:.0}%", lvl * 100.0), lvl, c),
                            None => (String::new(), -1.0, false),
                        };
                        if row.battery.as_str() != bat
                            || (row.battery_frac - frac).abs() > 0.001
                            || row.charging != chg
                        {
                            row.battery = bat.into();
                            row.battery_frac = frac;
                            row.charging = chg;
                            vec.set_row_data(idx as usize, row);
                        }
                    }
                }
            }
        }
    }

    let owner_rows: Vec<SurfaceOwnerRow> = s
        .surface_owners
        .iter()
        .map(|row| SurfaceOwnerRow {
            surface: row.surface.as_str().into(),
            winner: row.winner.as_str().into(),
            runner_up: row.runner_up.as_str().into(),
            live: row.live,
        })
        .collect();
    let existing = st.get_host_surface_owners();
    if let Some(vec) = existing.as_any().downcast_ref::<VecModel<SurfaceOwnerRow>>() {
        if vec.row_count() == owner_rows.len() {
            for (i, row) in owner_rows.into_iter().enumerate() {
                if vec.row_data(i).as_ref() != Some(&row) {
                    vec.set_row_data(i, row);
                }
            }
        } else {
            vec.set_vec(owner_rows);
        }
    } else {
        st.set_host_surface_owners(ModelRc::new(VecModel::from(owner_rows)));
    }
    st.set_host_openrgb_live(crate::prefs::host_openrgb() && s.openrgb_serving);
    st.set_host_openrgb_client_live(crate::prefs::host_openrgb_client() && s.openrgb_client_live);
    st.set_host_openrgb_client_status(
        match (crate::prefs::host_openrgb_client(), s.active, s.openrgb_client_live) {
            (false, _, _) => "off".into(),
            (true, false, _) => "waiting for connections to open".into(),
            (true, true, true) => {
                let n = s.openrgb_client_devices;
                let noun = if n == 1 { "device" } else { "devices" };
                format!("connected · {n} {noun}")
            }
            (true, true, false) => {
                if s.openrgb_client_error.is_empty() {
                    format!("looking for OpenRGB on {}", crate::prefs::host_openrgb_client_addr())
                } else {
                    s.openrgb_client_error.clone()
                }
            }
        }
        .into(),
    );
    st.set_host_obs_live(crate::prefs::host_obs() && s.obs_connected);
    // OBS is an OUTBOUND connection, so its truth is a real connected state: "connected to OBS"
    // once the websocket authenticates, "looking for OBS" while it retries (OBS closed, or its
    // server off). The password field + finder graphic below help the user get there. Once
    // connected, the line carries what OBS itself ANNOUNCED (scene, live, recording) — a readout
    // that keeps proving the events actually flow.
    st.set_host_obs_status(
        match (crate::prefs::host_obs(), s.active, s.obs_connected) {
            (false, _, _) => "off".into(),
            (true, false, _) => "waiting for connections to open".into(),
            (true, true, false) => "looking for OBS on 127.0.0.1:4455".into(),
            (true, true, true) => {
                let mut line: String = if s.obs_scene.is_empty() {
                    "connected to OBS on 127.0.0.1:4455".into()
                } else {
                    format!("connected to OBS · scene: {}", s.obs_scene)
                };
                if s.obs_streaming {
                    line.push_str(" · LIVE");
                }
                if s.obs_recording {
                    line.push_str(" · recording");
                }
                line
            }
        }
        .into(),
    );
    let remote_rows: Vec<slint::SharedString> = s
        .openrgb_remote_devices
        .iter()
        .map(|d| d.clone().into())
        .collect();
    update_value_model(st.get_host_openrgb_devices(), remote_rows, |m| {
        st.set_host_openrgb_devices(m);
    });
    st.set_host_openrgb_mirror_note(
        if s.openrgb_remote_devices.is_empty() {
            ""
        } else if s.openrgb_remote_explicit {
            "override: [lighting.remote]"
        } else {
            "mirroring local edits · [lighting.remote] overrides"
        }
        .into(),
    );
    st.set_host_devices_line(
        if s.active {
            let n = s.devices;
            let local = format!("Neuron is sharing {n} {}", if n == 1 { "device" } else { "devices" });
            if s.openrgb_client_devices > 0 {
                format!("{local} · driving {} remote.", s.openrgb_client_devices)
            } else {
                format!("{local}.")
            }
        } else {
            String::new()
        }
        .into(),
    );
}

fn safety_notice_line() -> String {
    let mut parts: Vec<String> = Vec::new();
    let policy = neuron::ambient_workplace::active_workplace_policy();
    let mut restrictions: Vec<String> = Vec::new();
    if !policy.allow_script_macros {
        restrictions.push("macros blocked".into());
    }
    if !policy.allow_hardware_writes {
        restrictions.push("hw writes blocked".into());
    }
    if !policy.allow_lighting {
        restrictions.push("lighting blocked".into());
    }
    if policy.require_signed_bundles {
        restrictions.push("signed bundles only".into());
    }
    if let neuron::ambient_workplace::VidPolicy::AllowList(vids) = &policy.vid_policy {
        restrictions.push(format!("vid allowlist ({})", vids.len()));
    }
    if !restrictions.is_empty() {
        parts.push(format!("policy: {}", restrictions.join(", ")));
    }
    let mut gates: Vec<&'static str> = Vec::new();
    if neuron::writes::cooling_pad_fan_write_enabled() {
        gates.push("cooling pad fan");
    }
    if neuron::sensa::sensa_writes_enabled() {
        gates.push("sensa");
    }
    if neuron::safety::experimental_hardware_write_enabled() {
        gates.push("hardware");
    }
    if !gates.is_empty() {
        parts.push(format!("experimental gates open: {}", gates.join(", ")));
    }
    parts.join(" · ")
}

pub fn refresh_reliability(app: &AppWindow) {
    static RESPAWNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let respawned = *RESPAWNED.get_or_init(|| std::env::args().any(|a| a == "--respawned"));
    let st = app.global::<State>();
    st.set_safety_notice(safety_notice_line().into());
    st.set_uptime(fmt_uptime(crate::flight::uptime_ms()).into());
    let rows: Vec<OrganRow> = crate::flight::organ_status()
        .into_iter()
        .map(|(name, age, stalled)| {
            let (state, detail) = match age {
                None => ("rest", "at rest".to_string()),
                Some(_) if stalled => ("stall", "SILENT — wedged or dead".to_string()),
                Some(a) if a < 1000 => ("beat", format!("beating · {a} ms ago")),
                Some(a) => ("beat", format!("beating · {}s ago", a / 1000)),
            };
            OrganRow {
                name: name.into(),
                state: state.into(),
                detail: detail.into(),
            }
        })
        .collect();
    update_value_model(st.get_organs(), rows, |m| st.set_organs(m));
    let dumps = crate::flight::crash_dump_count();
    let (summary, present) = if respawned {
        (
            "recovered from a crash this launch — the story is in neuron-crash.log".to_string(),
            true,
        )
    } else if dumps > 0 {
        (
            format!("{dumps} crash/stall dump(s) on record in neuron-crash.log"),
            true,
        )
    } else {
        (
            "no crashes recorded — the recorder is armed and quiet".to_string(),
            false,
        )
    };
    st.set_crash_summary(summary.into());
    st.set_crash_present(present);
}

fn open_crash_log() {
    // ensure the file exists so "open" never opens nothing — a fresh dump is a useful first entry.
    crate::flight::dump_to_crash_log("opened from the reliability panel");
    open_in_file_manager(&crate::flight::crash_log_path());
}

#[cfg(test)]
mod hardware_mute_gate_tests {
    //! The capability gate behind `State.device-mute-hardware`, pinned against MINTED inputs — the
    //! pure [`hardware_mute_gate`] core with the emergent surface and registry injected, so these
    //! never touch the global stores, the disk registry, or Core Audio. The endpoint-identity
    //! predicate itself is pinned in `neuron::audio::identity_tests`; here we pin the GATE's
    //! two-leg policy over it.
    use super::hardware_mute_gate;
    use neuron::registry::{DeviceDef, Registry};

    /// Mint a def from TOML (the only public constructor), optionally carrying a MuteState
    /// `[events]` vocabulary — the shape a curated Seiren-class def would ship.
    fn def(name: &str, with_mute_event: bool) -> DeviceDef {
        let events = if with_mute_event {
            "[events]\nusage_page = 12\nusage = 1\nfeature_len = 64\n[events.reports]\n\"0511\" = \"mute_state\"\n"
        } else {
            ""
        };
        toml::from_str(&format!(
            "name = \"{name}\"\ncodename = \"t\"\nvendor_id = 5426\ntransaction_id = 0x1F\n\
             [[modes]]\nname = \"wired\"\nproduct_id = 1\n\
             [control_interface]\nusage_page = 1\nusage = 2\nfeature_report_len = 91\n\
             [commands]\n{events}"
        ))
        .expect("test def parses")
    }

    const SEIREN_EP: &str = "Microphone (2- Razer Seiren V3 Mini)";

    #[test]
    fn emergent_leg_gates_by_live_claimed_product() {
        let armed = vec!["Razer Seiren V3 Mini".to_string()];
        assert!(hardware_mute_gate(SEIREN_EP, &armed, None), "a live-armed product owns its endpoint");
        // per-DEVICE, not per-vendor: a different mic never inherits the armed product's gate.
        assert!(!hardware_mute_gate("Microphone (HyperX QuadCast)", &armed, None));
        // and nothing armed = nothing hardware-owned.
        assert!(!hardware_mute_gate(SEIREN_EP, &[], None));
    }

    #[test]
    fn def_leg_gates_only_on_a_declared_mute_event() {
        // a curated def that DECLARES the push still counts before its pipe ever arms…
        let reg = Registry { devices: vec![def("Razer Seiren V3 Mini", true)] };
        assert!(hardware_mute_gate(SEIREN_EP, &[], Some(&reg)));
        // …but a def that names the device WITHOUT a MuteState vocabulary must not claim it
        // (BlackShark-class: a def exists, yet its mute is host-invisible).
        let reg = Registry { devices: vec![def("Razer Seiren V3 Mini", false)] };
        assert!(!hardware_mute_gate(SEIREN_EP, &[], Some(&reg)));
        // and a mute-capable def for a DIFFERENT device never claims this endpoint.
        let reg = Registry { devices: vec![def("Razer Seiren V2 X", true)] };
        assert!(!hardware_mute_gate(SEIREN_EP, &[], Some(&reg)));
    }

    #[test]
    fn blank_products_can_never_claim_an_endpoint() {
        // defense-in-depth below `note_audio_capability`'s insertion guard: even if a blank needle
        // ever reached the gate, the shared predicate refuses it — no endpoint reads as
        // hardware-owned by accident.
        let armed = vec![String::new(), "   ".to_string()];
        assert!(!hardware_mute_gate(SEIREN_EP, &armed, None));
    }
}

#[cfg(test)]
mod suggestion_tests {
    use super::app_stem;

    #[test]
    fn app_stem_peels_ue_packaging_but_keeps_real_hyphens() {
        // Unreal packaging suffixes are peeled (config tag, then platform tag)…
        assert_eq!(
            app_stem("C:\\Games\\FN\\FortniteClient-Win64-Shipping.exe"),
            "FortniteClient"
        );
        assert_eq!(app_stem("PubgClient-Win64-Test.exe"), "PubgClient");
        assert_eq!(app_stem("Game-WinGDK-Shipping.exe"), "Game");
        // …but a real name's OWN hyphens/underscores survive whole (the bug this guards).
        assert_eq!(app_stem("Counter-Strike.exe"), "Counter-Strike");
        assert_eq!(app_stem("Apex_Legends.exe"), "Apex_Legends");
        assert_eq!(app_stem("chrome.exe"), "chrome");
    }
}

#[cfg(test)]
mod macro_canvas_tests {
    //! The macro CONSTRUCTOR's tree machinery — the path scheme, the node resolvers, the edit-op
    //! semantics, the add-defaults, and the flatten layout. These are the pure functions the canvas
    //! callbacks delegate to (the callbacks themselves are thin Slint glue around them), so proving
    //! these proves the builder. No Python, no UI — just the tree.
    use super::*;
    use neuron::macros::{MacroNode, Value};

    /// A small fixture tree: [type "hi", ask{yes:[notify], no:[open]}, press ctrl+c].
    fn fixture() -> Vec<MacroNode> {
        vec![
            MacroNode::Type {
                text: Value::str("hi"),
                ghost: false,
                speed: None,
            },
            MacroNode::Ask {
                question: Value::str("go?"),
                description: Value::empty_str(),
                yes: vec![MacroNode::Notify {
                    text: Value::str("yes"),
                }],
                no: vec![MacroNode::Open {
                    command: Value::str("notepad"),
                    capture: None,
                }],
            },
            MacroNode::Press {
                keys: vec!["ctrl".into(), "c".into()],
            },
        ]
    }

    #[test]
    fn node_at_path_resolves_root_and_branches() {
        let mut t = fixture();
        assert!(matches!(
            node_at_path(&mut t, "0"),
            Some(MacroNode::Type { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "1"),
            Some(MacroNode::Ask { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "1.yes.0"),
            Some(MacroNode::Notify { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "1.no.0"),
            Some(MacroNode::Open { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "2"),
            Some(MacroNode::Press { .. })
        ));
    }

    #[test]
    fn node_at_path_rejects_bad_paths() {
        let mut t = fixture();
        assert!(node_at_path(&mut t, "").is_none());
        assert!(node_at_path(&mut t, "9").is_none()); // out of range
        assert!(node_at_path(&mut t, "0.yes.0").is_none()); // a Type has no branches
        assert!(node_at_path(&mut t, "1.maybe.0").is_none()); // not a real arm
        assert!(node_at_path(&mut t, "1.yes.5").is_none()); // arm index out of range
    }

    #[test]
    fn nested_ask_path_recurses() {
        // an ask whose yes-branch holds another ask — "1.yes.0.no.0" must reach the inner open.
        let mut t = vec![
            MacroNode::Notify {
                text: Value::str("a"),
            },
            MacroNode::Ask {
                question: Value::str("outer"),
                description: Value::empty_str(),
                yes: vec![MacroNode::Ask {
                    question: Value::str("inner"),
                    description: Value::empty_str(),
                    yes: vec![],
                    no: vec![MacroNode::Open {
                        command: Value::str("x"),
                        capture: None,
                    }],
                }],
                no: vec![],
            },
        ];
        assert!(matches!(
            node_at_path(&mut t, "1.yes.0.no.0"),
            Some(MacroNode::Open { .. })
        ));
    }

    #[test]
    fn flow_arm_paths_resolve_for_every_kind() {
        // an `if` (then/else), a `for_each` (body), a `try` (body/error) — each arm token descends.
        let mut t = vec![
            MacroNode::If {
                cond: Value::Bool { b: true },
                then_: vec![MacroNode::Notify {
                    text: Value::str("t"),
                }],
                else_: vec![MacroNode::Notify {
                    text: Value::str("e"),
                }],
            },
            MacroNode::ForEach {
                var: "line".into(),
                source: Value::empty_str(),
                body: vec![MacroNode::Notify {
                    text: Value::str("b"),
                }],
            },
            MacroNode::Try {
                body: vec![MacroNode::Notify {
                    text: Value::str("ok"),
                }],
                except_: vec![MacroNode::Notify {
                    text: Value::str("err"),
                }],
            },
        ];
        assert!(matches!(
            node_at_path(&mut t, "0.then.0"),
            Some(MacroNode::Notify { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "0.else.0"),
            Some(MacroNode::Notify { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "1.body.0"),
            Some(MacroNode::Notify { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "2.body.0"),
            Some(MacroNode::Notify { .. })
        ));
        assert!(matches!(
            node_at_path(&mut t, "2.error.0"),
            Some(MacroNode::Notify { .. })
        ));
        // a wrong arm token for the kind is rejected (an `if` has no `body`).
        assert!(node_at_path(&mut t, "0.body.0").is_none());
    }

    #[test]
    fn body_at_context_targets_the_right_body() {
        let mut t = fixture();
        assert_eq!(body_at_context(&mut t, "").map(|b| b.len()), Some(3)); // root
        assert_eq!(body_at_context(&mut t, "1.yes").map(|b| b.len()), Some(1));
        assert_eq!(body_at_context(&mut t, "1.no").map(|b| b.len()), Some(1));
        assert!(body_at_context(&mut t, "0.yes").is_none()); // not an ask
    }

    #[test]
    fn default_node_covers_every_kind() {
        for kind in [
            "type",
            "press",
            "key_press",
            "click",
            "scroll",
            "move_to",
            "copy",
            "paste",
            "open",
            "focus",
            "wait",
            "notify",
            "ask",
            "if",
            "repeat_n",
            "repeat_while",
            "for_each",
            "set_var",
            "stop",
            "try",
            "raw",
        ] {
            assert!(default_node(kind).is_some(), "kind '{kind}' must default");
        }
        assert!(default_node("bogus").is_none());
        // a fresh ask brings empty branches (so the canvas shows both arms' add-points).
        let MacroNode::Ask { yes, no, question, .. } = default_node("ask").unwrap() else {
            panic!("ask");
        };
        assert!(yes.is_empty() && no.is_empty() && question == Value::empty_str());
        // a fresh if/try bring empty lanes too.
        let MacroNode::If { then_, else_, .. } = default_node("if").unwrap() else {
            panic!("if");
        };
        assert!(then_.is_empty() && else_.is_empty());
        let MacroNode::Try { body, except_ } = default_node("try").unwrap() else {
            panic!("try");
        };
        assert!(body.is_empty() && except_.is_empty());
    }

    /// edit-step semantics: setting a node's param via `edit_node_value` (the callback's core mutation).
    #[test]
    fn edit_step_sets_each_param() {
        let mut t = fixture();
        // a text-ish Value param → a Str literal.
        edit_node_value(node_at_path(&mut t, "0").unwrap(), "bye".into());
        assert_eq!(
            node_at_path(&mut t, "0"),
            Some(&mut MacroNode::Type {
                text: Value::str("bye"),
                ghost: false,
                speed: None,
            })
        );
        // an ask question is text-ish → a Str literal.
        edit_node_value(node_at_path(&mut t, "1").unwrap(), "ready?".into());
        if let Some(MacroNode::Ask { question, .. }) = node_at_path(&mut t, "1") {
            assert_eq!(*question, Value::str("ready?"));
        } else {
            panic!("ask");
        }
        // a press chord splits on + / , / space and lowercases.
        edit_node_value(node_at_path(&mut t, "2").unwrap(), "Ctrl + Shift, s".into());
        if let Some(MacroNode::Press { keys }) = node_at_path(&mut t, "2") {
            assert_eq!(*keys, vec!["ctrl", "shift", "s"]);
        } else {
            panic!("press");
        }
    }

    /// expression Value params take the edit as a Raw verbatim (the next code-parse normalizes it).
    #[test]
    fn edit_step_expr_params_become_raw() {
        let mut t = vec![
            MacroNode::If {
                cond: Value::Bool { b: true },
                then_: vec![],
                else_: vec![],
            },
            MacroNode::RepeatN {
                count: Value::Int { n: 1 },
                body: vec![],
            },
            MacroNode::ForEach {
                var: "x".into(),
                source: Value::empty_str(),
                body: vec![],
            },
            MacroNode::SetVar {
                name: "x".into(),
                value: Value::empty_str(),
            },
        ];
        edit_node_value(node_at_path(&mut t, "0").unwrap(), "ctx.app == \"a\"".into());
        assert!(matches!(
            node_at_path(&mut t, "0"),
            Some(MacroNode::If { cond: Value::Raw { .. }, .. })
        ));
        edit_node_value(node_at_path(&mut t, "1").unwrap(), "len(ctx.selection)".into());
        assert!(matches!(
            node_at_path(&mut t, "1"),
            Some(MacroNode::RepeatN { count: Value::Raw { .. }, .. })
        ));
        // for-each splits "var in source".
        edit_node_value(
            node_at_path(&mut t, "2").unwrap(),
            "line in ctx.selection.splitlines()".into(),
        );
        if let Some(MacroNode::ForEach { var, source, .. }) = node_at_path(&mut t, "2") {
            assert_eq!(var, "line");
            assert_eq!(*source, Value::raw("ctx.selection.splitlines()"));
        } else {
            panic!("for_each");
        }
        // set-var splits "name = expr".
        edit_node_value(node_at_path(&mut t, "3").unwrap(), "n = 1 + 2".into());
        if let Some(MacroNode::SetVar { name, value }) = node_at_path(&mut t, "3") {
            assert_eq!(name, "n");
            assert_eq!(*value, Value::raw("1 + 2"));
        } else {
            panic!("set_var");
        }
    }

    #[test]
    fn delete_step_removes_and_takes_branches() {
        let mut t = fixture();
        // delete the ask at index 1 — its yes/no go with it; the press shifts to index 1.
        let (body, idx) = parent_body_and_index(&mut t, "1").unwrap();
        body.remove(idx);
        assert_eq!(t.len(), 2);
        assert!(matches!(t[0], MacroNode::Type { .. }));
        assert!(matches!(t[1], MacroNode::Press { .. }));
        // delete inside a branch
        let mut t2 = fixture();
        let (body, idx) = parent_body_and_index(&mut t2, "1.no.0").unwrap();
        body.remove(idx);
        let MacroNode::Ask { no, .. } = &t2[1] else {
            panic!("ask");
        };
        assert!(no.is_empty());
    }

    #[test]
    fn move_step_reorders_within_its_body_and_clamps() {
        let mut t = fixture();
        // move index 0 down — swaps with index 1.
        let (body, idx) = parent_body_and_index(&mut t, "0").unwrap();
        let target = idx as i32 + 1;
        assert!(target >= 0 && (target as usize) < body.len());
        body.swap(idx, target as usize);
        assert!(matches!(t[0], MacroNode::Ask { .. }));
        assert!(matches!(t[1], MacroNode::Type { .. }));
        // moving the FIRST up is a clamp (no swap) — the guard rejects target < 0.
        let mut t2 = fixture();
        let (body, idx) = parent_body_and_index(&mut t2, "0").unwrap();
        let target = idx as i32 - 1;
        assert!(target < 0, "moving the head up must be rejected (clamp)");
        let _ = body; // no mutation
        assert!(matches!(t2[0], MacroNode::Type { .. }));
    }

    #[test]
    fn flatten_emits_steps_lanes_and_add_points() {
        let mut out = Vec::new();
        flatten_macro(&fixture(), 0, "", &mut out);
        // collect (row, path, kind) triples for readable assertions.
        let rows: Vec<(String, String, String)> = out
            .iter()
            .map(|b| (b.row.to_string(), b.path.to_string(), b.kind.to_string()))
            .collect();
        // expected order: step0, step1(ask), yes-lane, yes-step, yes-add, no-lane, no-step, no-add,
        // step2, root-add.
        assert_eq!(rows[0], ("step".into(), "0".into(), "type".into()));
        assert_eq!(rows[1], ("step".into(), "1".into(), "ask".into()));
        assert_eq!(rows[2], ("lane".into(), "1".into(), "yes".into()));
        assert_eq!(rows[3], ("step".into(), "1.yes.0".into(), "notify".into()));
        assert_eq!(rows[4], ("add".into(), "1.yes".into(), String::new()));
        assert_eq!(rows[5], ("lane".into(), "1".into(), "no".into()));
        assert_eq!(rows[6], ("step".into(), "1.no.0".into(), "open".into()));
        assert_eq!(rows[7], ("add".into(), "1.no".into(), String::new()));
        assert_eq!(rows[8], ("step".into(), "2".into(), "press".into()));
        // the FINAL row is the root add-point (insert context "").
        let last = rows.last().unwrap();
        assert_eq!(last, &("add".into(), String::new(), String::new()));
    }

    /// the generalized flatten exposes EVERY flow kind's lanes (if→then/else, for_each→body,
    /// try→body/error) with the right arm tokens — so the canvas can build into any of them.
    #[test]
    fn flatten_exposes_all_flow_lanes() {
        let t = vec![
            MacroNode::If {
                cond: Value::Bool { b: true },
                then_: vec![],
                else_: vec![],
            },
            MacroNode::ForEach {
                var: "x".into(),
                source: Value::empty_str(),
                body: vec![],
            },
            MacroNode::Try {
                body: vec![],
                except_: vec![],
            },
        ];
        let mut out = Vec::new();
        flatten_macro(&t, 0, "", &mut out);
        let lanes: Vec<(String, String)> = out
            .iter()
            .filter(|b| b.row == "lane")
            .map(|b| (b.path.to_string(), b.kind.to_string()))
            .collect();
        assert_eq!(
            lanes,
            vec![
                ("0".into(), "then".into()),
                ("0".into(), "else".into()),
                ("1".into(), "body".into()),
                ("2".into(), "body".into()),
                ("2".into(), "error".into()),
            ]
        );
        // each lane has its own +add insert-point with the matching arm context.
        let adds: Vec<String> = out
            .iter()
            .filter(|b| b.row == "add")
            .map(|b| b.path.to_string())
            .collect();
        assert!(adds.contains(&"0.then".to_string()));
        assert!(adds.contains(&"2.error".to_string()));
    }

    #[test]
    fn flatten_empty_tree_is_just_the_root_add() {
        let mut out = Vec::new();
        flatten_macro(&[], 0, "", &mut out);
        assert_eq!(out.len(), 1, "empty macro = the lone root +add invitation");
        assert_eq!(out[0].row, "add");
        assert_eq!(out[0].path, "");
    }

    #[test]
    fn flatten_step_verb_and_value_are_plain_language() {
        let mut out = Vec::new();
        flatten_macro(&fixture(), 0, "", &mut out);
        let step0 = &out[0];
        assert_eq!(step0.verb, "type");
        // a Str-literal text value renders as the quoted Python expr.
        assert_eq!(step0.value, "\"hi\"");
        // press value joins its keys with '+'
        let hk = out.iter().find(|b| b.kind == "press").unwrap();
        assert_eq!(hk.verb, "press");
        assert_eq!(hk.value, "ctrl+c");
    }

    /// a Value-rich step renders the value as its Python expression in the field (proving the canvas
    /// surfaces the full expression, not a flattened string).
    #[test]
    fn flatten_renders_value_expressions() {
        let t = vec![MacroNode::Notify {
            text: Value::Bin {
                op: "+".into(),
                left: Box::new(Value::str("got ")),
                right: Box::new(Value::Ctx { field: "app".into() }),
            },
        }];
        let mut out = Vec::new();
        flatten_macro(&t, 0, "", &mut out);
        assert_eq!(out[0].value, "(\"got \" + ctx.app)");
    }

    /// Round-trip: a tree → source (codegen) → the canvas keeps the source current. Proves the canvas
    /// regeneration produces source that re-parses to the same shape (the foundation's guarantee).
    #[test]
    fn codegen_from_tree_is_stable_python() {
        let src = neuron::macros::nodes_to_source(&fixture());
        assert!(src.starts_with("def macro(ctx):\n"));
        assert!(src.contains("neuron.type_text(\"hi\")"));
        assert!(src.contains("if neuron.ask(\"go?\"):"));
        assert!(src.contains("neuron.hotkey(\"ctrl\", \"c\")"));
    }
}

#[cfg(test)]
mod reconcile_units_tests {
    //! CHUNK C (gaming-mode) + CHUNK D (scroll-stage) — the two launch-reconcile units this file
    //! registers in [`reconcile_setup`]. These drive the REAL resolve fns (`gaming_policy_for_active_profile`,
    //! `scroll_stage_truth`) and the REAL publish path (`neuron::hook::set_policy`/`policy()` via
    //! `crate::dispatch::set_gaming_policy`), not just a compile check.
    use super::*;
    use neuron::writes::GamingMode;

    /// Serializes every test in this module: `neuron::hook`'s desired-policy cell and
    /// `neuron::profile::active()`'s cursor are both process-global. Mirrors
    /// `reconcile::RECONCILE_TEST_LOCK` / `controls::INJECT_TEST_LOCK`.
    static GAMING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // ── gaming-mode derivation (pure) ───────────────────────────────────────────────────────────

    #[test]
    fn gaming_mode_derivation_matches_each_profile_flag() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut p = neuron::profile::Profile::default();
        p.disable_alt_tab = true;
        p.disable_win = false;
        p.disable_alt_f4 = true;
        p.disable_alt_esc = false;
        let gm = p.gaming_mode();
        assert!(gm.disable_alt_tab);
        assert!(!gm.disable_win);
        assert!(gm.disable_alt_f4);
        assert!(!gm.disable_alt_esc);
    }

    #[test]
    fn gaming_mode_derivation_all_flags_set() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut p = neuron::profile::Profile::default();
        p.disable_alt_tab = true;
        p.disable_win = true;
        p.disable_alt_f4 = true;
        p.disable_alt_esc = true;
        let gm = p.gaming_mode();
        assert!(gm.disable_alt_tab && gm.disable_win && gm.disable_alt_f4 && gm.disable_alt_esc);
    }

    #[test]
    fn gaming_mode_derivation_no_flags_is_default() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let p = neuron::profile::Profile::default();
        assert_eq!(p.gaming_mode(), GamingMode::default());
        assert!(!p.gaming_mode().any());
    }

    // ── gaming_policy_for_active_profile — the launch unit's RESOLVE step ──────────────────────

    #[test]
    fn no_active_profile_resolves_to_default_policy() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cwd = crate::testsupport::cwd_guard("gaming_reconcile_no_active");
        neuron::profile::set_active("");
        let policy = gaming_policy_for_active_profile();
        assert_eq!(policy, GamingMode::default(), "no active profile => suppress nothing");
        neuron::profile::set_active(""); // leave the process-global cursor clean for later tests
    }

    #[test]
    fn active_profile_with_gaming_flags_resolves_matching_policy() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cwd = crate::testsupport::cwd_guard("gaming_reconcile_active");
        let mut p = neuron::profile::Profile::default();
        p.name = "gm-test-profile".into();
        p.disable_alt_tab = true;
        p.disable_alt_f4 = true;
        p.save().expect("profile save must succeed under the pinned temp run root");
        neuron::profile::set_active(&p.name);

        let policy = gaming_policy_for_active_profile();
        assert!(policy.disable_alt_tab);
        assert!(!policy.disable_win);
        assert!(policy.disable_alt_f4);
        assert!(!policy.disable_alt_esc);

        neuron::profile::set_active("");
    }

    #[test]
    fn active_profile_naming_a_deleted_file_resolves_to_default_not_a_panic() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cwd = crate::testsupport::cwd_guard("gaming_reconcile_gone");
        neuron::profile::set_active("no-such-profile-on-disk");
        let policy = gaming_policy_for_active_profile();
        assert_eq!(policy, GamingMode::default(), "a dangling active-profile name must not panic or fake a policy");
        neuron::profile::set_active("");
    }

    // ── the unit end-to-end: resolve+publish must leave hook::policy() == the derived policy ────

    #[test]
    fn gaming_unit_publish_leaves_hook_policy_matching_derivation() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cwd = crate::testsupport::cwd_guard("gaming_reconcile_publish");
        let saved_hook_policy = neuron::hook::policy(); // restore so this test can't leak into others

        let mut p = neuron::profile::Profile::default();
        p.name = "gm-publish-profile".into();
        p.disable_win = true;
        p.disable_alt_esc = true;
        p.save().expect("profile save must succeed");
        neuron::profile::set_active(&p.name);

        // exactly what the registered "gaming_hook_policy" unit's `run` closure does.
        crate::dispatch::set_gaming_policy(gaming_policy_for_active_profile());

        let installed = neuron::hook::policy();
        assert!(!installed.disable_alt_tab);
        assert!(installed.disable_win);
        assert!(!installed.disable_alt_f4);
        assert!(installed.disable_alt_esc);

        neuron::profile::set_active("");
        neuron::hook::set_policy(saved_hook_policy);
    }

    #[test]
    fn gaming_unit_publish_with_no_active_profile_clears_hook_to_default() {
        let _guard = GAMING_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _cwd = crate::testsupport::cwd_guard("gaming_reconcile_publish_clear");
        let saved_hook_policy = neuron::hook::policy();

        // leave some non-default policy installed first, as if a previous session's profile had
        // suppression on, to prove the unit actively CLEARS it rather than merely not touching it.
        neuron::hook::set_policy(GamingMode::from_profile(true, true, true, true));
        neuron::profile::set_active("");

        crate::dispatch::set_gaming_policy(gaming_policy_for_active_profile());
        assert_eq!(neuron::hook::policy(), GamingMode::default());

        neuron::hook::set_policy(saved_hook_policy);
    }

    // ── scroll-stage Truth — CHUNK D ─────────────────────────────────────────────────────────────

    #[test]
    fn scroll_stage_truth_is_unknown_nothing_persists_it() {
        // The investigated reality (see `reconcile_setup`'s doc): no Profile field, no Prefs field,
        // and no device getter for the mode TABLE (0x15/0x80 reads only the active stage) ever makes
        // this editor's value re-assertable at launch, so the only honest `Truth` is `Unknown` — never the old
        // hardcoded "tactile/free".
        assert_eq!(scroll_stage_truth(), crate::reconcile::Truth::Unknown);
    }

    #[test]
    fn scroll_stage_truth_never_yields_the_old_fake_literal() {
        assert_ne!(
            scroll_stage_truth(),
            crate::reconcile::Truth::Read("tactile/free".to_string())
        );
        assert_ne!(
            scroll_stage_truth(),
            crate::reconcile::Truth::Asserted("tactile/free".to_string())
        );
    }

    #[test]
    fn state_slint_default_no_longer_hardcodes_the_fake_scroll_stage() {
        // A convention regression guard on the source itself: the launch reconcile unit is the
        // only thing now allowed to decide what `State.scroll-stages` starts as, so the Slint
        // default must be the honest dash, not a re-introduced fake "tactile/free".
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/state.slint");
        let src = std::fs::read_to_string(&path).expect("ui/state.slint must be readable");
        let default_line = src
            .lines()
            .find(|l| l.contains("in-out property <string> scroll-stages:"))
            .expect("scroll-stages property declaration must exist");
        assert!(
            !default_line.contains("tactile/free"),
            "state.slint's scroll-stages default must not hardcode a fake value: {default_line}"
        );
        assert!(
            default_line.contains('\u{2014}'),
            "state.slint's scroll-stages default should be the honest dash: {default_line}"
        );
    }

    /// The unknown SENTINEL must never be graded as invalid USER INPUT.
    ///
    /// `init_perf_controls` re-syncs the editor at startup, which re-parses whatever
    /// `State.scroll-stages` currently holds — and before any hardware read that is the dash. When
    /// the parser treated the dash as a typed token it landed in `bad` and painted a red
    /// `invalid: — (use tactile/free)` over the honest default note, so a user opening ADVANCED for
    /// the first time was told they'd entered something wrong on a control they had never touched.
    #[test]
    fn unknown_scroll_stage_sentinel_is_not_graded_as_invalid_input() {
        let parsed = parse_scroll_stage_editor(SCROLL_STAGE_UNKNOWN);
        assert!(!parsed.valid, "an unread table must not enable apply");
        assert!(
            !parsed.note.contains("invalid"),
            "the sentinel must never be reported as invalid input, got: {}",
            parsed.note
        );
        assert!(
            !parsed.error,
            "an unread table is blocked-but-blameless — tinting it danger-red accuses the user of \
             a typo they never made"
        );
        // an empty field is a prompt, not a complaint, and must read the same quiet way.
        assert!(!parse_scroll_stage_editor("").error, "empty is a prompt");
        assert!(!parse_scroll_stage_editor("   ").error, "blank is a prompt");
        assert_eq!(
            parsed.note, SCROLL_STAGE_UNKNOWN_NOTE,
            "the parse path and the publish path must say the SAME thing about an unknown table"
        );
        // Idempotent: the sentinel is what the field still holds after a sync, so re-syncing an
        // unread table has to keep saying the same thing rather than degrading it on a later pass.
        assert_eq!(parse_scroll_stage_editor(SCROLL_STAGE_UNKNOWN).note, parsed.note);

        // and the guard still holds for genuinely bad input — this must not have gone soft.
        let bogus = parse_scroll_stage_editor("banana");
        assert!(!bogus.valid);
        assert!(
            bogus.note.contains("invalid"),
            "real typos must still be called invalid, got: {}",
            bogus.note
        );
        assert!(
            bogus.error,
            "a token we can't understand IS the user's error and must still tint red"
        );
        // and a good value is neither blocked nor blamed.
        let good = parse_scroll_stage_editor("tactile/free");
        assert!(good.valid && !good.error);
    }

    /// BOTH rule tiers lead with read-only provenance rows, so BOTH must subtract that lead before
    /// handing an index to [`bind_target`] (which counts only authored rules).
    ///
    /// The hyper tier used to pass the raw row index straight through, on a comment claiming
    /// `AppRuntime::rules()` yields no hyper rows. It does: `rules()` splits the whole spine on
    /// `layer.is_some()`, and the spine folds in bindings.toml / cast.toml / apps.toml / every
    /// non-gui `profiles/*.rules.toml`. One hand-authored hypershift rule in any of those shifted
    /// every hyper verb by one: edit opened the wrong binding, reorder moved it, remove DELETED it.
    #[test]
    fn both_tiers_offset_visible_rows_past_read_only_provenance() {
        // 3 visible rows, only the last GUI-authored => 2 leading provenance rows. This is the
        // shape BOTH tiers can take (a hypershift rule hand-authored in a non-gui sidecar puts
        // provenance rows at the head of the hyper list too), and the shape the hyper verbs used to
        // get wrong.
        assert_eq!(
            gui_row_index_of(3, 1, 0),
            None,
            "a leading provenance row must be untouchable, not GUI rule 0"
        );
        assert_eq!(gui_row_index_of(3, 1, 1), None);
        assert_eq!(
            gui_row_index_of(3, 1, 2),
            Some(0),
            "the first GUI-authored row is tier index 0, not its visible index"
        );

        // an all-GUI tier (the shape the old hyper code assumed was the ONLY one) still maps 1:1,
        // which is exactly why the bug hid: every test authored only GUI rules.
        assert_eq!(gui_row_index_of(3, 3, 0), Some(0));
        assert_eq!(gui_row_index_of(3, 3, 2), Some(2));

        // A translator must refuse what it cannot translate. Out-of-range rows and an editable
        // count that outruns the model are both a NO — never an arithmetic accident that happens
        // to produce a plausible index into someone else's binding.
        assert_eq!(gui_row_index_of(3, 1, -1), None, "negative row");
        assert_eq!(gui_row_index_of(3, 1, 3), None, "row past the model");
        assert_eq!(gui_row_index_of(3, 1, 99), None, "row far past the model");
        assert_eq!(
            gui_row_index_of(3, 9, 0),
            None,
            "an editable count larger than the model is inconsistent state, not row 6"
        );
        assert_eq!(gui_row_index_of(0, 0, 0), None, "an empty tier has no rows");
    }

    /// The Slint-side default note and the Rust const are two copies of one sentence; if they drift
    /// the UI shows one message at launch and a different one after the first reconcile.
    #[test]
    fn state_slint_unknown_note_matches_the_rust_const() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/state.slint");
        let src = std::fs::read_to_string(&path).expect("ui/state.slint must be readable");
        let note_line = src
            .lines()
            .find(|l| l.contains("in-out property <string> scroll-stages-note:"))
            .expect("scroll-stages-note property declaration must exist");
        assert!(
            note_line.contains(SCROLL_STAGE_UNKNOWN_NOTE),
            "state.slint's scroll-stages-note default must match SCROLL_STAGE_UNKNOWN_NOTE \
             ({SCROLL_STAGE_UNKNOWN_NOTE:?}), got: {note_line}"
        );
    }

    #[test]
    fn perf_sweep_unread_sentinels_block_writeback_without_blaming_user() {
        assert_eq!(resolve_dpi_active_stage_for_write(-1), None);
        assert_eq!(resolve_dpi_active_stage_for_write(-99), None);
        assert_eq!(resolve_dpi_active_stage_for_write(0), Some(0));
        assert_eq!(resolve_dpi_active_stage_for_write(4), Some(4));

        let (_, active) = resolve_dpi_stages_for_apply("600/1800/3400", -1, 3400)
            .expect("an unread active index can be recovered from the current DPI");
        assert_eq!(active, 2);
        assert!(
            resolve_dpi_stages_for_apply("600/1800/3400", -1, 1200).is_none(),
            "do not invent an active stage when neither hardware nor the current DPI identifies one"
        );
        let (_, active) = resolve_dpi_stages_for_apply("600/1800/3400", 1, 3400)
            .expect("a valid explicit stage index wins");
        assert_eq!(active, 1);

        let dpi_unread = parse_dpi_stage_editor(PERF_VALUE_UNKNOWN);
        assert!(!dpi_unread.valid && !dpi_unread.error && dpi_unread.nums.is_empty());
        assert_eq!(dpi_unread.note, PERF_VALUE_UNKNOWN_NOTE);

        let dpi_bad = parse_dpi_stage_editor("banana");
        assert!(!dpi_bad.valid && dpi_bad.error);

        let idle_unread = parse_idle_editor(PERF_VALUE_UNKNOWN);
        assert!(idle_unread.secs.is_none() && !idle_unread.error);
        assert_eq!(idle_unread.note, PERF_VALUE_UNKNOWN_NOTE);

        let idle_bad = parse_idle_editor("999999");
        assert!(idle_bad.secs.is_none() && idle_bad.error);
    }

    #[test]
    fn state_slint_perf_sweep_defaults_start_unread() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/state.slint");
        let src = std::fs::read_to_string(&path).expect("ui/state.slint must be readable");
        for (needle, expected) in [
            ("in-out property <int> dpi-active-stage:", "-1;"),
            ("in-out property <int> feel-base-active-stage:", "-1;"),
            ("in-out property <string> dpi-stages:", "\u{2014}"),
            ("in-out property <string> idle-secs-text:", "\u{2014}"),
            ("in-out property <int> lod-level:", "-1;"),
            ("in-out property <bool> game-mode-on:", "false;"),
        ] {
            let line = src
                .lines()
                .find(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing declaration {needle} in state.slint"));
            assert!(
                line.contains(expected),
                "expected {needle} to default to unread ({expected}), got: {line}"
            );
        }
    }
}

#[cfg(test)]
mod lighting_persistence_tests {
    use super::*;

    #[test]
    fn device_switches_and_stale_save_acknowledgments_keep_the_latest_editor_state() {
        let _cwd = crate::testsupport::cwd_guard("lighting_desired");
        let first = remember_lighting(0x0226, 20, vec![preset_layer("static")]);
        remember_lighting(0x0090, 30, vec![preset_layer("wave")]);
        assert_eq!(desired_lighting_snapshot(0x0226).unwrap().fps, 20);
        let latest = remember_lighting(0x0226, 60, vec![preset_layer("comet")]);
        acknowledge_lighting_save(0x0226, first);
        assert_eq!(desired_lighting_snapshot(0x0226).unwrap().fps, 60);
        flush_lighting_save();
        assert_eq!(desired_lighting_snapshot(0x0226).unwrap().layers[0].pattern, "comet");
        crate::light_metadata::shutdown();
        acknowledge_lighting_save(0x0226, latest);
        assert_eq!(desired_lighting_snapshot(0x0226).unwrap().fps, 60);
        assert_eq!(crate::prefs::device_light_snapshot(0x0090).unwrap().fps, 30);
    }
}

#[cfg(test)]
mod param_visibility_tests {
    use super::*;

    fn is_visible(key: &str, source: Option<u8>, mode: Option<u8>) -> bool {
        let all = neuron::pattern::pattern_params("meter");
        let p = all.iter().find(|p| p.key == key).expect("meter declares param");
        let mut bag = neuron::pattern::Params::default();
        if let Some(s) = source {
            bag.set("source", f32::from(s));
        }
        if let Some(m) = mode {
            bag.set("mode", f32::from(m));
        }
        param_visible(p, &all, &bag)
    }

    #[test]
    fn meter_peaks_visibility_follows_mode_and_source_transitively() {
        assert!(is_visible("mode", None, None));
        assert!(is_visible("peaks", None, None));
        assert!(is_visible("peaks", Some(0), None));
        assert!(is_visible("peaks", Some(1), Some(1)));
        assert!(!is_visible("peaks", Some(0), Some(2)));
        assert!(!is_visible("peaks", Some(0), Some(3)));
        assert!(!is_visible("peaks", Some(0), Some(4)));
        assert!(!is_visible("mode", Some(2), Some(0)));
        assert!(!is_visible("peaks", Some(2), Some(0)));
        assert!(!is_visible("peaks", Some(3), None));
        assert!(!is_visible("focus", Some(2), Some(0)));
        assert!(is_visible("focus", Some(0), Some(4)));
    }

    #[test]
    fn safety_notice_surfaces_experimental_hardware_write_gate() {
        const KEY: &str = neuron::safety::EXPERIMENTAL_HARDWARE_WRITE_ENV;
        let saved = std::env::var_os(KEY);
        struct Reset(Option<std::ffi::OsString>);
        impl Drop for Reset {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var(KEY, v),
                    None => std::env::remove_var(KEY),
                }
            }
        }
        let _reset = Reset(saved);
        std::env::remove_var(KEY);
        assert!(!safety_notice_line().contains("hardware"));
        std::env::set_var(KEY, "1");
        assert!(safety_notice_line().contains("hardware"));
    }

    #[test]
    fn wyvrn_preview_overlay_is_honest_and_passes_real_state_when_off() {
        let real = WyvrnDisplay {
            live: true,
            label: "WYVRN · 260 games".into(),
            detail: "RzChromatic64.dll 2.3.5.0".into(),
            needs_runtime: false,
            syn_running: false,
            syn_label: String::new(),
        };
        let passthrough = wyvrn_display_overlay(false, WyvrnDisplay {
            live: real.live,
            label: real.label.clone(),
            detail: real.detail.clone(),
            needs_runtime: real.needs_runtime,
            syn_running: real.syn_running,
            syn_label: real.syn_label.clone(),
        });
        assert!(passthrough.live);
        assert_eq!(passthrough.label, "WYVRN · 260 games");
        assert!(!passthrough.needs_runtime);
        assert!(!passthrough.syn_running);

        let preview = wyvrn_display_overlay(true, real);
        assert!(!preview.live);
        assert!(preview.label.contains("preview"));
        assert!(preview.detail.starts_with("[preview]"));
        assert!(preview.needs_runtime);
        assert!(preview.syn_running);
        assert!(preview.syn_label.starts_with("[preview]"));
    }
}
