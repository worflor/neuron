// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! App preferences — the small set of GUI-only settings that aren't device config. Lives as plain,
//! hand-editable TOML (`app.toml`) in the run directory, same as every other Neuron config. Today
//! it holds `start_minimized`: whether a `--tray`/autostart launch (or a bare launch) should bring
//! up the window or stay resident in the tray. Persisted for real — `main` reads it at startup to
//! decide whether to show the window, and the Settings toggle writes it back.
//!
//! `start-with-Windows` stays in `autostart.rs` (it's a registry Run value, not a file pref).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The persisted lighting state for ONE device — the applied effect/layer stack plus the chosen stream
/// fps. Saved per-device (keyed by pid) so a board resumes its own effect after a relaunch instead of
/// sitting frozen on the device's last held frame. Every field defaults, so an older/partial record
/// still loads (a pre-unification `data` mode migrates via [`DeviceLight::migrated`]).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeviceLight {
    /// Explicitly authored empty scenes remain managed black; old FPS-only records stay unmanaged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scene_set: bool,
    /// The chosen streaming fps for this board (the user's pick — restored verbatim on launch, so the
    /// per-device default only applies when nothing's saved). 0 = unset (fall back to the default).
    #[serde(default)]
    pub fps: u32,
    /// LEGACY compat shim (pre-unification): an old save's DATA-mode slug (e.g. "mouse-battery").
    /// Deserialize-ONLY — read from the old `data` key but NEVER re-serialized (`skip_serializing`), so
    /// it evaporates from disk on the next save. [`DeviceLight::migrated`] folds it into a `vitals`
    /// LAYER on load, so an existing save resumes as the vitals surface with zero user action. Remove
    /// once no pre-release save can still carry it.
    #[serde(default, rename = "data", skip_serializing)]
    pub legacy_data: Option<String>,
    /// The applied compositor stack — the SINGLE representation of a board's lighting (a `vitals` readout
    /// is now just a layer in here, not a sidecar mode). Empty when nothing's applied. Serialises as
    /// `[[lighting.<pid>.layers]]` array-of-tables; each layer is flat (a pattern key, optional params, a
    /// tiered spectrum, region, blend, enabled — see `pattern::LayerDef`).
    #[serde(default)]
    pub layers: Vec<neuron::pattern::LayerDef>,
}

// Serde's skip predicate receives a reference to the field.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool { !*value }

impl DeviceLight {
    pub fn has_managed_scene(&self) -> bool { self.scene_set || !self.layers.is_empty() }

    /// Fold a LEGACY data-mode save into the unified layer stack: an old `data = "mouse-battery"` record
    /// becomes a `vitals` LAYER appended to `layers` (unless one's already present), so a pre-unification
    /// save resumes as the vitals surface with no user action. One-way + idempotent; the `legacy_data`
    /// shim is consumed (and it never re-serializes), so the next save drops the old field for good.
    pub fn migrated(mut self) -> Self {
        // Only the KNOWN data-mode slug maps to a vitals layer. `.take()` always consumes the shim (so an
        // unknown/garbled value can't re-serialize), but only `Some("mouse-battery")` folds into a readout
        // — a stray or future `data` value is dropped, never grafted onto the board. Don't duplicate an
        // existing vitals layer.
        if self.legacy_data.take().as_deref() == Some("mouse-battery")
            && !self.layers.iter().any(|l| l.pattern == "vitals")
        {
            if let Some(v) = neuron::pattern::preset_layer("vitals") {
                self.layers.push(v);
            }
        }
        self
    }
}

/// On-disk GUI preferences. All fields default so a missing/partial file still loads.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Prefs {
    /// Start resident in the tray with NO window shown. Defaults to true (lean, tray-first).
    #[serde(default = "default_true")]
    pub start_minimized: bool,
    /// The ONE interface accent (hex RRGGBB, no '#') — the phosphor the whole instrument tints with.
    /// The whole UI derives from it (glow/line/dim/ink), so this single value reskins everything.
    /// Default is the stock phosphor `4af2b0`.
    #[serde(default = "default_accent")]
    pub ui_accent: String,
    /// The weave accent (hex RRGGBB, no '#') — the colour the spellweaving cast filament, glyph ink
    /// and radial sigils paint with. Kept separate from the UI accent so the cast can read as its own
    /// instrument. Default matches the UI phosphor (`4af2b0`).
    #[serde(default = "default_accent")]
    pub weave_accent: String,
    /// The spellweaving material the cast is poured from — one of the engine's [`crate::material`]
    /// surfaces ("directed-intent", "fluid-thought", "materialized-desire", "gentle-breeze", …).
    /// Default is the house look, Directed Intent.
    #[serde(default = "default_material")]
    pub weave_material: String,
    /// The interface typeface: "common" (Common Sans, the default) or "classic" (Consolas). Absent
    /// means the default, so a choice of "classic" is only ever made by the user and stays made.
    #[serde(default = "default_typeface")]
    pub typeface: String,
    /// Use the second colour picker and its suggestion row in the spectrum editor. Default on.
    #[serde(default = "default_true")]
    pub picker_v2: bool,
    /// Keep a local record of colour picks and the suggestions shown for them, in the run root's
    /// `models/picker-sessions.jsonl`: the colour model learns the person's taste from it. Default
    /// on; it never leaves the machine.
    #[serde(default = "default_true")]
    pub picker_journal: bool,
    /// What the second picker's roll button starts from (`neuron::assist::roll::Mode::name`).
    #[serde(default = "default_roll_mode")]
    pub roll_mode: String,
    /// How far a roll strays from the colour model's first choice (`roll::Wild::name`).
    #[serde(default = "default_roll_wild")]
    pub roll_wild: String,
    /// PHOENIX — let the OS relaunch Neuron after a crash/hang (`RegisterApplicationRestart`). Default
    /// ON: the always-on flight recorder + an automatic respawn is the whole reliability story. Takes
    /// effect at the next launch (the OS registration happens once, at startup).
    #[serde(default = "default_true")]
    pub phoenix: bool,
    /// NOTIFICATIONS — the state-change confirmation cards. Master switch (default ON).
    #[serde(default = "default_true")]
    pub notif_enabled: bool,
    /// Where the card appears: "off" · "top-left" · "top-right" · "bottom-left" · "bottom-right" ·
    /// "inline" (top-centre) · "custom" (a free, hand-dragged spot — see `notif_x`/`notif_y`).
    /// Default "top-right".
    #[serde(default = "default_notif_placement")]
    pub notif_placement: String,
    /// The card's hand-placed anchor as a fraction of the monitor work-area (0..1, x then y), used
    /// when `notif_placement` is "custom". The named presets resolve to canonical corners/edges
    /// regardless of these, so an older file (or one set to a preset) still lands correctly.
    /// Default top-right (1, 0).
    #[serde(default = "default_notif_x")]
    pub notif_x: f32,
    #[serde(default = "default_notif_y")]
    pub notif_y: f32,
    /// Play the audio cue alongside (or, with placement "off", instead of) the card. Default ON. The
    /// cross-platform synth lands next; the switch is live now so the preference persists.
    #[serde(default = "default_true")]
    pub notif_audio: bool,
    /// Per-event gates — confirm DPI / sensitivity / polling / brightness / profile / layer changes.
    /// All default ON (macro-fire is opt-in per binding, never a global gate here).
    #[serde(default = "default_true")]
    pub notif_dpi: bool,
    /// The sniper hold's own gate — DEFAULT OFF, the one kind that isn't: sniper fires mid-game
    /// where a card is exactly the wrong garnish, and the slowed crosshair already confirms the
    /// hold. Opt in here if you want the on/off cards anyway. (Its dedup side-effect — absorbing
    /// the device's echo so no spurious plain-DPI card fires — happens regardless of this gate.)
    #[serde(default)]
    pub notif_sniper: bool,
    #[serde(default = "default_true")]
    pub notif_scroll: bool,
    #[serde(default = "default_true")]
    pub notif_polling: bool,
    #[serde(default = "default_true")]
    pub notif_brightness: bool,
    #[serde(default = "default_true")]
    pub notif_profile: bool,
    #[serde(default = "default_true")]
    pub notif_layer: bool,
    /// Macro/BEACON notify card — the fire-and-forget `neuron.notify()` card a macro posts. Default
    /// ON. (This gates only the NOTIFY card; a macro's ASK prompt is never gated — you must see it to
    /// answer.)
    #[serde(default = "default_true")]
    pub notif_macro: bool,
    /// Device battery / charge cards — low/critical thresholds, charging engage·disengage, fully
    /// charged. Default ON; turn off if you don't want power notifications.
    #[serde(default = "default_true")]
    pub notif_battery: bool,
    /// Swappable SIDE-PLATE attach/detach cards (the device pushes its plate strap-code; no getter).
    /// Default ON — a rare, deliberate hardware action you generally want confirmed.
    #[serde(default = "default_true")]
    pub notif_side_plate: bool,
    /// Game scene alerts from the Chroma lab (a flagged scene, like a menu, ending). Default ON:
    /// they only fire for scenes the user flagged.
    #[serde(default = "default_true")]
    pub notif_game: bool,
    /// One card when a newer signed release first becomes available. Default on.
    #[serde(default = "default_true")]
    pub notif_update: bool,
    /// Check GitHub Releases for a newer signed version (shortly after launch, then every ~12 h).
    /// Off leaves the manual "check now". Default on.
    #[serde(default = "default_true")]
    pub update_auto: bool,
    /// Audio-cue master volume, 0..1. Default 0.7.
    #[serde(default = "default_notif_volume")]
    pub notif_volume: f32,
    /// Audio voice palette slug: "pulse" (soft default) · "warm" · "glass".
    #[serde(default = "default_notif_sound")]
    pub notif_sound: String,
    /// Draw the grounded squircle panel (app-card chrome) behind the card, vs the floating spell
    /// look. Default ON.
    #[serde(default = "default_true")]
    pub notif_panel: bool,
    /// How MULTIPLE live notifications present: "stack" (a reflowing column of up to 4 cards growing
    /// away from the corner, newest nearest, a `+N` tail past 4), "latest" (exactly one card, a new
    /// note crossfade-SWAPS it), or "digest" (one SUMMARY card — a count + a row of the distinct
    /// source glyphs + the latest line — when >1 is live, a plain single card otherwise). Default
    /// "stack". (The settings UI to pick this is a later pass; the engine reads it now.)
    #[serde(default = "default_stack_mode")]
    pub notif_stack: String,
    /// CONNECTIONS master switch — let other software drive the lighting THROUGH neuron's arbiter
    /// (games speak Razer Chroma, tools speak `OpenRGB`), composing ABOVE the configured base stack
    /// instead of fighting it for the device. Default OFF: turning it on opens two loopback ports
    /// and changes who may paint the boards — that stays a conscious opt-in (SYSTEM → CONNECTIONS).
    #[serde(default)]
    pub host_enabled: bool,
    /// Serve the Razer Chroma SDK protocol (localhost:54235) — what Chroma-enabled games speak.
    /// Gated by `host_enabled`; default ON so enabling connections is one switch, not three.
    #[serde(default = "default_true")]
    pub host_chroma: bool,
    /// Serve the `OpenRGB` SDK protocol (localhost:6742) — what RGB tools / Home Assistant speak.
    /// Gated by `host_enabled`; default ON, same one-switch reasoning as `host_chroma`.
    #[serde(default = "default_true")]
    pub host_openrgb: bool,
    /// Connect OUT to OBS Studio (obs-websocket, localhost:4455) so macros can drive scenes /
    /// stream / recording, and OBS events reach the signal bus. Gated by `host_enabled`; default
    /// OFF — it's an outbound connection to a specific app most users don't run, so it opts in
    /// separately (unlike the always-useful lighting servers).
    #[serde(default)]
    pub host_obs: bool,
    /// CHROMA (games) paint lane — HOW a game's Chroma frame combines with your base lighting,
    /// the emergent config no last-writer-wins tool (Synapse, `OpenRGB`) can offer because only an
    /// arbiter has the concept: "replace" (the game takes the keys it paints outright), "merge"
    /// (default — SCREENED over your base so its bright keys punch through while your lighting
    /// stays underneath), "boost" (added) or "tint" (multiplied). Applies live to REST + native
    /// Chroma.
    #[serde(default = "default_chroma_paint_mode")]
    pub host_chroma_paint_mode: String,
    /// Chroma paint opacity, 0..=100.
    #[serde(default = "default_paint_strength")]
    pub host_chroma_paint_strength: u8,
    /// Chroma crossfade time in milliseconds, 0..=2500.
    #[serde(default = "default_chroma_paint_fade_ms")]
    pub host_chroma_paint_fade_ms: u32,
    /// Chroma lens: hue rotation in degrees, -180..=180.
    #[serde(default)]
    pub host_chroma_lens_hue: i16,
    /// Chroma lens: saturation percent, 0..=200.
    #[serde(default = "default_lens_percent")]
    pub host_chroma_lens_saturation: u8,
    /// Chroma lens: brightness percent, 0..=200.
    #[serde(default = "default_lens_percent")]
    pub host_chroma_lens_brightness: u8,
    /// OPENRGB (tools) paint lane — same domain as the Chroma lane, its own settings. Defaults to
    /// "replace" so `OpenRGB` config tools keep their classic hard-takeover feel (a set colour
    /// appears as-sent) until the user opts into blending.
    #[serde(default = "default_openrgb_paint_mode")]
    pub host_openrgb_paint_mode: String,
    /// `OpenRGB` paint opacity, 0..=100.
    #[serde(default = "default_paint_strength")]
    pub host_openrgb_paint_strength: u8,
    /// `OpenRGB` crossfade time in milliseconds, 0..=2500. Default 0 (instant), matching the
    /// hard-takeover default mode.
    #[serde(default)]
    pub host_openrgb_paint_fade_ms: u32,
    /// UNIVERSAL hands-off list: physical device ids excluded from ALL external paint (Chroma AND
    /// `OpenRGB`). Empty means every attached lighting-capable device is included, including future
    /// hotplug.
    #[serde(default)]
    pub host_paint_disabled_devices: Vec<String>,
    /// When on, your own lighting outranks every visitor: the base claims the OVERRIDE band, so
    /// games/tools keep painting underneath but never show (they read as suppressed). Default off
    /// (visitors compose ABOVE your base). Applies live.
    #[serde(default)]
    pub host_base_always_wins: bool,
    /// The obs-websocket Server Password (OBS → Tools → WebSocket Server Settings). Empty = a
    /// passwordless OBS server (auth off). Stored in app.toml like the rest; the `NEURON_OBS_PASSWORD`
    /// env var, when set, overrides this (a dev/headless escape hatch).
    #[serde(default)]
    pub host_obs_password: String,
    /// Briefly flash LEDs with a colour cue when DPI changes (default OFF).
    #[serde(default)]
    pub dpi_flash_enabled: bool,
    /// DPI flash colour source: "stage" (stage palette / log-DPI), "custom" (fixed hex), or "rainbow".
    #[serde(default = "default_dpi_flash_mode")]
    pub dpi_flash_mode: String,
    /// Custom DPI flash hex colour (bare RRGGBB, no '#').
    #[serde(default = "default_accent")]
    pub dpi_flash_color: String,
    /// DPI flash duration in milliseconds (clamped 100..=3000).
    #[serde(default = "default_dpi_flash_ms")]
    pub dpi_flash_ms: u32,
    /// DPI flash target scope: "mouse" (changed mouse only) or "all" (every lit device/surface).
    #[serde(default = "default_dpi_flash_scope")]
    pub dpi_flash_scope: String,
    /// DPI flash brightness scale in percent (clamped 10..=100).
    #[serde(default = "default_dpi_flash_percent")]
    pub dpi_flash_brightness: u8,
    /// DPI flash saturation scale in percent (clamped 0..=100).
    #[serde(default = "default_dpi_flash_percent")]
    pub dpi_flash_saturation: u8,
    #[serde(default)]
    pub host_openrgb_client: bool,
    #[serde(default = "default_host_openrgb_client_addr")]
    pub host_openrgb_client_addr: String,
    /// Sensa wideband tactile profile index (`0` = Kraken V4 Pro, `1` = 45–200 Hz LRA, `2` = 30–280 Hz LRA).
    #[serde(default)]
    pub haptics_profile: u8,
    /// Sensa wideband tactile intensity scale, `0.0..=1.0` (default `1.0`).
    #[serde(default = "default_haptics_intensity")]
    pub haptics_intensity: f32,
    /// Haptic device paths disabled from visitor/game vibration (empty = all participate).
    #[serde(default)]
    pub host_haptic_disabled_devices: Vec<String>,
    /// Per-device haptic gain multipliers (`0.0..=1.0`), keyed by device path.
    /// Declared near `lighting` because TOML tables must follow flat scalars.
    #[serde(default)]
    pub host_haptic_device_gains: BTreeMap<String, f32>,
    /// LIGHTING — the persisted applied effect/layer stack + chosen fps, keyed by device pid (4-digit
    /// hex). Lets each lit board resume its effect across a relaunch. Empty by default; ONLY the
    /// lighting page writes it. Declared LAST: it serialises as `[lighting.<pid>]` sub-tables, and TOML
    /// forbids a scalar after a table, so every flat pref above must come first.
    #[serde(default)]
    pub lighting: BTreeMap<String, DeviceLight>,
}

/// The default multi-notification presentation — the reflowing column (newest nearest the corner).
fn default_stack_mode() -> String {
    "stack".to_string()
}

/// How multiple live notifications present (see [`Prefs::notif_stack`]). Parsed from the pref string;
/// anything unknown falls back to [`StackMode::Stack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackMode {
    /// A reflowing column of up to 4 cards (newest nearest the corner), a `+N` tail past that.
    Stack,
    /// Exactly one card; a new note crossfade-swaps the outgoing for the incoming.
    Latest,
    /// One summary card (count + distinct-source glyph row + latest line) when >1 is live.
    Digest,
}

fn default_true() -> bool {
    true
}

fn default_chroma_paint_mode() -> String {
    "merge".to_string()
}

fn default_openrgb_paint_mode() -> String {
    "replace".to_string()
}

fn default_paint_strength() -> u8 {
    100
}

fn default_chroma_paint_fade_ms() -> u32 {
    450
}

fn default_lens_percent() -> u8 {
    100
}

fn default_dpi_flash_mode() -> String {
    "stage".to_string()
}

fn default_dpi_flash_ms() -> u32 {
    450
}

fn default_dpi_flash_scope() -> String {
    "mouse".to_string()
}

fn default_dpi_flash_percent() -> u8 {
    100
}

fn default_host_openrgb_client_addr() -> String {
    "127.0.0.1:6742".to_string()
}

fn default_haptics_intensity() -> f32 {
    1.0
}

/// Default audio-cue volume — comfortable, not loud.
fn default_notif_volume() -> f32 {
    0.7
}

/// Default audio voice — the soft pulse.
fn default_notif_sound() -> String {
    "pulse".to_string()
}

/// The voice palette slugs offered in the picker (must match `neuron::tone::Timbre::PALETTES`).
pub const NOTIF_VOICES: [&str; 3] = ["pulse", "warm", "glass"];

/// The stock phosphor accent — the default for both the UI and the weave tint.
fn default_accent() -> String {
    "4af2b0".to_string()
}

/// The house spellweaving material — Directed Intent.
fn default_material() -> String {
    "directed-intent".to_string()
}

/// The typefaces the interface can be set in; the first is the default.
pub const TYPEFACES: [&str; 2] = ["common", "classic"];

fn default_typeface() -> String {
    TYPEFACES[0].to_string()
}

/// The default notification placement — the top-right corner, out of the way (Razer-familiar).
fn default_notif_placement() -> String {
    "top-right".to_string()
}

/// Default free-placement anchor — top-right (matches the default preset).
fn default_notif_x() -> f32 {
    1.0
}
fn default_notif_y() -> f32 {
    0.0
}

/// The valid placement slugs ("custom" = a free hand-placed spot; "off" = no card).
pub const NOTIF_PLACEMENTS: [&str; 7] = [
    "off",
    "top-left",
    "top-right",
    "bottom-left",
    "bottom-right",
    "inline",
    "custom",
];

/// The canonical anchor (0..1) for a NAMED preset slug, or `None` for "custom" / "off" / junk.
pub fn notif_canonical(slug: &str) -> Option<(f32, f32)> {
    match slug {
        "top-left" => Some((0.0, 0.0)),
        "top-right" => Some((1.0, 0.0)),
        "bottom-left" => Some((0.0, 1.0)),
        "bottom-right" => Some((1.0, 1.0)),
        "inline" => Some((0.5, 0.0)),
        _ => None,
    }
}

/// The preset slug an EXACT anchor lands on (so a drag that snaps to a corner keeps its name), or
/// `None` for a genuinely free spot (which is stored as "custom").
fn notif_preset_slug(x: f32, y: f32) -> Option<&'static str> {
    let near = |a: f32, b: f32| (a - b).abs() < 0.001;
    if near(x, 0.0) && near(y, 0.0) {
        Some("top-left")
    } else if near(x, 1.0) && near(y, 0.0) {
        Some("top-right")
    } else if near(x, 0.0) && near(y, 1.0) {
        Some("bottom-left")
    } else if near(x, 1.0) && near(y, 1.0) {
        Some("bottom-right")
    } else if near(x, 0.5) && near(y, 0.0) {
        Some("inline")
    } else {
        None
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            start_minimized: true,
            ui_accent: default_accent(),
            weave_accent: default_accent(),
            weave_material: default_material(),
            typeface: default_typeface(),
            picker_v2: true,
            picker_journal: true,
            roll_mode: default_roll_mode(),
            roll_wild: default_roll_wild(),
            phoenix: true,
            notif_enabled: true,
            notif_placement: default_notif_placement(),
            notif_x: default_notif_x(),
            notif_y: default_notif_y(),
            notif_audio: true,
            notif_dpi: true,
            notif_sniper: false, // the one default-off kind — see the field doc
            notif_scroll: true,
            notif_polling: true,
            notif_brightness: true,
            notif_profile: true,
            notif_layer: true,
            notif_macro: true,
            notif_battery: true,
            notif_side_plate: true,
            notif_game: true,
            notif_update: true,
            update_auto: true,
            notif_volume: default_notif_volume(),
            notif_sound: default_notif_sound(),
            notif_panel: true,
            notif_stack: default_stack_mode(),
            host_enabled: false,
            host_chroma: true,
            host_openrgb: true,
            host_obs: false,
            host_chroma_paint_mode: default_chroma_paint_mode(),
            host_chroma_paint_strength: default_paint_strength(),
            host_chroma_paint_fade_ms: default_chroma_paint_fade_ms(),
            host_chroma_lens_hue: 0,
            host_chroma_lens_saturation: default_lens_percent(),
            host_chroma_lens_brightness: default_lens_percent(),
            host_openrgb_paint_mode: default_openrgb_paint_mode(),
            host_openrgb_paint_strength: default_paint_strength(),
            host_openrgb_paint_fade_ms: 0,
            host_paint_disabled_devices: Vec::new(),
            host_base_always_wins: false,
            host_obs_password: String::new(),
            dpi_flash_enabled: false,
            dpi_flash_mode: default_dpi_flash_mode(),
            dpi_flash_color: default_accent(),
            dpi_flash_ms: default_dpi_flash_ms(),
            dpi_flash_scope: default_dpi_flash_scope(),
            dpi_flash_brightness: default_dpi_flash_percent(),
            dpi_flash_saturation: default_dpi_flash_percent(),
            host_openrgb_client: false,
            host_openrgb_client_addr: default_host_openrgb_client_addr(),
            haptics_profile: 0,
            haptics_intensity: default_haptics_intensity(),
            host_haptic_disabled_devices: Vec::new(),
            host_haptic_device_gains: BTreeMap::new(),
            lighting: BTreeMap::new(),
        }
    }
}

// Serializes on-disk `app.toml` writes (both async background flushes and explicit `Prefs::save`).
static PREFS_TRANSACTION: Mutex<()> = Mutex::new(());
static LIGHTING_SNAPSHOT: OnceLock<Mutex<std::collections::BTreeMap<String, DeviceLight>>> = OnceLock::new();
static PREFS_GEN: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static TEST_PERSIST_DELAY_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TEST_PERSIST_WRITES: AtomicU64 = AtomicU64::new(0);

struct PendingPersist {
    path: PathBuf,
    gen: u64,
    rev: u64,
    snapshot: Arc<Prefs>,
}

struct PrefsStore {
    path: PathBuf,
    gen: u64,
    loaded: bool,
    on_disk: bool,
    current: Arc<Prefs>,
    desired_rev: u64,
    persisted_rev: u64,
    failed_rev: u64,
    pending: Option<PendingPersist>,
    last_error: Option<String>,
    worker_started: bool,
}

impl PrefsStore {
    fn empty() -> Self {
        Self {
            path: PathBuf::new(),
            gen: u64::MAX,
            loaded: false,
            on_disk: false,
            current: Arc::new(Prefs::default()),
            desired_rev: 0,
            persisted_rev: 0,
            failed_rev: 0,
            pending: None,
            last_error: None,
            worker_started: false,
        }
    }
}

static PREFS_STORE: OnceLock<Mutex<PrefsStore>> = OnceLock::new();
static PREFS_PERSIST_CV: OnceLock<Condvar> = OnceLock::new();

fn prefs_store() -> &'static Mutex<PrefsStore> {
    PREFS_STORE.get_or_init(|| Mutex::new(PrefsStore::empty()))
}

fn prefs_cv() -> &'static Condvar {
    PREFS_PERSIST_CV.get_or_init(Condvar::new)
}

fn update_lighting_snapshot(lighting: &BTreeMap<String, DeviceLight>) {
    *LIGHTING_SNAPSHOT
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = lighting.clone();
}

fn resolved_prefs_path() -> PathBuf {
    let p = Prefs::path();
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map_or_else(|_| p.clone(), |cwd| cwd.join(&p))
    }
}

fn ensure_store_loaded() -> Arc<Prefs> {
    let path = resolved_prefs_path();
    let gen = PREFS_GEN.load(Ordering::Acquire);
    {
        let store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if store.loaded && store.path == path && store.gen == gen {
            return Arc::clone(&store.current);
        }
    }
    // Load from disk completely outside `PREFS_STORE` so concurrent cached readers never stall.
    let loaded = Arc::new(Prefs::load());
    let mut store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if PREFS_GEN.load(Ordering::Acquire) == gen && resolved_prefs_path() == path {
        if !store.loaded || store.path != path || store.gen != gen {
            store.path = path;
            store.gen = gen;
            store.loaded = true;
            store.on_disk = store.path.exists();
            store.current = Arc::clone(&loaded);
            store.desired_rev = 0;
            store.persisted_rev = 0;
            store.failed_rev = 0;
            store.pending = None;
            store.last_error = None;
            update_lighting_snapshot(&loaded.lighting);
        }
        return Arc::clone(&store.current);
    }
    loaded
}

fn persist_snapshot_to_disk(path: &std::path::Path, gen: u64, snapshot: &Prefs) -> Result<bool, String> {
    #[cfg(test)]
    {
        let delay = TEST_PERSIST_DELAY_MS.load(Ordering::Acquire);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        TEST_PERSIST_WRITES.fetch_add(1, Ordering::AcqRel);
    }
    let _tx = PREFS_TRANSACTION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if PREFS_GEN.load(Ordering::Acquire) != gen {
        return Ok(false);
    }
    let body = toml::to_string_pretty(snapshot).map_err(|e| e.to_string())?;
    neuron::salvage::atomic_write(path, body.as_bytes())
        .map(|()| true)
        .map_err(|e| e.to_string())
}

fn prefs_persist_worker_loop() {
    let store_lock = prefs_store();
    let cv = prefs_cv();
    loop {
        let job = {
            let mut store = store_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while store.pending.is_none() {
                store = cv.wait(store).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            store.pending.take()
        };
        let Some(job) = job else { continue };
        let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            persist_snapshot_to_disk(&job.path, job.gen, &job.snapshot)
        })) {
            Ok(inner) => inner,
            Err(_) => Err("background preferences writer panicked".into()),
        };
        let mut store = store_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if store.path == job.path
            && store.gen == job.gen
            && PREFS_GEN.load(Ordering::Acquire) == job.gen
        {
            match res {
                Ok(true) => {
                    if job.rev > store.persisted_rev {
                        store.persisted_rev = job.rev;
                    }
                    store.on_disk = true;
                    store.last_error = None;
                }
                Ok(false) => {}
                Err(e) => {
                    if job.rev > store.failed_rev {
                        store.failed_rev = job.rev;
                    }
                    eprintln!("neuron: app.toml background save failed: {e}");
                    store.last_error = Some(e);
                }
            }
        }
        cv.notify_all();
    }
}

/// Authoritative in-memory mutation + coalesced background persistence.
///
/// Updates the live in-memory `Prefs` snapshot immediately under a brief non-I/O lock, bumps the
/// monotonic desired revision, and wakes the `neuron-prefs-io` background worker to durably write
/// the latest snapshot via `atomic_write` (`sync_all`). Never blocks the caller on disk I/O.
fn mutate_async<R>(mutator: impl FnOnce(&mut Prefs) -> (bool, R)) -> R {
    let _ = ensure_store_loaded();
    let mut should_spawn = false;
    let out = {
        let mut store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let path = resolved_prefs_path();
            let gen = PREFS_GEN.load(Ordering::Acquire);
            if store.loaded && store.path == path && store.gen == gen {
                break;
            }
            drop(store);
            let _ = ensure_store_loaded();
            store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let mut next = Prefs::clone(&store.current);
        let (changed, result) = mutator(&mut next);
        if changed || !store.on_disk {
            let snap = Arc::new(next);
            store.current = Arc::clone(&snap);
            update_lighting_snapshot(&snap.lighting);
            store.desired_rev = store.desired_rev.saturating_add(1);
            store.pending = Some(PendingPersist {
                path: store.path.clone(),
                gen: store.gen,
                rev: store.desired_rev,
                snapshot: snap,
            });
            if !store.worker_started {
                store.worker_started = true;
                should_spawn = true;
            }
            prefs_cv().notify_all();
        }
        result
    };
    if should_spawn && !crate::worker::spawn_detached("neuron-prefs-io", prefs_persist_worker_loop) {
        let mut store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        store.worker_started = false;
        store.failed_rev = store.failed_rev.max(store.desired_rev);
        store.pending = None;
        store.last_error = Some("failed to spawn background preferences writer".into());
        prefs_cv().notify_all();
    }
    out
}

/// Wait until all queued background preference mutations for the current run root have been
/// flushed to disk (or `timeout` expires). Called on clean shutdown so no in-memory preference
/// edit is stranded.
pub fn flush_blocking(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let store_lock = prefs_store();
    let cv = prefs_cv();
    let cur_path = resolved_prefs_path();
    let cur_gen = PREFS_GEN.load(Ordering::Acquire);
    let mut store = store_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !store.loaded || store.path != cur_path || store.gen != cur_gen {
        return true;
    }
    let target_path = store.path.clone();
    let target_gen = store.gen;
    let target_rev = store.desired_rev;
    while store.path == target_path
        && store.gen == target_gen
        && PREFS_GEN.load(Ordering::Acquire) == target_gen
        && store.persisted_rev < target_rev
    {
        if store.last_error.is_some() && store.pending.is_none() && store.failed_rev >= target_rev {
            return false;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let (next_store, wait_res) = cv
            .wait_timeout(store, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store = next_store;
        if store.path == target_path
            && store.gen == target_gen
            && PREFS_GEN.load(Ordering::Acquire) == target_gen
            && store.persisted_rev < target_rev
            && ((store.last_error.is_some() && store.pending.is_none() && store.failed_rev >= target_rev)
                || wait_res.timed_out())
        {
            return false;
        }
    }
    if target_rev == 0 {
        return true;
    }
    store.path == target_path
        && store.gen == target_gen
        && PREFS_GEN.load(Ordering::Acquire) == target_gen
        && store.persisted_rev >= target_rev
}

/// Latest background persistence error, if any (cleared on the next successful flush).
#[allow(dead_code)]
pub fn last_persist_error() -> Option<String> {
    prefs_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last_error
        .clone()
}

impl Prefs {
    /// The prefs file path (in the run root, like the rest of the config).
    pub fn path() -> PathBuf {
        neuron::runroot::run_root().join("app.toml")
    }

    /// Load the prefs (never errors). An absent file yields all-defaults silently (normal first run).
    /// A file that EXISTS but doesn't fully parse is SALVAGED field-by-field rather than discarded: one
    /// bad value (a typo'd number, a hand-edit, a type that shifted during pre-release shaping) defaults
    /// only ITSELF while every sibling pref — accents, safety/notification gates, the lighting stack —
    /// is kept. Each salvaged-to-default part warns by name, so a corrupt config is visible, not a
    /// silent reset. Unified onto the shared [`neuron::salvage::SalvageLoad`] mechanism: a degraded load
    /// also copies the original to `app.toml.bad` BEFORE returning, so a later `save` (which would
    /// persist the salvaged-with-parts-reset struct) can never destroy the user's original bytes.
    pub fn load() -> Self {
        let path = resolved_prefs_path();
        let gen = PREFS_GEN.load(Ordering::Acquire);
        let loaded = <Self as neuron::salvage::SalvageLoad>::load();
        if let Some(lock) = PREFS_STORE.get() {
            let mut store = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if store.pending.is_none()
                && store.desired_rev == store.persisted_rev
                && PREFS_GEN.load(Ordering::Acquire) == gen
                && resolved_prefs_path() == path
            {
                let snap = Arc::new(loaded.clone());
                store.path = path;
                store.gen = gen;
                store.loaded = true;
                store.on_disk = store.path.exists();
                store.current = snap;
                update_lighting_snapshot(&loaded.lighting);
            }
        }
        loaded
    }

    /// Rebuild [`Prefs`] from a parsed TOML table, salvaging field by field: each pref that fails to
    /// deserialize (wrong type, out-of-range, …) falls back to its OWN default while every sibling that
    /// parses is kept; a missing field defaults silently, a present-but-bad one warns by name. This is
    /// the resilient slow path [`load`](Self::load) drops to when a whole-struct parse fails.
    fn from_table_salvaging(table: &toml::Table) -> Self {
        let mut p = Prefs::default();
        // Each pref: if present, deserialize it on its own; on failure keep the default and warn. The
        // target type (so `try_into` knows what to build) is inferred from the assigned field.
        macro_rules! salvage {
            ($key:literal, $field:ident) => {
                if let Some(v) = table.get($key) {
                    match v.clone().try_into() {
                        Ok(parsed) => p.$field = parsed,
                        Err(e) => eprintln!(
                            "neuron: app.toml `{}` is malformed ({e}); keeping the default",
                            $key
                        ),
                    }
                }
            };
        }
        salvage!("start_minimized", start_minimized);
        salvage!("ui_accent", ui_accent);
        salvage!("weave_accent", weave_accent);
        salvage!("weave_material", weave_material);
        salvage!("typeface", typeface);
        salvage!("picker_v2", picker_v2);
        salvage!("picker_journal", picker_journal);
        salvage!("roll_mode", roll_mode);
        salvage!("roll_wild", roll_wild);
        salvage!("phoenix", phoenix);
        salvage!("notif_enabled", notif_enabled);
        salvage!("notif_placement", notif_placement);
        salvage!("notif_x", notif_x);
        salvage!("notif_y", notif_y);
        salvage!("notif_audio", notif_audio);
        salvage!("notif_dpi", notif_dpi);
        salvage!("notif_sniper", notif_sniper);
        salvage!("notif_scroll", notif_scroll);
        salvage!("notif_polling", notif_polling);
        salvage!("notif_brightness", notif_brightness);
        salvage!("notif_profile", notif_profile);
        salvage!("notif_layer", notif_layer);
        salvage!("notif_macro", notif_macro);
        salvage!("notif_battery", notif_battery);
        salvage!("notif_side_plate", notif_side_plate);
        salvage!("notif_game", notif_game);
        salvage!("notif_update", notif_update);
        salvage!("update_auto", update_auto);
        salvage!("notif_volume", notif_volume);
        salvage!("notif_sound", notif_sound);
        salvage!("notif_panel", notif_panel);
        salvage!("notif_stack", notif_stack);
        salvage!("host_enabled", host_enabled);
        salvage!("host_chroma", host_chroma);
        salvage!("host_openrgb", host_openrgb);
        salvage!("host_obs", host_obs);
        salvage!("host_chroma_paint_mode", host_chroma_paint_mode);
        salvage!("host_chroma_paint_strength", host_chroma_paint_strength);
        salvage!("host_chroma_paint_fade_ms", host_chroma_paint_fade_ms);
        salvage!("host_chroma_lens_hue", host_chroma_lens_hue);
        salvage!("host_chroma_lens_saturation", host_chroma_lens_saturation);
        salvage!("host_chroma_lens_brightness", host_chroma_lens_brightness);
        salvage!("host_openrgb_paint_mode", host_openrgb_paint_mode);
        salvage!("host_openrgb_paint_strength", host_openrgb_paint_strength);
        salvage!("host_openrgb_paint_fade_ms", host_openrgb_paint_fade_ms);
        salvage!("host_paint_disabled_devices", host_paint_disabled_devices);
        salvage!("host_base_always_wins", host_base_always_wins);
        salvage!("host_obs_password", host_obs_password);
        salvage!("dpi_flash_enabled", dpi_flash_enabled);
        salvage!("dpi_flash_mode", dpi_flash_mode);
        salvage!("dpi_flash_color", dpi_flash_color);
        salvage!("dpi_flash_ms", dpi_flash_ms);
        salvage!("dpi_flash_scope", dpi_flash_scope);
        salvage!("dpi_flash_brightness", dpi_flash_brightness);
        salvage!("dpi_flash_saturation", dpi_flash_saturation);
        salvage!("host_openrgb_client", host_openrgb_client);
        salvage!("host_openrgb_client_addr", host_openrgb_client_addr);
        salvage!("haptics_profile", haptics_profile);
        salvage!("haptics_intensity", haptics_intensity);
        salvage!("host_haptic_disabled_devices", host_haptic_disabled_devices);
        if let Some(v) = table.get("host_haptic_device_gains").and_then(toml::Value::as_table) {
            p.host_haptic_device_gains = v
                .iter()
                .filter_map(|(k, val)| {
                    let f = val.as_float().or_else(|| val.as_integer().map(|i| i as f64))? as f32;
                    f.is_finite().then(|| (k.clone(), f.clamp(0.0, 1.0)))
                })
                .collect();
        }
        // `lighting` is a per-device map — salvage it board-by-board so one corrupt record drops only
        // itself, not every other saved stack.
        if let Some(v) = table.get("lighting") {
            p.lighting = salvage_lighting(v);
        }
        p
    }

    /// Synchronously persist `self` to `app.toml` and publish it into the authoritative in-memory
    /// store. Interactive UI toggles should use the `set_*` helpers instead (which update in-memory
    /// state immediately and flush on `neuron-prefs-io`).
    #[cfg(test)]
    pub fn save(&self) -> Result<(), String> {
        let gen = PREFS_GEN.load(Ordering::Acquire);
        let path = resolved_prefs_path();
        let entry_rev = {
            let store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (store.path == path && store.gen == gen).then_some(store.desired_rev)
        };
        {
            let _tx = PREFS_TRANSACTION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
            neuron::salvage::atomic_write(&path, body.as_bytes()).map_err(|e| e.to_string())?;
        }
        if PREFS_GEN.load(Ordering::Acquire) == gen && resolved_prefs_path() == path {
            let snap = Arc::new(self.clone());
            let mut store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let uncontended = match entry_rev {
                Some(rev) => store.desired_rev == rev && store.pending.is_none(),
                None => store.pending.is_none() && store.desired_rev == store.persisted_rev,
            };
            if PREFS_GEN.load(Ordering::Acquire) == gen && uncontended {
                store.path = path;
                store.gen = gen;
                store.loaded = true;
                store.on_disk = true;
                store.current = Arc::clone(&snap);
                store.desired_rev = store.desired_rev.saturating_add(1);
                store.persisted_rev = store.desired_rev;
                store.pending = None;
                store.last_error = None;
                update_lighting_snapshot(&snap.lighting);
                prefs_cv().notify_all();
            }
        }
        Ok(())
    }

    /// Read from the authoritative in-memory `Prefs` snapshot (zero disk I/O after first load;
    /// reloads only if `invalidate_cache()` bumps `PREFS_GEN` or the run-dir path changes). The
    /// `Arc<Prefs>` is cloned out before releasing the lock so `f` runs completely lock-free.
    pub fn with_cached<R>(f: impl FnOnce(&Prefs) -> R) -> R {
        let snap = ensure_store_loaded();
        f(&snap)
    }

    pub fn load_cached() -> Prefs {
        Self::with_cached(Prefs::clone)
    }

    /// The card's anchor as a fraction of the monitor work-area (0..1). A named preset resolves to
    /// its canonical corner/edge (so an older file — or one hand-edited to a preset — always lands
    /// right); "custom" reads the free `notif_x`/`notif_y`; "off" still yields a position (its last
    /// spot) for the UI puck — `notif_place_xy` is what gates whether a card actually shows.
    pub fn notif_xy(&self) -> (f32, f32) {
        notif_canonical(&self.notif_placement)
            .unwrap_or((self.notif_x.clamp(0.0, 1.0), self.notif_y.clamp(0.0, 1.0)))
    }

    /// The card anchor (0..1) when a card SHOULD show, or `None` for "off" (audio-only / nothing).
    pub fn notif_place_xy(&self) -> Option<(f32, f32)> {
        if self.notif_placement == "off" {
            None
        } else {
            Some(self.notif_xy())
        }
    }

    /// How multiple live notifications present, parsed to the [`StackMode`] enum (unknown → Stack).
    pub fn notif_stack_mode(&self) -> StackMode {
        match self.notif_stack.as_str() {
            "latest" => StackMode::Latest,
            "digest" => StackMode::Digest,
            _ => StackMode::Stack,
        }
    }

    /// Is this confirmation kind gated ON? (A macro's NOTIFY card is opt-in at the binding AND honours
    /// the `notif_macro` gate here; a macro's ASK prompt is never routed through this gate.)
    #[inline]
    pub fn notif_kind_on(&self, kind: neuron::confirm::Kind) -> bool {
        use neuron::confirm::Kind;
        match kind {
            Kind::Dpi => self.notif_dpi,
            Kind::Sniper => self.notif_sniper,
            Kind::Scroll => self.notif_scroll,
            Kind::Polling => self.notif_polling,
            Kind::Brightness => self.notif_brightness,
            Kind::Profile => self.notif_profile,
            Kind::Layer => self.notif_layer,
            Kind::Macro => self.notif_macro,
            Kind::Battery => self.notif_battery,
            Kind::SidePlate => self.notif_side_plate,
            Kind::Game => self.notif_game,
            Kind::Update => self.notif_update,
        }
    }
}

impl neuron::salvage::SalvageLoad for Prefs {
    const FILE: &'static str = "app.toml";
    fn path() -> PathBuf {
        neuron::runroot::run_root().join("app.toml")
    }
    fn salvage(table: &toml::Table) -> Self {
        // the existing field-by-field body (scalars + the per-device lighting map); the shared
        // provided `load()` wraps it with the fast path and the `.bad` backup-on-degraded-load.
        Self::from_table_salvaging(table)
    }
}

/// Salvage the per-device lighting map: parse it whole first, and only if that fails fall to a
/// board-by-board rebuild, so a single corrupt device record defaults only itself and every other
/// saved stack survives. A `lighting` value that isn't a table at all yields an empty map. Drops are
/// warned by device key, never silent.
fn salvage_lighting(v: &toml::Value) -> BTreeMap<String, DeviceLight> {
    // whole-map fast path
    let whole: Result<BTreeMap<String, DeviceLight>, _> = v.clone().try_into();
    if let Ok(map) = whole {
        return map;
    }
    let mut out = BTreeMap::new();
    match v.as_table() {
        Some(table) => {
            for (pid, light) in table {
                let parsed: Result<DeviceLight, _> = light.clone().try_into();
                match parsed {
                    Ok(d) => {
                        out.insert(pid.clone(), d);
                    }
                    Err(e) => eprintln!(
                        "neuron: app.toml `[lighting.{pid}]` is malformed ({e}); dropping that board's saved lighting"
                    ),
                }
            }
        }
        None => eprintln!("neuron: app.toml `lighting` is not a table; dropping all saved lighting"),
    }
    out
}

/// Convenience: read just the start-minimized flag (the one `main` consults at launch).
pub fn start_minimized() -> bool {
    Prefs::with_cached(|p| p.start_minimized)
}

/// Which colour picker the spectrum editor shows.
pub fn picker_v2() -> bool {
    Prefs::with_cached(|p| p.picker_v2)
}

/// Whether colour picks are recorded to the run root for training a colour model.
pub fn picker_journal() -> bool {
    Prefs::with_cached(|p| p.picker_journal)
}

fn default_roll_mode() -> String {
    "around".into()
}

fn default_roll_wild() -> String {
    "lively".into()
}

/// The roll button's mode and wildness, by name.
pub fn roll_choice() -> (String, String) {
    Prefs::with_cached(|p| (p.roll_mode.clone(), p.roll_wild.clone()))
}

/// Persist the roll button's mode and wildness (immediate in-memory + coalesced background flush).
pub fn set_roll_choice(mode: &str, wild: &str) {
    mutate_async(|p| {
        let changed = p.roll_mode != mode || p.roll_wild != wild;
        if changed {
            p.roll_mode = mode.to_string();
            p.roll_wild = wild.to_string();
        }
        (changed, ())
    });
}

/// Persist the colour picker choice (immediate in-memory + coalesced background flush).
pub fn set_picker_v2(v: bool) {
    mutate_async(|p| {
        let changed = p.picker_v2 != v;
        p.picker_v2 = v;
        (changed, ())
    });
}

/// Convenience: persist the start-minimized flag, returning a user-facing status line.
pub fn set_start_minimized(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.start_minimized != v;
        p.start_minimized = v;
        (
            changed,
            format!(
                "start-minimized {} (saved to app.toml)",
                if v { "enabled" } else { "disabled" }
            ),
        )
    })
}

/// Normalize a hex colour string to a bare 6-digit RRGGBB (drops a leading '#', upper/lowercases as
/// given, validates it's 6 hex digits). Returns the stock accent for anything unparseable, so a junk
/// pref never leaves the UI un-tinted.
pub fn normalize_hex(s: &str) -> String {
    let t = s.trim().trim_start_matches('#');
    if t.len() == 6 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        t.to_ascii_lowercase()
    } else {
        default_accent()
    }
}

/// Read the saved interface accent (bare RRGGBB).
pub fn ui_accent() -> String {
    Prefs::with_cached(|p| normalize_hex(&p.ui_accent))
}

/// Persist the interface accent (bare RRGGBB), returning a user-facing status line.
pub fn set_ui_accent(hex: &str) -> String {
    let v = normalize_hex(hex);
    mutate_async(|p| {
        let changed = p.ui_accent != v;
        p.ui_accent.clone_from(&v);
        (changed, format!("interface accent → #{v} (saved to app.toml)"))
    })
}

/// Read the saved weave (spellweaving cast) accent (bare RRGGBB).
pub fn weave_accent() -> String {
    Prefs::with_cached(|p| normalize_hex(&p.weave_accent))
}

/// Persist the weave accent (bare RRGGBB), returning a user-facing status line.
pub fn set_weave_accent(hex: &str) -> String {
    let v = normalize_hex(hex);
    mutate_async(|p| {
        let changed = p.weave_accent != v;
        p.weave_accent.clone_from(&v);
        (changed, format!("weave accent → #{v} (saved to app.toml)"))
    })
}

/// Read the saved spellweaving material slug (e.g. "fluid-thought").
pub fn weave_material() -> String {
    Prefs::with_cached(|p| p.weave_material.clone())
}

/// Persist the spellweaving material slug, returning a user-facing status line.
pub fn set_weave_material(slug: &str) -> String {
    mutate_async(|p| {
        let changed = p.weave_material != slug;
        if changed {
            p.weave_material = slug.to_string();
        }
        (changed, format!("spellweaving material → {slug} (saved to app.toml)"))
    })
}

/// The saved interface typeface; an unknown name reads as the default.
pub fn typeface() -> String {
    Prefs::with_cached(|p| {
        if TYPEFACES.contains(&p.typeface.as_str()) {
            p.typeface.clone()
        } else {
            default_typeface()
        }
    })
}

/// Persist the interface typeface, returning a user-facing status line.
pub fn set_typeface(slug: &str) -> String {
    if !TYPEFACES.contains(&slug) {
        return format!("no typeface called {slug}");
    }
    mutate_async(|p| {
        let changed = p.typeface != slug;
        if changed {
            p.typeface = slug.to_string();
        }
        (
            changed,
            format!("typeface → {}", if slug == "classic" { "Consolas" } else { "Common Sans" }),
        )
    })
}

/// Read the automatic update-check preference (default ON).
pub fn update_auto() -> bool {
    Prefs::with_cached(|p| p.update_auto)
}

/// Persist the automatic update-check preference, returning a user-facing status line.
pub fn set_update_auto(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.update_auto != v;
        p.update_auto = v;
        (changed, format!("automatic update checks {}", if v { "on" } else { "off" }))
    })
}

/// Read the PHOENIX auto-restart preference (default ON).
pub fn phoenix() -> bool {
    Prefs::with_cached(|p| p.phoenix)
}

/// Persist the PHOENIX preference, returning a user-facing status line.
pub fn set_phoenix(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.phoenix != v;
        p.phoenix = v;
        (
            changed,
            format!(
                "crash auto-restart {} (applies next launch)",
                if v { "armed" } else { "disarmed" }
            ),
        )
    })
}

/// Read the notifications master switch (default ON).
pub fn notif_enabled() -> bool {
    Prefs::with_cached(|p| p.notif_enabled)
}

/// Persist the notifications master switch, returning a user-facing status line.
pub fn set_notif_enabled(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.notif_enabled != v;
        p.notif_enabled = v;
        (changed, format!("notifications {}", if v { "on" } else { "off" }))
    })
}

/// Read the notification placement slug (validated; falls back to the default for junk).
pub fn notif_placement() -> String {
    Prefs::with_cached(|p| {
        if NOTIF_PLACEMENTS.contains(&p.notif_placement.as_str()) {
            p.notif_placement.clone()
        } else {
            default_notif_placement()
        }
    })
}

/// Persist the notification placement slug, returning a user-facing status line.
pub fn set_notif_placement(slug: &str) -> String {
    if !NOTIF_PLACEMENTS.contains(&slug) {
        return format!("invalid placement '{slug}'");
    }
    mutate_async(|p| {
        let canonical = notif_canonical(slug);
        let changed = p.notif_placement != slug
            || canonical.is_some_and(|(x, y)| (p.notif_x - x).abs() > f32::EPSILON || (p.notif_y - y).abs() > f32::EPSILON);
        p.notif_placement = slug.to_string();
        // a named preset also pins the free anchor to its canonical spot, so "off" remembers a real
        // place and the UI puck can never disagree with the slug.
        if let Some((x, y)) = canonical {
            p.notif_x = x;
            p.notif_y = y;
        }
        (changed, format!("notification placement → {slug}"))
    })
}

/// Persist a HAND-PLACED card anchor (0..1, fractions of the work-area). An exact preset spot keeps
/// its named slug (so the UI lights that preset and the readout reads "top-right"); anything else is
/// a free "custom" position. This is the single write path the draggable placer commits through.
pub fn set_notif_pos(x: f32, y: f32) -> String {
    let x = x.clamp(0.0, 1.0);
    let y = y.clamp(0.0, 1.0);
    let slug = notif_preset_slug(x, y).unwrap_or("custom");
    mutate_async(|p| {
        let changed = p.notif_placement != slug
            || (p.notif_x - x).abs() > f32::EPSILON
            || (p.notif_y - y).abs() > f32::EPSILON;
        p.notif_placement = slug.to_string();
        p.notif_x = x;
        p.notif_y = y;
        (
            changed,
            format!(
                "notification placement → {slug} ({:.0}%, {:.0}%)",
                x * 100.0,
                y * 100.0
            ),
        )
    })
}

/// The resolved card anchor (0..1) for the UI puck.
pub fn notif_pos() -> (f32, f32) {
    Prefs::with_cached(Prefs::notif_xy)
}

/// Read the notification audio-cue flag (default ON).
pub fn notif_audio() -> bool {
    Prefs::with_cached(|p| p.notif_audio)
}

/// Persist the notification audio-cue flag, returning a user-facing status line.
pub fn set_notif_audio(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.notif_audio != v;
        p.notif_audio = v;
        (changed, format!("notification audio {}", if v { "on" } else { "off" }))
    })
}

/// Persist one per-event gate by slug, returning a user-facing status line.
pub fn set_notif_event(slug: &str, v: bool) -> String {
    mutate_async(|p| {
        let slot = match slug {
            "dpi" => &mut p.notif_dpi,
            "sniper" => &mut p.notif_sniper,
            "scroll" => &mut p.notif_scroll,
            "polling" => &mut p.notif_polling,
            "brightness" => &mut p.notif_brightness,
            "profile" => &mut p.notif_profile,
            "layer" => &mut p.notif_layer,
            "macro" => &mut p.notif_macro,
            "battery" => &mut p.notif_battery,
            "side_plate" => &mut p.notif_side_plate,
            "game" => &mut p.notif_game,
            "update" => &mut p.notif_update,
            _ => return (false, format!("unknown notify event '{slug}'")),
        };
        let changed = *slot != v;
        *slot = v;
        (changed, format!("notify {slug} {}", if v { "on" } else { "off" }))
    })
}

/// Read the WHEN-SEVERAL-LAND presentation mode ("stack" | "latest" | "digest").
pub fn notif_stack() -> String {
    Prefs::with_cached(|p| p.notif_stack.clone())
}

/// Persist the WHEN-SEVERAL-LAND presentation mode, returning a user-facing status line.
pub fn set_notif_stack(mode: &str) -> String {
    if !matches!(mode, "stack" | "latest" | "digest") {
        return format!("unknown stack mode '{mode}'");
    }
    mutate_async(|p| {
        let changed = p.notif_stack != mode;
        if changed {
            p.notif_stack = mode.to_string();
        }
        (changed, format!("when several land: {mode}"))
    })
}

/// Read the audio-cue volume (0..1, default 0.7).
pub fn notif_volume() -> f32 {
    Prefs::with_cached(|p| p.notif_volume.clamp(0.0, 1.0))
}

/// Persist the audio-cue volume, returning a user-facing status line.
pub fn set_notif_volume(v: f32) -> String {
    let v = v.clamp(0.0, 1.0);
    mutate_async(|p| {
        let changed = (p.notif_volume - v).abs() > f32::EPSILON;
        p.notif_volume = v;
        (changed, format!("notification volume → {}%", (v * 100.0).round() as i32))
    })
}

/// Read the audio voice slug (validated against the palette; junk falls back to the default).
pub fn notif_sound() -> String {
    Prefs::with_cached(|p| {
        if NOTIF_VOICES.contains(&p.notif_sound.as_str()) {
            p.notif_sound.clone()
        } else {
            default_notif_sound()
        }
    })
}

/// Persist the audio voice slug, returning a user-facing status line.
pub fn set_notif_sound(slug: &str) -> String {
    if !NOTIF_VOICES.contains(&slug) {
        return format!("unknown voice '{slug}'");
    }
    mutate_async(|p| {
        let changed = p.notif_sound != slug;
        if changed {
            p.notif_sound = slug.to_string();
        }
        (changed, format!("notification voice → {slug}"))
    })
}

/// Read the card-background flag (default ON).
pub fn notif_panel() -> bool {
    Prefs::with_cached(|p| p.notif_panel)
}

/// Persist the card-background flag, returning a user-facing status line.
pub fn set_notif_panel(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.notif_panel != v;
        p.notif_panel = v;
        (changed, format!("notification background {}", if v { "on" } else { "off" }))
    })
}

/// Read the CONNECTIONS master switch (default OFF — a conscious opt-in).
pub fn host_enabled() -> bool {
    Prefs::with_cached(|p| p.host_enabled)
}

/// Persist the CONNECTIONS master switch, returning a user-facing status line.
pub fn set_host_enabled(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_enabled != v;
        p.host_enabled = v;
        (changed, format!("connections {}", if v { "open" } else { "closed" }))
    })
}

/// Read the Chroma (games) protocol gate (default ON; meaningful only while connections are open).
pub fn host_chroma() -> bool {
    Prefs::with_cached(|p| p.host_chroma)
}

/// Persist the Chroma protocol gate, returning a user-facing status line.
pub fn set_host_chroma(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_chroma != v;
        p.host_chroma = v;
        (changed, format!("chroma (games) {}", if v { "on" } else { "off" }))
    })
}

/// Read the `OpenRGB` (tools) protocol gate (default ON; meaningful only while connections are open).
pub fn host_openrgb() -> bool {
    Prefs::with_cached(|p| p.host_openrgb)
}

/// Persist the `OpenRGB` protocol gate, returning a user-facing status line.
pub fn set_host_openrgb(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_openrgb != v;
        p.host_openrgb = v;
        (changed, format!("openrgb (tools) {}", if v { "on" } else { "off" }))
    })
}

/// Read the `OpenRGB` client connect gate (default OFF; meaningful while connections are open).
pub fn host_openrgb_client() -> bool {
    Prefs::with_cached(|p| p.host_openrgb_client)
}

/// Persist the `OpenRGB` client connect gate, returning a user-facing status line.
pub fn set_host_openrgb_client(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_openrgb_client != v;
        p.host_openrgb_client = v;
        (changed, format!("openrgb client {}", if v { "on" } else { "off" }))
    })
}

/// Read the external `OpenRGB` server socket address (defaults to `127.0.0.1:6742`).
pub fn host_openrgb_client_addr() -> String {
    let raw = Prefs::with_cached(|p| p.host_openrgb_client_addr.clone());
    if raw.trim().is_empty() {
        default_host_openrgb_client_addr()
    } else {
        raw.trim().to_string()
    }
}

/// Persist the external `OpenRGB` server address, returning a user-facing status line.
pub fn set_host_openrgb_client_addr(v: &str) -> String {
    let addr = if v.trim().is_empty() {
        default_host_openrgb_client_addr()
    } else {
        v.trim().to_string()
    };
    mutate_async(|p| {
        let changed = p.host_openrgb_client_addr != addr;
        p.host_openrgb_client_addr.clone_from(&addr);
        (changed, format!("openrgb client address → {addr}"))
    })
}

/// Read the persisted Sensa wideband tactile profile index (`0..=2`).
pub fn haptics_profile() -> u8 {
    Prefs::with_cached(|p| p.haptics_profile.min(2))
}

/// Persist the Sensa wideband tactile profile index (`0..=2`).
pub fn set_haptics_profile(idx: u8) -> String {
    let clamped = idx.min(2);
    mutate_async(|p| {
        let changed = p.haptics_profile != clamped;
        p.haptics_profile = clamped;
        (changed, format!("haptics profile → {clamped}"))
    })
}

/// Read the persisted Sensa wideband tactile intensity scale (`0.0..=1.0`).
pub fn haptics_intensity() -> f32 {
    let raw = Prefs::with_cached(|p| p.haptics_intensity);
    if raw.is_finite() { raw.clamp(0.0, 1.0) } else { default_haptics_intensity() }
}

/// Persist the Sensa wideband tactile intensity scale (`0.0..=1.0`).
pub fn set_haptics_intensity(scale: f32) -> String {
    let clamped = if scale.is_finite() { scale.clamp(0.0, 1.0) } else { default_haptics_intensity() };
    mutate_async(|p| {
        let changed = (p.haptics_intensity - clamped).abs() > f32::EPSILON;
        p.haptics_intensity = clamped;
        (changed, format!("haptics intensity → {:.0}%", clamped * 100.0))
    })
}

/// Read the OBS connect gate (default OFF; meaningful only while connections are open).
pub fn host_obs() -> bool {
    Prefs::with_cached(|p| p.host_obs)
}

/// Persist the OBS connect gate, returning a user-facing status line.
pub fn set_host_obs(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_obs != v;
        p.host_obs = v;
        (changed, format!("obs {}", if v { "connecting" } else { "disconnected" }))
    })
}

/// Read the OBS server password FOR RUNTIME AUTH — env `NEURON_OBS_PASSWORD` overrides the saved
/// pref (the dev/headless escape hatch). Do NOT use this to seed the UI: an env-only secret must
/// stay ephemeral (see [`host_obs_password_saved`]).
pub fn host_obs_password() -> String {
    std::env::var("NEURON_OBS_PASSWORD").unwrap_or_else(|_| Prefs::with_cached(|p| p.host_obs_password.clone()))
}

/// The SAVED OBS password only (never the env override) — what the settings field shows and edits.
/// Keeping the env value out of the UI is what keeps an env-only secret from being surfaced and,
/// one save-click later, persisted into app.toml.
pub fn host_obs_password_saved() -> String {
    Prefs::with_cached(|p| p.host_obs_password.clone())
}

/// Persist the OBS server password, returning a user-facing status line (never echoes the secret).
pub fn set_host_obs_password(v: &str) -> String {
    mutate_async(|p| {
        let changed = p.host_obs_password != v;
        if changed {
            p.host_obs_password = v.to_string();
        }
        let msg = if v.is_empty() {
            "obs password cleared (assuming auth is off)".into()
        } else {
            "obs password saved".into()
        };
        (changed, msg)
    })
}

/// Normalize an external-paint blend mode string to a known value (unknown → "merge").
fn normalize_paint_mode(v: &str) -> &'static str {
    match v {
        "replace" => "replace",
        "boost" => "boost",
        "tint" => "tint",
        _ => "merge",
    }
}

/// The `SplitToggle` index for a paint mode (0 replace, 1 merge, 2 boost, 3 tint).
fn paint_mode_index(mode: &str) -> i32 {
    match mode {
        "replace" => 0,
        "boost" => 2,
        "tint" => 3,
        _ => 1,
    }
}

/// Read the list of haptic device paths excluded from visitor vibration.
pub fn host_haptic_disabled_devices() -> Vec<String> {
    Prefs::with_cached(|p| p.host_haptic_disabled_devices.clone())
}

/// Whether a haptic device participates in visitor vibration (default `true`).
#[cfg(test)]
pub fn host_haptic_device_enabled(id: &str) -> bool {
    Prefs::with_cached(|p| !p.host_haptic_disabled_devices.iter().any(|x| x.eq_ignore_ascii_case(id)))
}

/// Persist whether a haptic device participates in visitor vibration.
pub fn set_host_haptic_device(id: &str, enabled: bool) -> String {
    let id = id.to_string();
    mutate_async(|p| {
        let before = p.host_haptic_disabled_devices.clone();
        if enabled {
            p.host_haptic_disabled_devices.retain(|x| !x.eq_ignore_ascii_case(&id));
        } else if !p.host_haptic_disabled_devices.iter().any(|x| x.eq_ignore_ascii_case(&id)) {
            p.host_haptic_disabled_devices.push(id);
        }
        p.host_haptic_disabled_devices.sort();
        p.host_haptic_disabled_devices.dedup();
        (p.host_haptic_disabled_devices != before, "haptics permissions saved".into())
    })
}

/// Snapshot of per-device haptic gains (`0.0..=1.0`, omitted = `1.0`).
pub fn host_haptic_device_gains() -> BTreeMap<String, f32> {
    Prefs::with_cached(|p| p.host_haptic_device_gains.clone())
}

/// Read one device's persisted haptic gain multiplier (`0.0..=1.0`, default `1.0`).
#[cfg(test)]
pub fn host_haptic_device_gain(id: &str) -> f32 {
    Prefs::with_cached(|p| {
        p.host_haptic_device_gains
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(id))
            .map_or(1.0, |(_, v)| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 })
    })
}

/// Persist one device's haptic gain multiplier (`0.0..=1.0`).
pub fn set_host_haptic_device_gain(id: &str, gain: f32) -> String {
    let clamped = if gain.is_finite() { gain.clamp(0.0, 1.0) } else { 1.0 };
    let id = id.to_string();
    mutate_async(|p| {
        let before = p.host_haptic_device_gains.clone();
        p.host_haptic_device_gains.retain(|k, _| !k.eq_ignore_ascii_case(&id));
        if (clamped - 1.0).abs() > 0.001 {
            p.host_haptic_device_gains.insert(id, clamped);
        }
        (
            p.host_haptic_device_gains != before,
            format!("device haptics → {:.0}%", clamped * 100.0),
        )
    })
}

// ── CHROMA (games) paint lane ──────────────────────────────────────────────
pub fn host_chroma_paint_mode() -> String {
    Prefs::with_cached(|p| normalize_paint_mode(&p.host_chroma_paint_mode).to_string())
}

pub fn host_chroma_paint_mode_index() -> i32 {
    paint_mode_index(&host_chroma_paint_mode())
}

pub fn set_host_chroma_paint_mode(v: &str) -> String {
    let mode = normalize_paint_mode(v);
    mutate_async(|p| {
        let changed = p.host_chroma_paint_mode != mode;
        if changed {
            p.host_chroma_paint_mode = mode.to_string();
        }
        (changed, format!("chroma games blend: {mode}"))
    })
}

pub fn host_chroma_paint_strength() -> u8 {
    Prefs::with_cached(|p| p.host_chroma_paint_strength.clamp(0, 100))
}

pub fn set_host_chroma_paint_strength(v: u8) -> String {
    let clamped = v.clamp(0, 100);
    mutate_async(|p| {
        let changed = p.host_chroma_paint_strength != clamped;
        p.host_chroma_paint_strength = clamped;
        (changed, format!("chroma games strength: {clamped}%"))
    })
}

pub fn host_chroma_paint_fade_ms() -> u32 {
    Prefs::with_cached(|p| p.host_chroma_paint_fade_ms.clamp(0, 2500))
}

pub fn set_host_chroma_paint_fade_ms(v: u32) -> String {
    let clamped = v.clamp(0, 2500);
    mutate_async(|p| {
        let changed = p.host_chroma_paint_fade_ms != clamped;
        p.host_chroma_paint_fade_ms = clamped;
        (changed, format!("chroma games fade: {clamped} ms"))
    })
}

/// The Chroma lane's lens as `(hue degrees, saturation %, brightness %)`, clamped.
pub fn host_chroma_lens() -> (i16, u8, u8) {
    Prefs::with_cached(|p| {
        (
            p.host_chroma_lens_hue.clamp(-180, 180),
            p.host_chroma_lens_saturation.min(200),
            p.host_chroma_lens_brightness.min(200),
        )
    })
}

pub fn set_host_chroma_lens(hue: i16, saturation: u8, brightness: u8) -> String {
    let h = hue.clamp(-180, 180);
    let s = saturation.min(200);
    let b = brightness.min(200);
    mutate_async(|p| {
        let changed = p.host_chroma_lens_hue != h
            || p.host_chroma_lens_saturation != s
            || p.host_chroma_lens_brightness != b;
        p.host_chroma_lens_hue = h;
        p.host_chroma_lens_saturation = s;
        p.host_chroma_lens_brightness = b;
        (
            changed,
            format!("chroma games lens: hue {h:+}°, saturation {s}%, brightness {b}%"),
        )
    })
}

// ── OPENRGB (tools) paint lane ─────────────────────────────────────────────
pub fn host_openrgb_paint_mode() -> String {
    Prefs::with_cached(|p| normalize_paint_mode(&p.host_openrgb_paint_mode).to_string())
}

pub fn host_openrgb_paint_mode_index() -> i32 {
    paint_mode_index(&host_openrgb_paint_mode())
}

pub fn set_host_openrgb_paint_mode(v: &str) -> String {
    let mode = normalize_paint_mode(v);
    mutate_async(|p| {
        let changed = p.host_openrgb_paint_mode != mode;
        if changed {
            p.host_openrgb_paint_mode = mode.to_string();
        }
        (changed, format!("openrgb tools blend: {mode}"))
    })
}

pub fn host_openrgb_paint_strength() -> u8 {
    Prefs::with_cached(|p| p.host_openrgb_paint_strength.clamp(0, 100))
}

pub fn set_host_openrgb_paint_strength(v: u8) -> String {
    let clamped = v.clamp(0, 100);
    mutate_async(|p| {
        let changed = p.host_openrgb_paint_strength != clamped;
        p.host_openrgb_paint_strength = clamped;
        (changed, format!("openrgb tools strength: {clamped}%"))
    })
}

pub fn host_openrgb_paint_fade_ms() -> u32 {
    Prefs::with_cached(|p| p.host_openrgb_paint_fade_ms.clamp(0, 2500))
}

pub fn set_host_openrgb_paint_fade_ms(v: u32) -> String {
    let clamped = v.clamp(0, 2500);
    mutate_async(|p| {
        let changed = p.host_openrgb_paint_fade_ms != clamped;
        p.host_openrgb_paint_fade_ms = clamped;
        (changed, format!("openrgb tools fade: {clamped} ms"))
    })
}

// ── UNIVERSAL hands-off device list (Chroma AND OpenRGB) ────────────────────
pub fn host_paint_disabled_devices() -> Vec<String> {
    Prefs::with_cached(|p| p.host_paint_disabled_devices.clone())
}

pub fn host_paint_device_enabled(id: &str) -> bool {
    Prefs::with_cached(|p| !p.host_paint_disabled_devices.iter().any(|x| x == id))
}

pub fn set_host_paint_device(id: &str, enabled: bool) -> String {
    mutate_async(|p| {
        let before = p.host_paint_disabled_devices.clone();
        if enabled {
            p.host_paint_disabled_devices.retain(|x| x != id);
        } else if !p.host_paint_disabled_devices.iter().any(|x| x == id) {
            p.host_paint_disabled_devices.push(id.to_string());
        }
        p.host_paint_disabled_devices.sort();
        p.host_paint_disabled_devices.dedup();
        let changed = p.host_paint_disabled_devices != before;
        (changed, "hands-off devices saved".into())
    })
}

// ── my-lighting-always-wins base priority ──────────────────────────────────
pub fn host_base_always_wins() -> bool {
    Prefs::with_cached(|p| p.host_base_always_wins)
}

pub fn set_host_base_always_wins(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.host_base_always_wins != v;
        p.host_base_always_wins = v;
        let msg = if v {
            "your lighting always wins — visitors paint underneath".into()
        } else {
            "visitors can paint over your lighting".into()
        };
        (changed, msg)
    })
}

// ── DPI flash colour cue ──────────────────────────────────────────────────

fn normalize_dpi_flash_mode(mode: &str) -> &'static str {
    match mode.trim() {
        "custom" => "custom",
        "rainbow" => "rainbow",
        _ => "stage",
    }
}

fn normalize_dpi_flash_scope(scope: &str) -> &'static str {
    match scope.trim() {
        "all" => "all",
        _ => "mouse",
    }
}

pub fn dpi_flash_enabled() -> bool {
    Prefs::with_cached(|p| p.dpi_flash_enabled)
}

pub fn set_dpi_flash_enabled(v: bool) -> String {
    mutate_async(|p| {
        let changed = p.dpi_flash_enabled != v;
        p.dpi_flash_enabled = v;
        (changed, format!("DPI flash {}", if v { "on" } else { "off" }))
    })
}

pub fn dpi_flash_mode() -> String {
    Prefs::with_cached(|p| normalize_dpi_flash_mode(&p.dpi_flash_mode).to_string())
}

pub fn set_dpi_flash_mode(v: &str) -> String {
    let mode = normalize_dpi_flash_mode(v);
    mutate_async(|p| {
        let changed = p.dpi_flash_mode != mode;
        if changed {
            p.dpi_flash_mode = mode.to_string();
        }
        (changed, format!("DPI flash colour: {mode}"))
    })
}

pub fn dpi_flash_color() -> String {
    Prefs::with_cached(|p| normalize_hex(&p.dpi_flash_color))
}

pub fn set_dpi_flash_color(hex: &str) -> String {
    let trimmed = hex.trim().trim_start_matches('#');
    if trimmed.len() != 6 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return "DPI flash colour must be 6 hex digits (e.g. 4af2b0)".to_string();
    }
    let clean = trimmed.to_ascii_lowercase();
    mutate_async(|p| {
        let changed = p.dpi_flash_color != clean;
        p.dpi_flash_color.clone_from(&clean);
        (changed, format!("DPI flash colour → #{clean}"))
    })
}

pub fn dpi_flash_ms() -> u32 {
    Prefs::with_cached(|p| p.dpi_flash_ms.clamp(100, 3000))
}

pub fn set_dpi_flash_ms(ms: u32) -> String {
    let clamped = ms.clamp(100, 3000);
    mutate_async(|p| {
        let changed = p.dpi_flash_ms != clamped;
        p.dpi_flash_ms = clamped;
        (changed, format!("DPI flash duration: {clamped} ms"))
    })
}

pub fn dpi_flash_scope() -> String {
    Prefs::with_cached(|p| normalize_dpi_flash_scope(&p.dpi_flash_scope).to_string())
}

pub fn set_dpi_flash_scope(v: &str) -> String {
    let scope = normalize_dpi_flash_scope(v);
    mutate_async(|p| {
        let changed = p.dpi_flash_scope != scope;
        if changed {
            p.dpi_flash_scope = scope.to_string();
        }
        (
            changed,
            format!(
                "DPI flash scope: {}",
                if scope == "all" { "all lit devices" } else { "changed mouse" }
            ),
        )
    })
}

pub fn dpi_flash_brightness() -> u8 {
    Prefs::with_cached(|p| p.dpi_flash_brightness.clamp(10, 100))
}

pub fn set_dpi_flash_brightness(pct: u8) -> String {
    let clamped = pct.clamp(10, 100);
    mutate_async(|p| {
        let changed = p.dpi_flash_brightness != clamped;
        p.dpi_flash_brightness = clamped;
        (changed, format!("DPI flash brightness: {clamped}%"))
    })
}

pub fn dpi_flash_saturation() -> u8 {
    Prefs::with_cached(|p| p.dpi_flash_saturation.clamp(0, 100))
}

pub fn set_dpi_flash_saturation(pct: u8) -> String {
    let clamped = pct.clamp(0, 100);
    mutate_async(|p| {
        let changed = p.dpi_flash_saturation != clamped;
        p.dpi_flash_saturation = clamped;
        (changed, format!("DPI flash saturation: {clamped}%"))
    })
}

/// Apply saturation (`0..=100`, desaturating toward the HSV value channel `max(r,g,b)`) and
/// brightness (`10..=100`) scaling to a resolved DPI flash colour.
#[must_use]
pub fn scale_dpi_flash_rgb(
    rgb: neuron::lighting::Rgb,
    brightness_pct: u8,
    saturation_pct: u8,
) -> neuron::lighting::Rgb {
    let sat = f32::from(saturation_pct.clamp(0, 100)) / 100.0;
    let bri = f32::from(brightness_pct.clamp(10, 100)) / 100.0;
    let peak = f32::from(rgb.r.max(rgb.g).max(rgb.b));
    let scale = |ch: u8| -> u8 {
        let desat = peak + (f32::from(ch) - peak) * sat;
        (desat * bri).round().clamp(0.0, 255.0) as u8
    };
    neuron::lighting::Rgb::new(scale(rgb.r), scale(rgb.g), scale(rgb.b))
}

/// HSV hue (0..360) with full saturation & value to RGB.
fn hsv_hue_rgb(deg: f32) -> neuron::lighting::Rgb {
    let h = deg.rem_euclid(360.0) / 60.0;
    let x = ((1.0 - (h.rem_euclid(2.0) - 1.0).abs()) * 255.0).round() as u8;
    match h as u8 {
        0 => neuron::lighting::Rgb::new(255, x, 0),
        1 => neuron::lighting::Rgb::new(x, 255, 0),
        2 => neuron::lighting::Rgb::new(0, 255, x),
        3 => neuron::lighting::Rgb::new(0, x, 255),
        4 => neuron::lighting::Rgb::new(x, 0, 255),
        _ => neuron::lighting::Rgb::new(255, 0, x),
    }
}

/// Map `dpi` onto a smooth log-scaled hue in 0..=300° (warm red at low DPI through magenta at high DPI).
fn log_dpi_rainbow_rgb(dpi: u16) -> neuron::lighting::Rgb {
    let d = f32::from(dpi.clamp(100, 30_000));
    let t = ((d / 100.0).ln() / (30_000.0f32 / 100.0).ln()).clamp(0.0, 1.0);
    hsv_hue_rgb(t * 300.0)
}

/// Resolve the LED flash colour for a DPI change from mode, custom hex, live DPI, and device stage list.
#[must_use]
pub fn dpi_flash_rgb(mode: &str, custom_hex: &str, dpi: u16, stages: &[u16]) -> neuron::lighting::Rgb {
    const STAGE_PALETTE: [neuron::lighting::Rgb; 5] = [
        neuron::lighting::Rgb::new(0x2E, 0xF2, 0xD6), // stage 1: cyan
        neuron::lighting::Rgb::new(0x4A, 0xF2, 0x6B), // stage 2: green
        neuron::lighting::Rgb::new(0xF5, 0xC5, 0x42), // stage 3: amber
        neuron::lighting::Rgb::new(0xFF, 0x7A, 0x33), // stage 4: orange
        neuron::lighting::Rgb::new(0xF0, 0x48, 0xB8), // stage 5: magenta
    ];
    match normalize_dpi_flash_mode(mode) {
        "custom" => {
            let clean = normalize_hex(custom_hex);
            neuron::lighting::Rgb::parse(&clean)
                .unwrap_or_else(|| neuron::lighting::Rgb::new(0x4A, 0xF2, 0xB0))
        }
        "rainbow" => log_dpi_rainbow_rgb(dpi),
        _ => {
            if let Some((idx, _)) = stages
                .iter()
                .enumerate()
                .min_by_key(|&(_, s)| s.abs_diff(dpi))
            {
                STAGE_PALETTE[idx % STAGE_PALETTE.len()]
            } else {
                log_dpi_rainbow_rgb(dpi)
            }
        }
    }
}

pub const REMOTE_LIGHT_KEY: &str = "remote";

/// The map key for a device's lighting state — its pid as 4-digit lowercase hex (the same handle the
/// runtime keys the selected device by). `0` (no device) has no key.
pub fn light_key(pid: u16) -> String {
    format!("{pid:04x}")
}

/// Read the saved lighting state for remote-only `openrgb-remote:*` sessions.
pub fn remote_light_snapshot() -> Option<DeviceLight> {
    LIGHTING_SNAPSHOT
        .get()?
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(REMOTE_LIGHT_KEY)
        .cloned()
}

/// Persist the remote-only lighting state under `[lighting.remote]` (immediate in-memory +
/// coalesced background flush).
pub fn set_remote_light(state: DeviceLight) -> Result<(), String> {
    mutate_async(|p| {
        let key = REMOTE_LIGHT_KEY.to_string();
        let changed = p.lighting.get(&key) != Some(&state);
        p.lighting.insert(key, state);
        (changed, Ok(()))
    })
}

/// Read the saved lighting state for a device pid, or `None` if nothing's persisted for it.
#[cfg(test)]
pub fn device_light(pid: u16) -> Option<DeviceLight> {
    if pid == 0 {
        return None;
    }
    Prefs::load().lighting.get(&light_key(pid)).cloned()
}

/// GUI restore reads the snapshot loaded before the event loop; no disk access on a device switch.
pub fn device_light_snapshot(pid: u16) -> Option<DeviceLight> {
    LIGHTING_SNAPSHOT.get()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&light_key(pid)).cloned()
}

/// Refresh off the UI thread, serialized with every preference read/modify/write transaction.
pub fn refresh_lighting_snapshot() {
    let _transaction = PREFS_TRANSACTION.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let gen = PREFS_GEN.load(Ordering::Acquire);
    let path = resolved_prefs_path();
    let fresh = <Prefs as neuron::salvage::SalvageLoad>::load();
    if PREFS_GEN.load(Ordering::Acquire) == gen {
        let snap = Arc::new(fresh);
        let mut store = prefs_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let clean = store.path != path
            || (store.pending.is_none() && store.desired_rev == store.persisted_rev);
        if PREFS_GEN.load(Ordering::Acquire) == gen && clean {
            update_lighting_snapshot(&snap.lighting);
            store.path = path;
            store.gen = gen;
            store.loaded = true;
            store.on_disk = store.path.exists();
            store.current = snap;
            store.desired_rev = 0;
            store.persisted_rev = 0;
            store.failed_rev = 0;
            store.pending = None;
            store.last_error = None;
        }
    }
}

/// Mark the in-memory prefs cache stale so the next cached read reloads `app.toml` from disk.
pub fn invalidate_cache() {
    PREFS_GEN.fetch_add(1, Ordering::AcqRel);
    prefs_cv().notify_all();
}

/// Persist a device's lighting state (upsert by pid), preserving every sibling pref. Pid `0` is a
/// no-op (nothing selected). Updates authoritative memory immediately and flushes asynchronously.
pub fn set_device_light(pid: u16, state: DeviceLight) -> Result<(), String> {
    if pid == 0 {
        return Ok(());
    }
    mutate_async(|p| {
        let key = light_key(pid);
        let changed = p.lighting.get(&key) != Some(&state);
        p.lighting.insert(key, state);
        (changed, Ok(()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_save_publishes_cached_preferences_without_a_followup_disk_read() {
        let _cwd = cwd_guard();
        let mut saved = Prefs::load();
        saved.host_base_always_wins = true;
        saved.save().unwrap();
        std::fs::remove_file(Prefs::path()).unwrap();
        assert!(Prefs::load_cached().host_base_always_wins);
    }

    #[test]
    fn concurrent_lighting_and_other_preferences_preserve_siblings() {
        let _cwd = cwd_guard();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for fps in 1..=30 {
                    set_device_light(0x0226, DeviceLight { fps, ..Default::default() }).unwrap();
                }
            });
            scope.spawn(|| {
                for value in [false, true, false] { let _ = set_host_base_always_wins(value); }
            });
        });
        assert!(flush_blocking(Duration::from_secs(2)), "async prefs flush timed out");
        let saved = Prefs::load();
        assert_eq!(saved.lighting[&light_key(0x0226)].fps, 30);
        assert!(!saved.host_base_always_wins);
        assert_eq!(device_light_snapshot(0x0226).unwrap().fps, 30);
    }

    // cwd isolation: the prefs file is run-directory-relative. cwd is a process-global, so ALL
    // cwd-mutating tests across the crate share ONE lock (see `testsupport`) and serialize.
    fn cwd_guard() -> crate::testsupport::CwdGuard {
        crate::testsupport::cwd_guard("prefs_test")
    }

    /// The default is tray-first (start minimized = true) when no file exists.
    #[test]
    fn default_is_start_minimized() {
        let _g = cwd_guard();
        assert!(
            Prefs::load().start_minimized,
            "default should be start-minimized"
        );
        assert!(start_minimized());
    }

    /// Toggling start-minimized persists to disk and reloads losslessly.
    #[test]
    fn start_minimized_round_trips() {
        let _g = cwd_guard();
        let msg = set_start_minimized(false);
        assert!(msg.contains("disabled"), "unexpected: {msg}");
        assert!(!start_minimized(), "false must persist + reload");
        let msg = set_start_minimized(true);
        assert!(msg.contains("enabled"), "unexpected: {msg}");
        assert!(start_minimized(), "true must persist + reload");
    }

    /// Every new paint-lane key persists AND reloads through the real save/load — and the mode
    /// getters normalize a junk on-disk value to a known mode rather than leaking it.
    #[test]
    fn host_paint_lanes_round_trip() {
        let _g = cwd_guard();
        // Chroma lane
        assert!(set_host_chroma_paint_mode("tint").contains("tint"));
        assert_eq!(host_chroma_paint_mode(), "tint");
        assert_eq!(host_chroma_paint_mode_index(), 3);
        set_host_chroma_paint_strength(40);
        assert_eq!(host_chroma_paint_strength(), 40);
        set_host_chroma_paint_fade_ms(1200);
        assert_eq!(host_chroma_paint_fade_ms(), 1200);
        // OpenRGB lane
        assert!(set_host_openrgb_paint_mode("boost").contains("boost"));
        assert_eq!(host_openrgb_paint_mode(), "boost");
        assert_eq!(host_openrgb_paint_mode_index(), 2);
        set_host_openrgb_paint_strength(75);
        assert_eq!(host_openrgb_paint_strength(), 75);
        set_host_openrgb_paint_fade_ms(300);
        assert_eq!(host_openrgb_paint_fade_ms(), 300);
        // clamps
        set_host_chroma_paint_strength(200);
        assert_eq!(host_chroma_paint_strength(), 100);
        set_host_openrgb_paint_fade_ms(9999);
        assert_eq!(host_openrgb_paint_fade_ms(), 2500);
    }

    /// A junk mode string on disk normalizes to "merge" through the getter (unreleased app: no
    /// migration, the getter is the one guard).
    #[test]
    fn junk_paint_mode_normalizes_to_merge() {
        let _g = cwd_guard();
        std::fs::write(Prefs::path(), "host_chroma_paint_mode = \"garbage\"\n").unwrap();
        assert_eq!(host_chroma_paint_mode(), "merge");
        assert_eq!(host_chroma_paint_mode_index(), 1);
    }

    /// The universal hands-off list adds/removes by id and dedups, and `enabled` is the inverse of
    /// membership.
    #[test]
    fn host_paint_devices_round_trip() {
        let _g = cwd_guard();
        assert!(host_paint_device_enabled("unit-a"), "empty list ⇒ every device enabled");
        set_host_paint_device("unit-a", false);
        set_host_paint_device("unit-a", false); // idempotent — no duplicate
        assert!(!host_paint_device_enabled("unit-a"));
        assert_eq!(host_paint_disabled_devices(), vec!["unit-a".to_string()]);
        set_host_paint_device("unit-a", true);
        assert!(host_paint_device_enabled("unit-a"));
        assert!(host_paint_disabled_devices().is_empty());
    }

    /// `host_base_always_wins` persists both ways.
    #[test]
    fn host_base_always_wins_round_trips() {
        let _g = cwd_guard();
        assert!(!host_base_always_wins(), "default off");
        set_host_base_always_wins(true);
        assert!(host_base_always_wins());
        set_host_base_always_wins(false);
        assert!(!host_base_always_wins());
    }

    #[test]
    fn host_haptic_permissions_and_gains_round_trip() {
        let _g = cwd_guard();
        assert!(host_haptic_device_enabled("pad-1"));
        assert!((host_haptic_device_gain("pad-1") - 1.0).abs() < 1e-5);
        set_host_haptic_device("pad-1", false);
        set_host_haptic_device("PAD-1", false);
        assert!(!host_haptic_device_enabled("pad-1"));
        assert_eq!(host_haptic_disabled_devices().len(), 1);
        set_host_haptic_device("pad-1", true);
        assert!(host_haptic_device_enabled("pad-1"));
        set_host_haptic_device_gain("pad-1", 0.4);
        assert!((host_haptic_device_gain("PAD-1") - 0.4).abs() < 1e-5);
        set_host_haptic_device_gain("pad-1", 1.0);
        assert!(host_haptic_device_gains().is_empty());
    }

    /// Lighting state persists per-device and reloads losslessly (fps + a multi-layer stack).
    #[test]
    fn explicit_empty_scene_is_distinct_from_old_empty_and_fps_only_records() {
        for text in ["", "fps = 30\n", "layers = []\n"] {
            let old: DeviceLight = toml::from_str(text).unwrap();
            assert!(!old.has_managed_scene());
            assert!(!toml::to_string(&old).unwrap().contains("scene_set"));
        }
        let managed = DeviceLight { scene_set: true, fps: 30, ..Default::default() };
        let restored: DeviceLight = toml::from_str(&toml::to_string(&managed).unwrap()).unwrap();
        assert!(restored.has_managed_scene()); assert!(restored.layers.is_empty());
        let nonempty = DeviceLight { layers: vec![neuron::pattern::LayerDef::default()], ..Default::default() };
        assert!(nonempty.has_managed_scene());
    }

    #[test]
    fn device_light_round_trips() {
        let _g = cwd_guard();
        let pid = 0x0226u16;
        let mut params = neuron::pattern::Params::default();
        params.set("speed", 2.0);
        let state = DeviceLight {
            fps: 12,
            scene_set: false,
            legacy_data: None,
            layers: vec![
                neuron::pattern::LayerDef {
                    pattern: "heat".into(),
                    params,
                    spectrum: neuron::spectrum::Spectrum::gradient(vec![
                        neuron::lighting::Rgb::new(180, 0, 0),
                        neuron::lighting::Rgb::new(255, 255, 220),
                    ]),
                    region: vec![5, 2, 9],
                    blend: neuron::effects::Blend::Add,
                    enabled: true,
                    ..Default::default()
                },
                neuron::pattern::LayerDef {
                    pattern: "uniform".into(),
                    spectrum: neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(
                        0x4A, 0xF2, 0xB0,
                    )),
                    ..Default::default()
                },
            ],
        };
        set_device_light(pid, state).expect("save lighting");
        assert!(flush_blocking(Duration::from_secs(2)));
        let back = device_light(pid).expect("lighting reloads");
        assert_eq!(back.fps, 12);
        assert!(back.legacy_data.is_none());
        assert_eq!(back.layers.len(), 2);
        assert_eq!(back.layers[0].pattern, "heat");
        assert_eq!(back.layers[0].params.f32("speed", 0.0), 2.0);
        assert_eq!(back.layers[0].region, vec![5, 2, 9]);
        assert_eq!(back.layers[0].blend, neuron::effects::Blend::Add);
        assert_eq!(
            back.layers[1].spectrum,
            neuron::spectrum::Spectrum::solid(neuron::lighting::Rgb::new(0x4A, 0xF2, 0xB0))
        );
        // a different (unsaved) device has no state — keying is real.
        assert!(device_light(0x00A8).is_none());
    }

    /// A MULTI-layer stack where higher layers carry TABLE-tier spectra (motion / positioned stops)
    /// round-trips through the real save/load. Regression guard for "stacked layers collapse to base on
    /// relaunch" — the collapse was a save-flush TIMING bug (now flushed on structural edits + on exit),
    /// not serde, but this pins the data path so the table-tier stack can never silently fail to persist.
    #[test]
    fn multi_layer_table_spectrum_stack_round_trips() {
        let _g = cwd_guard();
        use neuron::lighting::Rgb;
        use neuron::spectrum::{Motion, Palette, Spectrum, Stop};
        let pid = 0x0221u16;
        let thermal = Spectrum::from_palette(Palette::new(
            vec![
                Stop::new(Rgb::new(6, 7, 18), 0.0),
                Stop::new(Rgb::new(190, 22, 0), 0.32),
                Stop::new(Rgb::new(255, 255, 255), 1.0),
            ],
            Motion::Hold,
        ));
        let aurora = Spectrum::from_palette(Palette::new(
            vec![
                Stop::new(Rgb::new(0, 255, 128), 0.0),
                Stop::new(Rgb::new(128, 0, 255), 1.0),
            ],
            Motion::Flow { speed: 1.0, chaos: 0.5 },
        ));
        let state = DeviceLight {
            fps: 30,
            scene_set: false,
            legacy_data: None,
            layers: vec![
                neuron::pattern::LayerDef {
                    pattern: "thermal".into(),
                    spectrum: thermal,
                    blend: neuron::effects::Blend::Screen,
                    ..Default::default()
                },
                neuron::pattern::LayerDef {
                    pattern: "flow".into(),
                    spectrum: aurora,
                    blend: neuron::effects::Blend::Add,
                    ..Default::default()
                },
            ],
        };
        set_device_light(pid, state.clone()).expect("save multi-layer stack");
        assert!(flush_blocking(Duration::from_secs(2)));
        let back = device_light(pid).expect("reload");
        assert_eq!(back.layers.len(), 2, "BOTH stacked layers must survive");
        assert_eq!(
            back.layers, state.layers,
            "each layer's distinct table-tier spectrum must round-trip (no collapse to base)"
        );
    }

    /// The field-by-field salvage list in `from_table_salvaging` must stay in LOCKSTEP with the struct:
    /// add a pref but forget its `salvage!` line and the resilient slow path would silently drop it on a
    /// corrupt config. This pins it both ways — the struct literal below forces every field to be named
    /// (a NEW field won't compile until it's added here), and at runtime we flip them all off-default,
    /// corrupt ONE so the fast whole-struct parse fails (forcing the salvage path), and assert every
    /// OTHER field survived. A field that reverts ⇒ its `salvage!` line is missing.
    #[test]
    fn salvage_preserves_every_field_when_one_is_corrupt() {
        let _g = cwd_guard();
        let d = Prefs::default();
        let want = Prefs {
            start_minimized: !d.start_minimized,
            ui_accent: "ff0000".into(),
            weave_accent: "00ff00".into(),
            weave_material: "test-mat".into(),
            typeface: "classic".into(),
            picker_v2: !d.picker_v2,
            picker_journal: !d.picker_journal,
            roll_mode: "fresh".into(),
            roll_wild: "wild".into(),
            phoenix: !d.phoenix,
            notif_enabled: !d.notif_enabled,
            notif_placement: "test-place".into(),
            notif_x: 0.25,
            notif_y: 0.5,
            notif_audio: !d.notif_audio,
            notif_dpi: !d.notif_dpi,
            notif_sniper: !d.notif_sniper,
            notif_scroll: !d.notif_scroll,
            notif_polling: !d.notif_polling,
            notif_brightness: !d.notif_brightness,
            notif_profile: !d.notif_profile,
            notif_layer: !d.notif_layer,
            notif_macro: !d.notif_macro,
            notif_battery: !d.notif_battery,
            notif_side_plate: !d.notif_side_plate,
            notif_game: !d.notif_game,
            notif_update: !d.notif_update,
            update_auto: !d.update_auto,
            notif_volume: 0.125,
            notif_sound: "test-sound".into(),
            notif_panel: !d.notif_panel,
            notif_stack: "test-stack".into(),
            host_enabled: !d.host_enabled,
            host_chroma: !d.host_chroma,
            host_openrgb: !d.host_openrgb,
            host_obs: !d.host_obs,
            host_chroma_paint_mode: "boost".into(),
            host_chroma_paint_strength: 65,
            host_chroma_paint_fade_ms: 700,
            host_chroma_lens_hue: -45,
            host_chroma_lens_saturation: 150,
            host_chroma_lens_brightness: 80,
            host_openrgb_paint_mode: "tint".into(),
            host_openrgb_paint_strength: 33,
            host_openrgb_paint_fade_ms: 250,
            host_paint_disabled_devices: vec!["unit-a".into(), "unit-b".into()],
            host_base_always_wins: !d.host_base_always_wins,
            host_obs_password: "test-pw".into(),
            dpi_flash_enabled: !d.dpi_flash_enabled,
            dpi_flash_mode: "custom".into(),
            dpi_flash_color: "ff5500".into(),
            dpi_flash_ms: 900,
            dpi_flash_scope: "all".into(),
            dpi_flash_brightness: 70,
            dpi_flash_saturation: 45,
            host_openrgb_client: !d.host_openrgb_client,
            host_openrgb_client_addr: "192.168.1.50:6742".into(),
            haptics_profile: 2,
            haptics_intensity: 0.45,
            host_haptic_disabled_devices: vec!["pad-a".into()],
            host_haptic_device_gains: BTreeMap::from([("pad-b".into(), 0.35)]),
            lighting: d.lighting.clone(),
        };
        let body = toml::to_string_pretty(&want).unwrap();
        // corrupt one scalar's TYPE (string field → bool) so the whole-struct parse fails and the
        // field-by-field salvage runs. The anchor is an exact string literal (no float formatting risk).
        let corrupted = body.replacen("notif_sound = \"test-sound\"", "notif_sound = true", 1);
        assert_ne!(
            corrupted, body,
            "corruption anchor missing — the serialized form drifted"
        );
        std::fs::write(Prefs::path(), corrupted).unwrap();
        let got = Prefs::load();
        // only the corrupted field defaults; EVERY other field must have survived the salvage.
        let mut expect = want;
        expect.notif_sound = d.notif_sound;
        assert_eq!(
            got, expect,
            "a field reverted to default → its `salvage!` line is missing from from_table_salvaging"
        );
    }

    /// A LEGACY data-mode save (`data = "mouse-battery"`) is a deserialize-only compat shim: it loads
    /// into `legacy_data`, `migrated()` folds it into a `vitals` LAYER, and it NEVER re-serializes — so
    /// the old field evaporates the next time the board's lighting is written. This is the zero-user-action
    /// migration path a pre-unification save rides on load.
    #[test]
    fn legacy_data_mode_migrates_to_a_vitals_layer() {
        let _g = cwd_guard();
        let pid = 0x0226u16;
        // an OLD save carries the data-mode slug under the device's `[lighting.<pid>]` table.
        std::fs::write(
            Prefs::path(),
            format!("[lighting.{}]\nfps = 6\ndata = \"mouse-battery\"\n", light_key(pid)),
        )
        .unwrap();
        let back = device_light(pid).expect("legacy record loads");
        assert_eq!(
            back.legacy_data.as_deref(),
            Some("mouse-battery"),
            "old `data` deserializes into the legacy_data shim"
        );
        assert!(back.layers.is_empty(), "the legacy save has no layers yet");
        // migration folds the data mode into a `vitals` layer (what load_lighting_into_state applies).
        let migrated = back.migrated();
        assert!(migrated.legacy_data.is_none(), "the shim is consumed by migration");
        assert_eq!(migrated.layers.len(), 1, "a vitals layer replaces the data mode");
        assert_eq!(migrated.layers[0].pattern, "vitals");
        // and a re-save drops the old field for good (legacy_data is skip_serializing).
        set_device_light(pid, migrated).expect("save migrated");
        assert!(flush_blocking(Duration::from_secs(2)));
        assert!(
            !std::fs::read_to_string(Prefs::path()).unwrap().contains("data ="),
            "the legacy `data` key must not be re-serialized"
        );
    }

    /// `migrated()` is idempotent + guarded: a record that ALREADY carries a `vitals` layer doesn't grow a
    /// SECOND one even with a stray `legacy_data` shim set — the shim is still consumed (so it can't
    /// re-serialize), and the existing readout is left untouched. (No filesystem — pure in-memory fold.)
    #[test]
    fn migrated_does_not_duplicate_an_existing_vitals_layer() {
        let mut d = DeviceLight::default();
        d.layers.push(neuron::pattern::preset_layer("vitals").expect("vitals preset"));
        d.legacy_data = Some("mouse-battery".into());
        let m = d.migrated();
        assert!(m.legacy_data.is_none(), "the shim is consumed regardless");
        assert_eq!(m.layers.len(), 1, "an existing vitals layer is not duplicated");
        assert_eq!(m.layers[0].pattern, "vitals");
    }

    /// Only the known `mouse-battery` slug migrates; any OTHER/unknown legacy `data` value is DROPPED
    /// (consumed but never folded into a layer) — a forward-compat guard so a future or garbled slug can't
    /// silently graft a vitals readout onto a board.
    #[test]
    fn migrated_drops_an_unknown_legacy_data_value() {
        let mut d = DeviceLight::default();
        d.legacy_data = Some("something-else".into());
        let m = d.migrated();
        assert!(m.legacy_data.is_none(), "the unknown shim is still consumed");
        assert!(m.layers.is_empty(), "an unknown data value adds no layer");
    }

    /// An OLD app.toml with NO `[lighting]` section still loads (back-compat) — the map defaults empty,
    /// every other pref reads through, and a lighting write doesn't disturb the siblings.
    #[test]
    fn old_config_without_lighting_loads() {
        let _g = cwd_guard();
        std::fs::write(
            Prefs::path(),
            "start_minimized = false\nui_accent = \"ff8800\"\n",
        )
        .unwrap();
        let p = Prefs::load();
        assert!(!p.start_minimized);
        assert_eq!(p.ui_accent, "ff8800");
        assert!(p.lighting.is_empty(), "missing section defaults to empty");
        // writing lighting must preserve the pre-existing siblings.
        set_device_light(
            0x0226,
            DeviceLight {
                fps: 30,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(flush_blocking(Duration::from_secs(2)));
        let p = Prefs::load();
        assert!(!p.start_minimized, "sibling pref survives the lighting write");
        assert_eq!(p.ui_accent, "ff8800");
        assert_eq!(p.lighting.get(&light_key(0x0226)).map(|d| d.fps), Some(30));
    }

    /// RESILIENCE: ONE malformed field must not nuke the whole config. A file with several good values
    /// plus one bad one (a string where a float is wanted) loads everything else verbatim and defaults
    /// ONLY the bad field — the old all-or-nothing parse would have discarded the lot.
    #[test]
    fn one_bad_field_keeps_the_rest() {
        let _g = cwd_guard();
        std::fs::write(
            Prefs::path(),
            // notif_volume is malformed (a string, not an f32); everything else is valid.
            "start_minimized = false\n\
             ui_accent = \"ff8800\"\n\
             notif_enabled = false\n\
             notif_sound = \"warm\"\n\
             notif_volume = \"loud\"\n",
        )
        .unwrap();
        let p = Prefs::load();
        // the good siblings all survive
        assert!(!p.start_minimized, "good bool survives a bad sibling");
        assert_eq!(p.ui_accent, "ff8800", "good string survives");
        assert!(!p.notif_enabled, "good gate survives");
        assert_eq!(p.notif_sound, "warm", "good slug survives");
        // only the malformed field falls back to its own default
        assert_eq!(
            p.notif_volume,
            default_notif_volume(),
            "only the bad field defaults"
        );
    }

    /// RESILIENCE: a fully-valid (non-default) config round-trips through save→load unchanged, including
    /// the lighting map — the salvage path must never disturb a clean file.
    #[test]
    fn valid_config_round_trips_unchanged() {
        let _g = cwd_guard();
        let mut want = Prefs::default();
        want.start_minimized = false;
        want.ui_accent = "ff8800".into();
        want.weave_accent = "00aaff".into();
        want.notif_enabled = false;
        want.notif_placement = "bottom-left".into();
        want.notif_x = 0.0;
        want.notif_y = 1.0;
        want.notif_volume = 0.33;
        want.notif_sound = "glass".into();
        want.notif_stack = "digest".into();
        want.lighting.insert(
            light_key(0x0226),
            DeviceLight {
                fps: 24,
                layers: vec![neuron::pattern::preset_layer("vitals").unwrap()],
                ..Default::default()
            },
        );
        want.save().expect("save");
        let got = Prefs::load();
        assert!(!got.start_minimized);
        assert_eq!(got.ui_accent, "ff8800");
        assert_eq!(got.weave_accent, "00aaff");
        assert!(!got.notif_enabled);
        assert_eq!(got.notif_placement, "bottom-left");
        assert_eq!(got.notif_x, 0.0);
        assert_eq!(got.notif_y, 1.0);
        assert_eq!(got.notif_volume, 0.33);
        assert_eq!(got.notif_sound, "glass");
        assert_eq!(got.notif_stack, "digest");
        assert_eq!(
            got.lighting.get(&light_key(0x0226)).map(|d| d.fps),
            Some(24)
        );
        assert_eq!(
            got.lighting.get(&light_key(0x0226)).map(|d| d.layers.len()),
            Some(1),
            "the saved vitals layer round-trips (the data mode is now just a layer)"
        );
    }

    /// RESILIENCE: a file that sets only SOME fields defaults exactly the missing ones (the serde-default
    /// fast path) — present values read through, absent ones fall back, nothing else is touched.
    #[test]
    fn missing_fields_default_just_those() {
        let _g = cwd_guard();
        std::fs::write(Prefs::path(), "ui_accent = \"123456\"\n").unwrap();
        let p = Prefs::load();
        assert_eq!(p.ui_accent, "123456", "the present field reads through");
        assert!(p.start_minimized, "missing bool defaults true");
        assert_eq!(p.weave_accent, default_accent(), "missing string defaults");
        assert_eq!(p.notif_volume, default_notif_volume(), "missing f32 defaults");
        assert!(p.lighting.is_empty(), "missing map defaults empty");
    }

    /// RESILIENCE: a garbage (non-TOML) file yields all-defaults without panicking, and an empty file
    /// (valid TOML — an empty table) does too.
    #[test]
    fn garbage_or_empty_file_yields_defaults() {
        let _g = cwd_guard();
        std::fs::write(Prefs::path(), "this is not [valid toml = = @@@\n").unwrap();
        let p = Prefs::load();
        assert!(p.start_minimized, "garbage → default");
        assert_eq!(p.ui_accent, default_accent(), "garbage → default accent");

        std::fs::write(Prefs::path(), "").unwrap();
        let p = Prefs::load();
        assert!(p.start_minimized, "empty → default");
        assert_eq!(p.ui_accent, default_accent(), "empty → default accent");
    }

    /// RESILIENCE: within the lighting map, ONE corrupt device record drops only itself — the other
    /// boards' saved stacks AND the sibling top-level prefs all survive.
    #[test]
    fn one_bad_lighting_device_keeps_others() {
        let _g = cwd_guard();
        std::fs::write(
            Prefs::path(),
            "ui_accent = \"abcabc\"\n\
             [lighting.0226]\n\
             fps = 12\n\
             [lighting.00a8]\n\
             fps = \"fast\"\n", // malformed: fps must be an integer
        )
        .unwrap();
        let p = Prefs::load();
        assert_eq!(p.ui_accent, "abcabc", "top-level sibling survives bad lighting");
        assert_eq!(
            p.lighting.get("0226").map(|d| d.fps),
            Some(12),
            "the good board survives"
        );
        assert!(
            !p.lighting.contains_key("00a8"),
            "only the corrupt board is dropped"
        );
    }

    /// The accent write must not clobber sibling prefs in app.toml (load-modify-save discipline).
    #[test]
    fn accent_write_preserves_siblings() {
        let _g = cwd_guard();
        set_start_minimized(false);
        set_ui_accent("ff8800");
        assert_eq!(ui_accent(), "ff8800", "accent must persist + reload");
        assert!(
            !start_minimized(),
            "sibling pref must survive the accent write"
        );
    }

    #[test]
    fn dpi_flash_rgb_maps_stage_custom_and_rainbow() {
        use neuron::lighting::Rgb;
        let stages = [400, 800, 1600, 3200, 6400];
        let s0 = dpi_flash_rgb("stage", "ffffff", 410, &stages);
        let s2 = dpi_flash_rgb("stage", "ffffff", 1600, &stages);
        let s4 = dpi_flash_rgb("stage", "ffffff", 6400, &stages);
        assert_ne!(s0, s2);
        assert_ne!(s2, s4);

        assert_eq!(dpi_flash_rgb("custom", "#ff5500", 800, &stages), Rgb::new(0xFF, 0x55, 0x00));
        assert_eq!(dpi_flash_rgb("custom", "not-hex", 800, &stages), Rgb::new(0x4A, 0xF2, 0xB0));

        let r_low = dpi_flash_rgb("rainbow", "ffffff", 100, &[]);
        let r_high = dpi_flash_rgb("rainbow", "ffffff", 30_000, &[]);
        assert_ne!(r_low, r_high);
        assert_eq!(dpi_flash_rgb("stage", "ffffff", 100, &[]), r_low);

        assert_eq!(
            scale_dpi_flash_rgb(Rgb::new(200, 100, 0), 50, 100),
            Rgb::new(100, 50, 0)
        );
        assert_eq!(
            scale_dpi_flash_rgb(Rgb::new(200, 100, 0), 100, 0),
            Rgb::new(200, 200, 200)
        );
        assert_eq!(
            scale_dpi_flash_rgb(Rgb::new(200, 100, 0), 50, 0),
            Rgb::new(100, 100, 100)
        );
    }

    #[test]
    fn set_dpi_flash_color_rejects_invalid_hex_without_overwriting_saved_value() {
        let _cwd = crate::testsupport::cwd_guard("prefs_dpi_flash_invalid_hex");
        let ok = set_dpi_flash_color("#12ab34");
        assert!(ok.contains("#12ab34"), "{ok}");
        assert_eq!(dpi_flash_color(), "12ab34");

        let err = set_dpi_flash_color("not-hex");
        assert!(err.contains("6 hex digits"), "{err}");
        assert_eq!(dpi_flash_color(), "12ab34");
    }

    #[test]
    fn remote_light_round_trips_independently_of_pid_zero() {
        let _cwd = cwd_guard();
        assert!(device_light_snapshot(0).is_none());
        let saved = DeviceLight {
            fps: 24,
            scene_set: true,
            layers: vec![neuron::pattern::LayerDef::default()],
            ..Default::default()
        };
        set_remote_light(saved).expect("save remote light");
        assert!(device_light_snapshot(0).is_none());
        let got = remote_light_snapshot().expect("remote light snapshot present");
        assert_eq!(got.fps, 24);
        assert!(got.scene_set);
    }

    /// Neuron on Caffeine responsiveness invariant: even when storage is deliberately stalled
    /// (simulated 300ms flush delay per write), rapid preference toggles/accents/sliders must
    /// return in well under 16ms (targeting <1ms), reflect immediately in getters, coalesce into
    /// a tiny number of physical disk writes, and land the exact final revision on `flush_blocking`.
    #[test]
    fn slow_storage_never_blocks_pref_mutations_and_coalesces_writes() {
        struct DelayReset;
        impl Drop for DelayReset {
            fn drop(&mut self) {
                TEST_PERSIST_DELAY_MS.store(0, Ordering::Release);
            }
        }
        let _g = cwd_guard();
        // Warm initial load before injecting write delay.
        let _ = ui_accent();
        let _reset = DelayReset;
        TEST_PERSIST_WRITES.store(0, Ordering::Release);
        TEST_PERSIST_DELAY_MS.store(300, Ordering::Release);

        let mut max_us: u128 = 0;
        let burst_start = Instant::now();
        for i in 0..40u32 {
            let t0 = Instant::now();
            let hex = format!("{:06x}", 0x10_0000 + i * 0x01_0101);
            let _ = set_ui_accent(&hex);
            let _ = set_phoenix(i % 2 == 0);
            let _ = set_notif_volume((i as f32) / 40.0);
            let _ = set_host_chroma_paint_strength((i % 100) as u8);
            assert_eq!(ui_accent(), hex, "authoritative in-memory getter must update immediately");
            assert_eq!(phoenix(), i % 2 == 0);
            let elapsed_us = t0.elapsed().as_micros();
            if elapsed_us > max_us {
                max_us = elapsed_us;
            }
        }
        let total_burst_ms = burst_start.elapsed().as_millis();
        // 160 mutations while storage takes 300ms/write: total burst must finish well below ONE
        // slow disk flush (< 100ms, vs 48,000ms if synchronous!).
        assert!(
            total_burst_ms < 150,
            "160 pref mutations took {total_burst_ms}ms (max single iter {max_us}us) — UI thread blocked on storage!"
        );

        // Flush and verify exact final revision landed on disk with coalesced write count.
        assert!(flush_blocking(Duration::from_secs(5)), "flush_blocking timed out");
        let physical_writes = TEST_PERSIST_WRITES.load(Ordering::Acquire);
        assert!(
            (1..=4).contains(&physical_writes),
            "expected coalesced disk writes (1..=4) for 160 rapid mutations, got {physical_writes}"
        );
        let on_disk = Prefs::load();
        assert_eq!(on_disk.ui_accent, format!("{:06x}", 0x10_0000 + 39 * 0x01_0101));
        assert!(!on_disk.phoenix);
        assert_eq!(on_disk.host_chroma_paint_strength, 39);
    }

    #[derive(Clone, Debug)]
    enum PrefsPropOp {
        SetAccent(u32),
        SetPhoenix(bool),
        SetChromaStrength(u8),
        SaveSnapshot(u8),
        InvalidateCache,
        StallMs(u64),
        FlushMs(u64),
    }

    fn prefs_op_strategy() -> proptest::strategy::BoxedStrategy<PrefsPropOp> {
        use proptest::prelude::*;
        prop_oneof![
            5 => (0u32..0xFF_FFFF).prop_map(PrefsPropOp::SetAccent),
            4 => any::<bool>().prop_map(PrefsPropOp::SetPhoenix),
            4 => (0u8..=100).prop_map(PrefsPropOp::SetChromaStrength),
            2 => (0u8..=100).prop_map(PrefsPropOp::SaveSnapshot),
            1 => Just(PrefsPropOp::InvalidateCache),
            2 => prop_oneof![Just(0u64), Just(2u64), Just(5u64), Just(10u64)].prop_map(PrefsPropOp::StallMs),
            2 => prop_oneof![Just(1u64), Just(30u64)].prop_map(PrefsPropOp::FlushMs),
        ]
        .boxed()
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20))]
        #[test]
        fn prefs_async_persistence_proptest(
            ops in proptest::collection::vec(prefs_op_strategy(), 1..30)
        ) {
            struct ResetTestPersist;
            impl Drop for ResetTestPersist {
                fn drop(&mut self) {
                    TEST_PERSIST_DELAY_MS.store(0, Ordering::Release);
                    let _ = flush_blocking(Duration::from_secs(2));
                }
            }
            let _cwd = crate::testsupport::cwd_guard("prefs_async_persistence_proptest");
            let _reset = ResetTestPersist;
            TEST_PERSIST_DELAY_MS.store(0, Ordering::Release);
            TEST_PERSIST_WRITES.store(0, Ordering::Release);

            for op in ops {
                match op {
                    PrefsPropOp::SetAccent(rgb) => {
                        let hex = format!("{rgb:06x}");
                        set_ui_accent(&hex);
                        // Authoritative in-memory read must reflect mutation immediately, zero disk wait.
                        proptest::prop_assert_eq!(ui_accent(), hex);
                    }
                    PrefsPropOp::SetPhoenix(v) => {
                        set_phoenix(v);
                        proptest::prop_assert_eq!(phoenix(), v);
                    }
                    PrefsPropOp::SetChromaStrength(v) => {
                        set_host_chroma_paint_strength(v);
                        proptest::prop_assert_eq!(host_chroma_paint_strength(), v);
                    }
                    PrefsPropOp::SaveSnapshot(v) => {
                        let mut snap = Prefs::load_cached();
                        snap.host_chroma_paint_strength = v;
                        let _ = snap.save();
                    }
                    PrefsPropOp::InvalidateCache => {
                        invalidate_cache();
                    }
                    PrefsPropOp::StallMs(ms) => {
                        TEST_PERSIST_DELAY_MS.store(ms, Ordering::Release);
                    }
                    PrefsPropOp::FlushMs(ms) => {
                        let _ = flush_blocking(Duration::from_millis(ms));
                    }
                }
            }

            // Clear artificial stall and verify clean quiescence + on-disk agreement with cache.
            TEST_PERSIST_DELAY_MS.store(0, Ordering::Release);
            proptest::prop_assert!(flush_blocking(Duration::from_secs(2)), "flush_blocking timed out");
            proptest::prop_assert!(last_persist_error().is_none(), "unexpected persist error");
            let cached = Prefs::load_cached();
            let on_disk = Prefs::load();
            proptest::prop_assert_eq!(on_disk.ui_accent, cached.ui_accent);
            proptest::prop_assert_eq!(on_disk.phoenix, cached.phoenix);
            proptest::prop_assert_eq!(on_disk.host_chroma_paint_strength, cached.host_chroma_paint_strength);
        }
    }


    #[test]
    fn prefs_io_fault_injection_and_recovery() {
        let _cwd = crate::testsupport::cwd_guard("prefs_io_fault_injection");
        invalidate_cache();
        let prefs_path = Prefs::path();
        if let Some(parent) = prefs_path.parent() {
            std::fs::create_dir_all(parent).expect("create prefs parent dir");
        }
        // Replace app.toml with a directory so atomic_write fails deterministically.
        let _ = std::fs::remove_file(&prefs_path);
        std::fs::create_dir_all(&prefs_path).expect("create blocking directory at app.toml");

        let _ = set_ui_accent("#ff5500");
        let start = Instant::now();
        let ok = flush_blocking(Duration::from_secs(5));
        assert!(!ok, "flush_blocking must report false when background save fails");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "flush_blocking must wake promptly on write error instead of waiting for timeout"
        );
        assert!(
            last_persist_error().is_some(),
            "last_persist_error must record the disk write failure"
        );

        // Remove the blocking directory and verify the next mutation persists cleanly.
        std::fs::remove_dir_all(&prefs_path).expect("remove blocking directory");
        let _ = set_ui_accent("#00aaff");
        assert!(
            flush_blocking(Duration::from_secs(5)),
            "flush_blocking must succeed once the I/O fault clears"
        );
        assert!(
            last_persist_error().is_none(),
            "last_persist_error must clear after a successful save"
        );
        invalidate_cache();
        assert_eq!(Prefs::load().ui_accent, "00aaff");
    }
}
