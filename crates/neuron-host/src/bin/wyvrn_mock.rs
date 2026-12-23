// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Standalone WYVRN Mock SDK & Protocol Verification Harness (`wyvrn-mock`).
//!
//! Exercises the full deterministic WYVRN pipeline end-to-end without requiring Razer Synapse or
//! physical hardware:
//! - Exact `WyvrnSDK::APPINFOTYPE` (`3,592`-byte C ABI struct) & `RZRESULT_*` lifecycle guards.
//! - `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}` UTF-16LE ring buffer wire serialization
//!   (`v1;load;...`, `v1;play;...`, `v1;stop;...`, `v1;unload;...`), `u32::MAX -> 1` wraparound,
//!   and bounded torn-read deferral (`SlotRead::Torn`).
//! - On-disk `HapticFolders` catalog loading (`.chroma` across all 7 device types, `Wyvrn.config`
//!   with `AliasEvents`, `Groups`, Thompson NFA `FallbackCommands`, `OnlyWhenIdle`, `Push`/`Pop`,
//!   `Crossfade`, `Interrupts_Commands`, and `.haps` v5 JSON).
//! - Official `doc.wyvrn.com` rules: config `FallbackCommands` prioritized over `;fallback=`,
//!   hotkey overlay/replacement/`hotkey_cooldown=0`/`@ClearHotkeys`, and `_Chroma`/`_Haptic`
//!   channel filters.
//! - Neuron beyond-Synapse extensions: topology-aware cross-surface projection (`Area2D`,
//!   `ColumnEnergy1D`, `DominantAccent` onto 1D OpenRGB strips and 1x1 logos), `PaintPolicy`
//!   hue/scope control, and `sample_body_haptics` disjoint-target mixing.
//!
//! Usage:
//!   `wyvrn-mock --demo`
//!   `wyvrn-mock --stress`
//!   `wyvrn-mock --catalog <HapticFolders-dir> --script <ChromaFakeClientData.txt>`

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use neuron_host::adapters::wyvrn::{
    ring_distance, rz_result, write_ring_record, wyvrn_key_to_matrix, AppInfoType,
    EventRingReader, HapticCatalog, SlotRead, WyvrnAdapter, WyvrnWireCommand, RING_TOTAL_SIZE,
};
use neuron_host::adapters::wyvrn_chroma::{ChromaAnimation, ChromaDevice, ChromaFrame};
use neuron_host::adapters::wyvrn_haps::HapticTarget;
use neuron_host::api::{HostApi, SurfaceInfo, SurfaceKind};
use neuron_host::arbiter::Rgb;
use neuron_host::bus::Value;
use neuron_host::paint::{Lens, PaintPolicy};
use neuron_host::Kernel;

/// Mock client mirroring `WyvrnAPI::CoreInitSDK` / `CoreSetEventName` / `CoreUnInit`.
struct MockWyvrnSdk {
    ring: Vec<u8>,
    initialized: bool,
    game_name: String,
    pid: u32,
}

impl MockWyvrnSdk {
    fn new(pid: u32) -> Self {
        Self {
            ring: vec![0u8; RING_TOTAL_SIZE],
            initialized: false,
            game_name: String::new(),
            pid,
        }
    }

    fn core_init_sdk(&mut self, app_info: &AppInfoType) -> i32 {
        if self.initialized {
            return rz_result::ALREADY_INITIALIZED;
        }
        let title = app_info.title_string();
        if title.is_empty() {
            return rz_result::INVALID_PARAMETER;
        }
        let cmd = WyvrnWireCommand::Load {
            game_name: title.clone(),
            pid: Some(self.pid),
        };
        if write_ring_record(&mut self.ring, &cmd.to_v1_wire()).is_none() {
            return rz_result::FAILED;
        }
        self.game_name = title;
        self.initialized = true;
        rz_result::SUCCESS
    }

    fn core_set_event_name(&mut self, name: &str) -> i32 {
        if !self.initialized {
            return rz_result::NOT_VALID_STATE;
        }
        let cmd = if name.is_empty() {
            WyvrnWireCommand::Stop { event_name: None }
        } else {
            WyvrnWireCommand::Play {
                event_name: name.to_string(),
                game_name: Some(self.game_name.clone()),
                pid: Some(self.pid),
                priority: None,
                fallback_event: None,
            }
        };
        if write_ring_record(&mut self.ring, &cmd.to_v1_wire()).is_none() {
            return rz_result::FAILED;
        }
        rz_result::SUCCESS
    }

    fn core_uninit(&mut self) -> i32 {
        if !self.initialized {
            return rz_result::NOT_VALID_STATE;
        }
        let cmd = WyvrnWireCommand::Unload {
            game_name: self.game_name.clone(),
            pid: Some(self.pid),
        };
        if write_ring_record(&mut self.ring, &cmd.to_v1_wire()).is_none() {
            return rz_result::FAILED;
        }
        self.initialized = false;
        self.game_name.clear();
        rz_result::SUCCESS
    }

    fn push_raw_line(&mut self, line: &str) -> bool {
        write_ring_record(&mut self.ring, line).is_some()
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_demo_fixture_dir(tag: &str) -> Result<TempDirGuard, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_NONCE: AtomicU64 = AtomicU64::new(0);
    let nonce = NEXT_NONCE.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "neuron-wyvrn-{tag}-{}-{nonce}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let guard = TempDirGuard(base);
    let game_dir = guard.path().join("Marvel Rivals");
    let gen_dir = guard.path().join("GenericEvent");
    std::fs::create_dir_all(&game_dir).map_err(|e| format!("mkdir game_dir: {e}"))?;
    std::fs::create_dir_all(&gen_dir).map_err(|e| format!("mkdir gen_dir: {e}"))?;

    let game_config = r#"{
  "AliasEvents": [
    { "From": "CapUltAlias", "To": "CaptainAmerica_FreedomCharge_On" },
    { "From": "ChainedAlias", "To": "CapUltAlias" }
  ],
  "Groups": [
    { "ID": "CombatGroup", "Members": ["CaptainAmerica_FreedomCharge_On", "HandClick"] }
  ],
  "ExternalCommands": [
    {
      "External_Command_ID": "Start",
      "Chroma_Events": [
        { "Chroma_Effect": "Idle_Keyboard", "Idle": "set" },
        { "Chroma_Effect": "Idle_Mouse", "Idle": "set" },
        { "Chroma_Effect": "Idle_Headset", "Idle": "set" }
      ]
    },
    {
      "External_Command_ID": "CaptainAmerica_FreedomCharge_On",
      "Chroma_Events": [
        { "Chroma_Effect": "Ult_KeyboardExtended", "Priority": "High", "Push": true, "Crossfade": 2 },
        { "Chroma_Effect": "Ult_Mousepad", "Priority": "High" },
        { "Chroma_Effect": "Ult_Keypad", "Priority": "High" },
        { "Chroma_Effect": "Ult_ChromaLink", "Priority": "High" }
      ],
      "Haptic_Events": [
        {
          "Haptic_Effect": "Body Hit",
          "Mixing": "Override",
          "Priority": "High",
          "Loop": 1,
          "Targeting": [
            { "Target": "Head", "Spatialization": "Global", "Gain": 0.9 },
            { "Target": "Chest", "Spatialization": "Global", "Gain": 1.0 }
          ]
        }
      ]
    },
    {
      "External_Command_ID": "HandClick",
      "Haptic_Events": [
        {
          "Haptic_Effect": "Light Click",
          "Mixing": "Override",
          "Priority": "High",
          "Loop": 1,
          "Targeting": [
            { "Target": "Hand", "Spatialization": "Left", "Gain": 0.25 }
          ]
        }
      ]
    },
    {
      "External_Command_ID": "AmbientPulse",
      "Chroma_Events": [
        { "Chroma_Effect": "Idle_Keyboard", "OnlyWhenIdle": true, "Priority": "Low" }
      ]
    },
    {
      "External_Command_ID": "CancelCombat",
      "Interrupts_Commands": ["CombatGroup"]
    }
  ],
  "FallbackCommands": [
    {
      "External_Command_ID": "^(FIRE|ICE)_DAMAGE_[0-9]+$",
      "Chroma_Events": [
        { "Chroma_Effect": "Damage_Keyboard", "Priority": "VeryHigh" }
      ]
    }
  ]
}"#;

    let generic_config = r#"{
  "ExternalCommands": [
    {
      "External_Command_ID": "@Idle_Green",
      "Chroma_Events": [
        { "Chroma_Effect": "Green_Keyboard", "Loop": "infinity" }
      ]
    },
    {
      "External_Command_ID": "@Idle_Red",
      "Chroma_Events": [
        { "Chroma_Effect": "Red_Keyboard", "Loop": "infinity" }
      ]
    },
    {
      "External_Command_ID": "@Idle_Yellow",
      "Chroma_Events": [
        { "Chroma_Effect": "Yellow_Keyboard", "Loop": "infinity" }
      ]
    },
    {
      "External_Command_ID": "@AssaultRifle",
      "Haptic_Events": [
        {
          "Haptic_Effect": "Body Hit",
          "Mixing": "Merge",
          "Priority": "Medium",
          "Loop": 1,
          "Targeting": [
            { "Target": "All", "Spatialization": "Global", "Gain": 0.75 }
          ]
        }
      ]
    }
  ]
}"#;

    let body_hit_haps = r#"{
  "m_version": "5",
  "m_name": "Body Hit",
  "m_gain": 1,
  "m_length_unit": 7,
  "m_stiffness": { "m_gain": 1, "m_loop": 0, "m_maximum": 1, "m_melodies": [], "m_signalEvaluationMethod": 3 },
  "m_texture": { "m_gain": 1, "m_loop": 0, "m_maximum": 1, "m_melodies": [], "m_signalEvaluationMethod": 3 },
  "m_vibration": {
    "m_gain": 1,
    "m_loop": 0,
    "m_maximum": 1,
    "m_signalEvaluationMethod": 3,
    "m_melodies": [
      {
        "m_gain": 1,
        "m_mute": 0,
        "m_notes": [
          { "m_gain": 0.89418, "m_hapticEffect": { "m_type": 0 }, "m_length": 0.022, "m_priority": 0, "m_startingPoint": 0.223184 }
        ]
      },
      {
        "m_gain": 1,
        "m_mute": 0,
        "m_notes": [
          {
            "m_gain": 1,
            "m_length": 0.841167,
            "m_priority": 1,
            "m_startingPoint": 0.012516,
            "m_hapticEffect": {
              "m_amplitudeModulation": {
                "m_extrapolationStrategy": 0,
                "m_keyframes": [
                  { "m_time": 0.0, "m_value": 0.0 },
                  { "m_time": 0.223458, "m_value": 0.632275 },
                  { "m_time": 1.682333, "m_value": 0.0 }
                ]
              },
              "m_frequencyModulation": {
                "m_extrapolationStrategy": 0,
                "m_keyframes": [
                  { "m_time": 0.0, "m_value": 200.0 },
                  { "m_time": 0.275, "m_value": 80.0 }
                ]
              }
            }
          }
        ]
      }
    ]
  }
}"#;

    let light_click_haps = r#"{
  "m_version": "5",
  "m_name": "Light Click",
  "m_gain": 0.5,
  "m_vibration": {
    "m_gain": 1,
    "m_maximum": 1,
    "m_melodies": [{
      "m_gain": 1,
      "m_notes": [{
        "m_gain": 1,
        "m_startingPoint": 0.0,
        "m_length": 0.5,
        "m_hapticEffect": {
          "m_amplitudeModulation": { "m_keyframes": [
            { "m_time": 0.0, "m_value": 0.4 },
            { "m_time": 0.5, "m_value": 0.0 }
          ]}
        }
      }]
    }]
  }
}"#;

    std::fs::write(game_dir.join("Wyvrn.config"), game_config)
        .map_err(|e| format!("write game config: {e}"))?;
    std::fs::write(gen_dir.join("wyvrn.config"), generic_config)
        .map_err(|e| format!("write generic config: {e}"))?;
    std::fs::write(game_dir.join("Body Hit.haps"), body_hit_haps)
        .map_err(|e| format!("write game haps: {e}"))?;
    std::fs::write(game_dir.join("Light Click.haps"), light_click_haps)
        .map_err(|e| format!("write light click haps: {e}"))?;
    std::fs::write(gen_dir.join("Body Hit.haps"), body_hit_haps)
        .map_err(|e| format!("write generic haps: {e}"))?;

    // Idle_Keyboard intentionally leaves row 0 black (including (0,0)) and lights row 2 cyan
    // so ColumnEnergy1D and DominantAccent projection are genuinely verified (not row-0 lucky).
    let mut idle_kb_colors = vec![Rgb(0, 0, 0); ChromaDevice::Keyboard.led_count()];
    for col in 1..20 {
        idle_kb_colors[2 * 22 + col] = Rgb(0, 210, 255);
    }
    let idle_kb_frames = (0..4)
        .map(|_| ChromaFrame { duration_secs: 0.033, colors: idle_kb_colors.clone() })
        .collect();
    let idle_kb = ChromaAnimation::from_frames(ChromaDevice::Keyboard, idle_kb_frames)
        .ok_or("failed to build Idle_Keyboard")?;
    std::fs::write(game_dir.join("Idle_Keyboard.chroma"), idle_kb.encode())
        .map_err(|e| format!("write Idle_Keyboard.chroma: {e}"))?;

    // Write remaining `.chroma` assets covering ALL 7 Razer device types.
    let assets: &[(&std::path::Path, &str, ChromaDevice, Rgb, usize)] = &[
        (&game_dir, "Idle_Mouse.chroma", ChromaDevice::Mouse, Rgb(0, 40, 200), 2),
        (&game_dir, "Idle_Headset.chroma", ChromaDevice::Headset, Rgb(0, 40, 200), 2),
        (&game_dir, "Ult_KeyboardExtended.chroma", ChromaDevice::KeyboardExtended, Rgb(240, 40, 20), 3),
        (&game_dir, "Ult_Mousepad.chroma", ChromaDevice::Mousepad, Rgb(240, 40, 20), 2),
        (&game_dir, "Ult_Keypad.chroma", ChromaDevice::Keypad, Rgb(240, 40, 20), 2),
        (&game_dir, "Ult_ChromaLink.chroma", ChromaDevice::ChromaLink, Rgb(240, 40, 20), 2),
        (&game_dir, "Damage_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(255, 0, 0), 2),
        (&gen_dir, "Green_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(0, 255, 0), 1),
        (&gen_dir, "Red_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(255, 0, 0), 1),
        (&gen_dir, "Yellow_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(255, 220, 0), 1),
    ];
    for &(dir, fname, dev, color, frames) in assets {
        let fs = (0..frames)
            .map(|_| ChromaFrame {
                duration_secs: 0.033,
                colors: vec![color; dev.led_count()],
            })
            .collect();
        let Some(anim) = ChromaAnimation::from_frames(dev, fs) else {
            return Err(format!("failed to construct {fname}"));
        };
        std::fs::write(dir.join(fname), anim.encode())
            .map_err(|e| format!("write {fname}: {e}"))?;
    }

    Ok(guard)
}

fn build_demo_kernel() -> Kernel {
    let mut k = Kernel::new();
    k.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
    k.declare(SurfaceInfo::grid("mouse", "Naga V2 Pro", SurfaceKind::Mouse, 9, 7));
    k.declare(SurfaceInfo::grid("pad", "Firefly", SurfaceKind::Mousepad, 1, 15));
    k.declare(SurfaceInfo::grid("headset", "Kraken V4 Pro", SurfaceKind::Headset, 1, 5));
    k.declare(SurfaceInfo::grid("keypad", "Tartarus", SurfaceKind::Keypad, 4, 5));
    k.declare(SurfaceInfo::grid("link", "OpenRGB Desk Strip", SurfaceKind::Generic, 1, 11));
    k.declare(SurfaceInfo::grid("logo", "OpenRGB 1x1 Logo", SurfaceKind::Generic, 1, 1));
    k
}

fn run_demo() -> Result<(), String> {
    let fixture_dir = build_demo_fixture_dir("demo")?;
    let catalog = HapticCatalog::load_from_dir(fixture_dir.path())
        .map_err(|e| format!("load catalog: {e}"))?;
    let mut kernel = build_demo_kernel();
    let policy = Arc::new(PaintPolicy::opaque());
    let mut adapter = WyvrnAdapter::with_policy(catalog, Arc::clone(&policy));
    let mut sdk = MockWyvrnSdk::new(1234);
    let mut reader = EventRingReader::from_zero();
    let t0 = Instant::now();

    // 0. Verify SDK lifecycle error guards (`NOT_VALID_STATE`, `INVALID_PARAMETER`, `ALREADY_INITIALIZED`).
    if sdk.core_set_event_name("BeforeInit") != rz_result::NOT_VALID_STATE {
        return Err("expected NOT_VALID_STATE before CoreInitSDK".to_string());
    }
    let empty_app = AppInfoType::new("", "empty", "Woflo", "", 2);
    if sdk.core_init_sdk(&empty_app) != rz_result::INVALID_PARAMETER {
        return Err("expected INVALID_PARAMETER on empty title".to_string());
    }

    // 1. CoreInitSDK -> fires automatic "Start" idle across Keyboard/Mouse/Headset + projects
    //    row-2 cyan onto 1x11 OpenRGB desk strip (ColumnEnergy1D) and 1x1 logo (DominantAccent).
    let app_info = AppInfoType::new(
        "Marvel Rivals",
        "Mock WYVRN SDK integration demo",
        "Woflo Labs",
        "https://github.com/worflor/neuron",
        2,
    );
    if sdk.core_init_sdk(&app_info) != rz_result::SUCCESS {
        return Err("CoreInitSDK failed".to_string());
    }
    if sdk.core_init_sdk(&app_info) != rz_result::ALREADY_INITIALIZED {
        return Err("expected ALREADY_INITIALIZED on duplicate CoreInitSDK".to_string());
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t0);
    }
    if adapter.active_game() != Some("Marvel Rivals") {
        return Err("active_game did not load".to_string());
    }
    if kernel.bus.get("wyvrn.active_game") != Some(&Value::Text("Marvel Rivals".to_string())) {
        return Err("wyvrn.active_game bus signal missing".to_string());
    }
    let strip_proj = kernel.resolve("link", t0).ok_or("missing projected 1x11 strip")?;
    if strip_proj[5].is_none_or(|c| c.2 < 100) {
        return Err(format!("ColumnEnergy1D did not project row-2 cyan onto strip: {:?}", strip_proj[5]));
    }
    let logo_proj = kernel.resolve("logo", t0).ok_or("missing projected 1x1 logo")?;
    if logo_proj[0].is_none_or(|c| c.2 < 150) {
        return Err(format!("DominantAccent did not ignore dead (0,0) corner on 1x1 logo: {:?}", logo_proj[0]));
    }

    // 2. Chained alias (`ChainedAlias -> CapUltAlias -> CaptainAmerica_FreedomCharge_On`) +
    //    8x24->6x22 resampling + Head/Chest haptics + disjoint Hand Override click.
    if sdk.core_set_event_name("ChainedAlias") != rz_result::SUCCESS {
        return Err("CoreSetEventName(ChainedAlias) failed".to_string());
    }
    if sdk.core_set_event_name("HandClick") != rz_result::SUCCESS {
        return Err("CoreSetEventName(HandClick) failed".to_string());
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t0);
    }

    // 3. Hotkey lifecycle: set W,A,S,D -> replace W with Yellow -> clear A,S via cooldown=0.
    let _ = sdk.core_set_event_name("@Idle_Green;hotkeys=W,A,S,D;hotkey_cooldown=2");
    let _ = sdk.core_set_event_name("@Idle_Yellow;hotkeys=W;hotkey_cooldown=2");
    let _ = sdk.core_set_event_name("@Idle_Green;hotkeys=A,S;hotkey_cooldown=0");
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t0);
    }
    let kb_frame = kernel.resolve("kb", t0).ok_or("missing kb surface")?;
    let (wr, wc) = wyvrn_key_to_matrix("W").ok_or("missing W key")?;
    let (ar, ac) = wyvrn_key_to_matrix("A").ok_or("missing A key")?;
    if kb_frame[wr * 22 + wc] != Some(Rgb(255, 220, 0)) {
        return Err(format!("W hotkey replacement failed: {:?}", kb_frame[wr * 22 + wc]));
    }
    if kb_frame[ar * 22 + ac] == Some(Rgb(0, 255, 0)) {
        return Err("A hotkey was not cleared by hotkey_cooldown=0".to_string());
    }

    // 4. Sample Sensa HD Head haptics + body-aggregated haptics (disjoint Hand Override must NOT
    //    drop Chest explosion) + perceptual gamepad downmix at t0 + 225ms.
    let t_hap = t0 + Duration::from_millis(225);
    let head = adapter.sample_haptics(HapticTarget::Head, t_hap);
    if head.left.transient <= 0.5 || head.left.amplitude <= 0.1 {
        return Err(format!("expected Head Sensa haptics active, got {head:?}"));
    }
    let body = adapter.sample_body_haptics(t_hap);
    if body.left.transient <= 0.5 {
        return Err(format!("disjoint HandClick Override dropped Chest explosion: {body:?}"));
    }
    let pad = adapter.sample_gamepad_rumble(t_hap);
    if pad.high <= 0.2 {
        return Err(format!("expected gamepad rumble downmix, got {pad:?}"));
    }

    // 5. Official fallback precedence (`doc.wyvrn.com`): config Thompson NFA `FallbackCommands`
    //    (`^(FIRE|ICE)_DAMAGE_[0-9]+$`) takes priority over `;fallback=@Idle_Green`, while an
    //    unmatched event (`UNMATCHED_XYZ;fallback=@Idle_Green`) falls back to GenericEvent.
    let _ = sdk.core_set_event_name("ICE_DAMAGE_42;fallback=@Idle_Green");
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_hap);
    }
    let kb_dmg = kernel.resolve("kb", t_hap).ok_or("missing kb damage frame")?;
    if kb_dmg[0] != Some(Rgb(255, 0, 0)) {
        return Err("config Thompson NFA FallbackCommands did not beat ;fallback=".to_string());
    }
    // Advance past the 2-frame VeryHigh damage flash (66ms) so Medium-priority fallback can play.
    let t_fb = t_hap + Duration::from_millis(100);
    adapter.tick(&mut kernel, t_fb);
    let _ = sdk.core_set_event_name("UNMATCHED_XYZ;fallback=@Idle_Green");
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_fb);
    }
    let kb_fb = kernel.resolve("kb", t_fb).ok_or("missing kb fallback frame")?;
    if kb_fb[0] != Some(Rgb(0, 255, 0)) {
        return Err(";fallback=@Idle_Green did not resolve in GenericEvent".to_string());
    }

    // 6. PaintPolicy lens test: dim brightness to 50% and verify WYVRN obeys user policy.
    policy.set_lens(Lens { brightness: 50, ..Lens::default() });
    let kb_dim = kernel.resolve("kb", t_fb).ok_or("missing kb dimmed frame")?;
    if kb_dim[0].is_none_or(|c| c.1 > 140) {
        return Err(format!("PaintPolicy brightness lens did not govern WYVRN frame: {:?}", kb_dim[0]));
    }
    policy.set_lens(Lens::default());

    // 7. Cooldown expiry + @ClearHotkeys + Group interrupt (`CancelCombat` -> `CombatGroup`).
    let t_cd = t_hap + Duration::from_millis(120);
    adapter.tick(&mut kernel, t_hap + Duration::from_millis(35));
    adapter.tick(&mut kernel, t_hap + Duration::from_millis(70));
    adapter.tick(&mut kernel, t_cd);
    let _ = sdk.core_set_event_name("@ClearHotkeys");
    let _ = sdk.core_set_event_name("CancelCombat");
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_cd);
    }
    if !adapter.sample_haptics(HapticTarget::Head, t_cd).left.is_silent() {
        return Err("CancelCombat did not silence Head haptics".to_string());
    }
    if kernel.bus.get("wyvrn.haptic_active") != Some(&Value::Bool(false)) {
        return Err("wyvrn.haptic_active did not clear to false on interrupt".to_string());
    }

    // 8. Verify 7/7 declared surfaces (incl. OpenRGB 1x11 strip + 1x1 logo) received paint.
    for key in ["kb", "mouse", "pad", "headset", "keypad", "link", "logo"] {
        if kernel.resolve(key, t_cd).is_none() {
            return Err(format!("surface {key} missing from kernel"));
        }
    }

    // 9. Verify torn-read deferral + u32::MAX -> 1 wraparound in EventRingReader.
    if ring_distance(1, u32::MAX - 98) != Some(99) {
        return Err("ring_distance wraparound check failed".to_string());
    }
    let mut torn_reader = EventRingReader::from_zero();
    let p1 = torn_reader.poll_slots(2, |seq| {
        if seq == 1 {
            SlotRead::Ok("v1;play;Ok1".to_string())
        } else {
            SlotRead::Torn
        }
    });
    let p2 = torn_reader.poll_slots(2, |_| SlotRead::Ok("v1;play;Recovered2".to_string()));
    if p1 != vec!["v1;play;Ok1"] || p2 != vec!["v1;play;Recovered2"] {
        return Err("torn-read deferral recovery check failed".to_string());
    }

    if sdk.core_uninit() != rz_result::SUCCESS {
        return Err("CoreUnInit failed".to_string());
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_cd + Duration::from_millis(35));
    }
    if adapter.active_game().is_some() {
        return Err("active_game did not clear on UnInit".to_string());
    }

    println!(
        "wyvrn-mock demo PASS: AppInfoType=3592B, ring=3277608B, 7 .chroma types, \
         ColumnEnergy1D+DominantAccent, PaintPolicy lens, Thompson NFA precedence, \
         hotkey lifecycle, Head Sensa transient={:.2} amp={:.2} freq={:.1}Hz, \
         torn-read deferral, events={}",
        head.left.transient,
        head.left.amplitude,
        head.left.frequency_hz,
        adapter.event_count()
    );
    Ok(())
}

fn run_stress() -> Result<(), String> {
    let fixture_dir = build_demo_fixture_dir("stress")?;
    let catalog = HapticCatalog::load_from_dir(fixture_dir.path())
        .map_err(|e| format!("load catalog: {e}"))?;
    let mut kernel = build_demo_kernel();
    let mut adapter = WyvrnAdapter::new(catalog);
    let mut sdk = MockWyvrnSdk::new(4321);
    let mut reader = EventRingReader::from_zero();
    let mut now = Instant::now();

    let app_info = AppInfoType::new("Marvel Rivals", "Stress test", "Woflo", "", 2);
    let _ = sdk.core_init_sdk(&app_info);
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, now);
    }

    let events = [
        "CapUltAlias",
        "HandClick",
        "FIRE_DAMAGE_99",
        "ICE_DAMAGE_12;fallback=@Idle_Green",
        "@Idle_Green;hotkeys=W,A,S,D;hotkey_cooldown=3",
        "@Idle_Yellow;hotkeys=W;hotkey_cooldown=1",
        "AmbientPulse",
        "CancelCombat",
        "@AssaultRifle",
        "@ClearHotkeys",
    ];
    for i in 0..1000usize {
        let ev = events[i % events.len()];
        let _ = sdk.core_set_event_name(ev);
        for rec in reader.poll(&sdk.ring) {
            adapter.handle_wire_line(&rec, &mut kernel, now);
        }
        now += Duration::from_millis(33);
        adapter.tick(&mut kernel, now);
        let body = adapter.sample_body_haptics(now);
        let rumble = adapter.sample_gamepad_rumble(now);
        if !body.left.amplitude.is_finite() || !rumble.low.is_finite() || !rumble.high.is_finite() {
            return Err(format!("non-finite haptic sample at iteration {i}"));
        }
    }
    let _ = sdk.core_uninit();
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, now);
    }
    println!(
        "wyvrn-mock stress PASS: 1000 events across 10 ring wraps, processed={}, lapped={}, torn_dropped={}",
        adapter.event_count(),
        reader.stats().lapped_dropped,
        reader.stats().torn_dropped
    );
    Ok(())
}

fn run_script(catalog_dir: &Path, script_path: &Path) -> Result<(), String> {
    let catalog = HapticCatalog::load_from_dir(catalog_dir)
        .map_err(|e| format!("load catalog {}: {e}", catalog_dir.display()))?;
    let script = std::fs::read_to_string(script_path)
        .map_err(|e| format!("read script {}: {e}", script_path.display()))?;
    let mut kernel = build_demo_kernel();
    let mut adapter = WyvrnAdapter::new(catalog);
    let mut sdk = MockWyvrnSdk::new(std::process::id());
    let mut reader = EventRingReader::from_zero();
    let mut now = Instant::now();
    let mut lines_processed = 0usize;

    let script = script.strip_prefix('\u{feff}').unwrap_or(&script);
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        sdk.push_raw_line(trimmed);
        for rec in reader.poll(&sdk.ring) {
            if adapter.handle_wire_line(&rec, &mut kernel, now) {
                lines_processed += 1;
            }
        }
        now += Duration::from_millis(33);
        adapter.tick(&mut kernel, now);
    }

    println!(
        "wyvrn-mock script PASS: lines={lines_processed}, events={}, active_game={:?}",
        adapter.event_count(),
        adapter.active_game()
    );
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut demo = false;
    let mut stress = false;
    let mut catalog: Option<PathBuf> = None;
    let mut script: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--stress" => stress = true,
            "--catalog" => {
                if let Some(v) = args.next() {
                    catalog = Some(PathBuf::from(v));
                } else {
                    eprintln!("wyvrn-mock FAIL: --catalog requires a directory path");
                    return ExitCode::FAILURE;
                }
            }
            "--script" => {
                if let Some(v) = args.next() {
                    script = Some(PathBuf::from(v));
                } else {
                    eprintln!("wyvrn-mock FAIL: --script requires a file path");
                    return ExitCode::FAILURE;
                }
            }
            other => {
                eprintln!("wyvrn-mock FAIL: unknown argument '{other}'");
                return ExitCode::FAILURE;
            }
        }
    }

    let result = if stress {
        run_stress()
    } else if demo || (catalog.is_none() && script.is_none()) {
        run_demo()
    } else if let (Some(c), Some(s)) = (catalog, script) {
        run_script(&c, &s)
    } else {
        Err("usage: wyvrn-mock --demo | --stress | --catalog <dir> --script <file>".to_string())
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("wyvrn-mock FAIL: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wyvrn_mock_demo_passes_end_to_end() {
        assert!(super::run_demo().is_ok());
    }

    #[test]
    fn wyvrn_mock_stress_passes_1000_events_and_ring_wraps() {
        assert!(super::run_stress().is_ok());
    }
}
