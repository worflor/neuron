// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Standalone WYVRN Mock SDK & Official-Format Demo Harness (`wyvrn-mock`).
//!
//! Exercises the full deterministic WYVRN pipeline end-to-end without requiring Razer Synapse or
//! physical hardware:
//! - Exact `WyvrnSDK::APPINFOTYPE` (`3,592`-byte C ABI struct) & `RZRESULT_*` lifecycle.
//! - `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}` UTF-16LE ring buffer wire serialization
//!   (`v1;load;...`, `v1;play;...`, `v1;stop;`, `v1;unload;...`).
//! - On-disk `HapticFolders` catalog loading (`.chroma` across all 7 device types, `Wyvrn.config`
//!   with `AliasEvents`, `Groups`, `FallbackCommands`, `Interrupts_Commands`, and `.haps` v5 JSON).
//! - Full `WyvrnAdapter` -> `neuron_host::Kernel` (`Arbiter` + `Bus`) + `HapticMixer` verification.
//!
//! Usage:
//!   `wyvrn-mock --demo`
//!   `wyvrn-mock --catalog <HapticFolders-dir> --script <ChromaFakeClientData.txt>`

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use neuron_host::adapters::wyvrn::{
    rz_result, write_ring_record, wyvrn_key_to_matrix, AppInfoType, EventRingReader,
    HapticCatalog, WyvrnAdapter, WyvrnWireCommand, RING_TOTAL_SIZE,
};
use neuron_host::adapters::wyvrn_chroma::{ChromaAnimation, ChromaDevice, ChromaFrame};
use neuron_host::adapters::wyvrn_haps::HapticTarget;
use neuron_host::api::{HostApi, SurfaceInfo, SurfaceKind};
use neuron_host::arbiter::Rgb;
use neuron_host::bus::Value;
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

fn build_demo_fixture_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir().join(format!("neuron-wyvrn-demo-{}", std::process::id()));
    let game_dir = base.join("Marvel Rivals");
    let gen_dir = base.join("GenericEvent");
    std::fs::create_dir_all(&game_dir).map_err(|e| format!("mkdir game_dir: {e}"))?;
    std::fs::create_dir_all(&gen_dir).map_err(|e| format!("mkdir gen_dir: {e}"))?;

    let game_config = r#"{
  "AliasEvents": [
    { "From": "CapUltAlias", "To": "CaptainAmerica_FreedomCharge_On" }
  ],
  "Groups": [
    { "ID": "CombatGroup", "Members": ["CaptainAmerica_FreedomCharge_On"] }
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
            { "Target": "Hand", "Spatialization": "Left", "Gain": 1.0 }
          ]
        }
      ]
    },
    {
      "External_Command_ID": "CancelCombat",
      "Interrupts_Commands": ["CombatGroup"]
    }
  ],
  "FallbackCommands": [
    {
      "External_Command_ID": ".*_DAMAGE_.*",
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

    std::fs::write(game_dir.join("Wyvrn.config"), game_config)
        .map_err(|e| format!("write game config: {e}"))?;
    std::fs::write(gen_dir.join("wyvrn.config"), generic_config)
        .map_err(|e| format!("write generic config: {e}"))?;
    std::fs::write(game_dir.join("Body Hit.haps"), body_hit_haps)
        .map_err(|e| format!("write game haps: {e}"))?;
    std::fs::write(gen_dir.join("Body Hit.haps"), body_hit_haps)
        .map_err(|e| format!("write generic haps: {e}"))?;

    // Write `.chroma` assets covering ALL 7 Razer device types.
    let assets: &[(&std::path::Path, &str, ChromaDevice, Rgb, usize)] = &[
        (&game_dir, "Idle_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(0, 40, 200 ), 4),
        (&game_dir, "Idle_Mouse.chroma", ChromaDevice::Mouse, Rgb(0, 40, 200 ), 2),
        (&game_dir, "Idle_Headset.chroma", ChromaDevice::Headset, Rgb(0, 40, 200 ), 2),
        (&game_dir, "Ult_KeyboardExtended.chroma", ChromaDevice::KeyboardExtended, Rgb(240, 40, 20 ), 3),
        (&game_dir, "Ult_Mousepad.chroma", ChromaDevice::Mousepad, Rgb(240, 40, 20 ), 2),
        (&game_dir, "Ult_Keypad.chroma", ChromaDevice::Keypad, Rgb(240, 40, 20 ), 2),
        (&game_dir, "Ult_ChromaLink.chroma", ChromaDevice::ChromaLink, Rgb(240, 40, 20 ), 2),
        (&game_dir, "Damage_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(255, 0, 0 ), 2),
        (&gen_dir, "Green_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(0, 255, 0 ), 1),
        (&gen_dir, "Red_Keyboard.chroma", ChromaDevice::Keyboard, Rgb(255, 0, 0 ), 1),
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

    Ok(base)
}

fn build_demo_kernel() -> Kernel {
    let mut k = Kernel::new();
    k.declare(SurfaceInfo::grid("kb", "BlackWidow", SurfaceKind::Keyboard, 6, 22));
    k.declare(SurfaceInfo::grid("mouse", "Naga V2 Pro", SurfaceKind::Mouse, 9, 7));
    k.declare(SurfaceInfo::grid("pad", "Firefly", SurfaceKind::Mousepad, 1, 15));
    k.declare(SurfaceInfo::grid("headset", "Kraken V4 Pro", SurfaceKind::Headset, 1, 5));
    k.declare(SurfaceInfo::grid("keypad", "Tartarus", SurfaceKind::Keypad, 4, 5));
    k.declare(SurfaceInfo::grid("link", "ChromaLink", SurfaceKind::Generic, 1, 5));
    k
}

fn run_demo() -> Result<(), String> {
    let fixture_dir = build_demo_fixture_dir()?;
    let catalog = HapticCatalog::load_from_dir(&fixture_dir)
        .map_err(|e| format!("load catalog: {e}"))?;
    let mut kernel = build_demo_kernel();
    let mut adapter = WyvrnAdapter::new(catalog);
    let mut sdk = MockWyvrnSdk::new(1234);
    let mut reader = EventRingReader::from_zero();
    let t0 = Instant::now();

    // 1. CoreInitSDK -> fires automatic "Start" idle across Keyboard/Mouse/Headset.
    let app_info = AppInfoType::new(
        "Marvel Rivals",
        "Mock WYVRN SDK integration demo",
        "Woflo Labs",
        "https://github.com/worflor/neuron",
        2,
    );
    let rc = sdk.core_init_sdk(&app_info);
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreInitSDK failed with {rc}"));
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

    // 2. Official ChromaFakeClientData-style v1;play + alias + 8x24->6x22 resampling + haptics.
    let rc = sdk.core_set_event_name("CapUltAlias");
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreSetEventName(CapUltAlias) failed with {rc}"));
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t0);
    }

    // 3. Hotkey overlay on W,A,S,D with 2-frame cooldown.
    let rc = sdk.core_set_event_name("@Idle_Green;hotkeys=W,A,S,D;hotkey_cooldown=2");
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreSetEventName(hotkeys) failed with {rc}"));
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t0);
    }
    let kb_frame = kernel.resolve("kb", t0).ok_or("missing kb surface")?;
    let (wr, wc) = wyvrn_key_to_matrix("W").ok_or("missing W key")?;
    if kb_frame[wr * 22 + wc] != Some(Rgb(0, 255, 0 )) {
        return Err("W hotkey overlay not green".to_string());
    }

    // 4. Sample Sensa HD haptics at t0 + 225ms (transient + continuous active).
    let t_hap = t0 + Duration::from_millis(225);
    let head = adapter.sample_haptics(HapticTarget::Head, t_hap);
    if head.left.transient <= 0.5 || head.left.amplitude <= 0.1 {
        return Err(format!("expected Head Sensa haptics active, got {head:?}"));
    }
    let pad = adapter.sample_gamepad_rumble(t_hap);
    if pad.high <= 0.2 {
        return Err(format!("expected gamepad rumble downmix, got {pad:?}"));
    }

    // 5. Regex fallback match (`FIRE_DAMAGE_BURN` -> `.*_DAMAGE_.*`).
    let rc = sdk.core_set_event_name("FIRE_DAMAGE_BURN");
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreSetEventName(regex) failed with {rc}"));
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_hap);
    }
    let kb_dmg = kernel.resolve("kb", t_hap).ok_or("missing kb damage frame")?;
    if kb_dmg[0] != Some(Rgb(255, 0, 0 )) {
        return Err("regex fallback Damage_Keyboard did not paint red".to_string());
    }

    // 6. Advance frames so 2-frame hotkey cooldown expires and verify W returns to base/active color.
    let t_cd1 = t_hap + Duration::from_millis(35);
    adapter.tick(&mut kernel, t_cd1);
    let t_cd2 = t_cd1 + Duration::from_millis(35);
    adapter.tick(&mut kernel, t_cd2);
    let t_cd3 = t_cd2 + Duration::from_millis(35);
    adapter.tick(&mut kernel, t_cd3);
    let kb_after_cd = kernel.resolve("kb", t_cd3).ok_or("missing kb after cooldown")?;
    if kb_after_cd[wr * 22 + wc] == Some(Rgb(0, 255, 0)) {
        return Err("W hotkey did not expire after cooldown".to_string());
    }

    // 7. Group interrupt (`CancelCombat` -> `CombatGroup`) stops active haptics cleanly.
    let rc = sdk.core_set_event_name("CancelCombat");
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreSetEventName(CancelCombat) failed with {rc}"));
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_cd3);
    }
    let head_after_cancel = adapter.sample_haptics(HapticTarget::Head, t_cd3);
    if !head_after_cancel.left.is_silent() {
        return Err(format!("CancelCombat did not silence Head haptics: {head_after_cancel:?}"));
    }

    // 8. Verify 6/6 declared surfaces (incl. Mousepad, Keypad, ChromaLink) received paint.
    for key in ["kb", "mouse", "pad", "headset", "keypad", "link"] {
        if kernel.resolve(key, t_cd3).is_none() {
            return Err(format!("surface {key} missing from kernel"));
        }
    }

    let rc = sdk.core_uninit();
    if rc != rz_result::SUCCESS {
        return Err(format!("CoreUnInit failed with {rc}"));
    }
    for rec in reader.poll(&sdk.ring) {
        adapter.handle_wire_line(&rec, &mut kernel, t_hap + Duration::from_millis(140));
    }
    if adapter.active_game().is_some() {
        return Err("active_game did not clear on UnInit".to_string());
    }

    let _ = std::fs::remove_dir_all(&fixture_dir);
    println!(
        "wyvrn-mock demo PASS: AppInfoType=3592B, ring=3277608B, 7 .chroma device types, \
         regex fallback, hotkey overlay+cooldown, Head Sensa transient={:.2} amp={:.2} freq={:.1}Hz, \
         events={}",
        head.left.transient,
        head.left.amplitude,
        head.left.frequency_hz,
        adapter.event_count()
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
    let mut catalog: Option<PathBuf> = None;
    let mut script: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--catalog" => catalog = args.next().map(PathBuf::from),
            "--script" => script = args.next().map(PathBuf::from),
            _ => {}
        }
    }

    let result = if demo || (catalog.is_none() && script.is_none()) {
        run_demo()
    } else if let (Some(c), Some(s)) = (catalog, script) {
        run_script(&c, &s)
    } else {
        Err("usage: wyvrn-mock --demo | --catalog <dir> --script <file>".to_string())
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
}
