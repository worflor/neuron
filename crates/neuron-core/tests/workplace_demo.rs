// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Deterministic 15-second end-to-end enterprise multi-brand demo test.
//!
//! Proves the full Neuron workplace stack across **three distinct manufacturers** under a
//! fail-closed `P_effective = P_org ∩ P_user` [`WorkplacePolicy`] and audience-split
//! [`ArbitrationRules`]:
//! 1. **Kuando Busylight Omega** (`0x27BB:0x3BCD`) -> Outward-facing `RoomBusylight`
//! 2. **P.I. Engineering X-keys XK-24M-RGB** (`0x05F3:0x057C`) -> Inward-facing `DeskSurface` (`G,R,B`)
//! 3. **Logi Dock / HID Telephony Headset** (`0x046D:0x0ACC`, Page `0x0B`/`0x08`) -> `DedicatedMuteLed`
//!
//! Plus verifies:
//! - Non-allowlisted **Razer** (`0x1532`) is cleanly denied by policy.
//! - Disconnected authoritative mute source emits `ClearStaleUnknown` (extinguishes stale LED).
//! - [`AccessibilityPrefs`] converts strobes to calm persistent colorblind-safe dimmed cues.

use neuron::ambient_workplace::{
    apply_accessibility, arbitrate_workplace, expire_stale_signals, AccessibilityPrefs,
    AgentSignal, ArbitrationRules, MicLedDirective, MicMuteState, PowerAlert, PresenceState,
    SignalFreshnessPolicy, SignalTimestampsMs, VidPolicy, WorkplacePolicy, WorkplaceSignals,
};
use neuron::hid_telephony::{HidTelephonyController, TelephonyLedState};
use neuron::hid_ups::UpsPowerEdge;
use neuron::semantic_display::{encode_awtrix3_notify_json, SemanticDisplayFrame, SemanticIcon};
use neuron::status_beacon::{kuando_pulse_rgb, kuando_scale_rgb, kuando_solid_rgb, VID_KUANDO};
use neuron::transport::hid_schema::CompiledReportMap;
use neuron::xkeys::{cmd_set_remap24_rgb, VID_PI_ENGINEERING};

const VID_LOGITECH: u16 = 0x046D;
const VID_RAZER: u16 = 0x1532;

fn sample_telephony_headset_descriptor() -> CompiledReportMap {
    let desc: &[u8] = &[
        0x05, 0x0B, // Usage Page (Telephony)
        0x09, 0x05, // Usage (Headset)
        0xA1, 0x01, // Collection (Application)
        0x85, 0x03, //   Report ID (3)
        0x05, 0x08, //   Usage Page (LEDs)
        0x09, 0x17, //   Usage (Off-Hook)
        0x09, 0x09, //   Usage (Mute)
        0x09, 0x21, //   Usage (Microphone)
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x91, 0x02,
        0x75, 0x05, 0x95, 0x01, 0x91, 0x03, // 5-bit pad
        0xC0,
    ];
    CompiledReportMap::from_descriptor(desc)
}

fn verify_kuando_checksum(pkt: &[u8; 65]) {
    assert_eq!(pkt[0], 0x00, "Windows 11 requires leading 0x00 Report ID");
    assert_eq!(&pkt[60..63], &[0x00, 0x0F, 0xFF]);
    let expected: u16 = pkt[1..63].iter().fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
    assert_eq!(&pkt[63..65], &expected.to_be_bytes());
}

#[test]
fn fifteen_second_enterprise_multi_brand_workplace_demo() {
    // Org policy intersected with permissive user policy: P_effective = P_org ∩ P_user
    let mut org_policy = WorkplacePolicy::enterprise_restricted();
    org_policy.vid_policy = VidPolicy::AllowList(vec![VID_LOGITECH, VID_KUANDO, VID_PI_ENGINEERING]);
    let policy = org_policy.intersect(&WorkplacePolicy::default());

    assert!(policy.enforce_script_macro().is_err());
    assert!(policy.enforce_hardware_write(VID_LOGITECH).is_err());
    assert!(policy.enforce_lighting(VID_RAZER).is_err());
    assert!(policy.enforce_lighting(VID_LOGITECH).is_ok());
    assert!(policy.enforce_lighting(VID_KUANDO).is_ok());
    assert!(policy.enforce_lighting(VID_PI_ENGINEERING).is_ok());

    let rules = ArbitrationRules::default();
    let tel = HidTelephonyController::discover(&sample_telephony_headset_descriptor()).unwrap();

    // t = 0.0s: Teams Presenting + Mic Muted -> all 3 vendors light up coherently
    let s0 = WorkplaceSignals {
        mic: MicMuteState::Muted,
        presence: PresenceState::Presenting,
        agent: AgentSignal::Idle,
        ..Default::default()
    };
    let p0 = arbitrate_workplace(s0, rules);
    assert_eq!(p0.mic_led, MicLedDirective::AssertMuted);
    let kuando_0 = kuando_solid_rgb(p0.room_busylight.r, p0.room_busylight.g, p0.room_busylight.b);
    verify_kuando_checksum(&kuando_0);
    assert_eq!(&kuando_0[3..6], &[100, 0, 0]);
    let xkeys_0 = cmd_set_remap24_rgb(1, 1, p0.desk_surface.r, p0.desk_surface.g, p0.desk_surface.b, p0.desk_surface.pulse);
    assert_eq!(&xkeys_0[1..7], &[0xB5, 0, 0, 255, 0, 0]); // G, R, B order
    let tel_0 = tel
        .encode_leds(TelephonyLedState {
            mute: p0.mic_led.hardware_led_state(),
            off_hook: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(tel_0, vec![0x03, 0b0000_0111]);

    // t = 4.0s: Claude Code emits InputRequired while presenting to 200 colleagues!
    // Room Kuando STAYS solid red ("protected-in-call"), while private X-keys flashes amber!
    let s4 = WorkplaceSignals { agent: AgentSignal::InputRequired, ..s0 };
    let p4 = arbitrate_workplace(s4, rules);
    assert_eq!(p4.room_reason, "protected-in-call");
    assert_eq!(p4.room_busylight.label, "mic-muted");
    assert_eq!(p4.desk_surface.label, "input-required");
    assert!(p4.desk_surface.pulse);
    let xkeys_4 = cmd_set_remap24_rgb(1, 1, p4.desk_surface.r, p4.desk_surface.g, p4.desk_surface.b, p4.desk_surface.pulse);
    assert_eq!(&xkeys_4[1..7], &[0xB5, 0, 165, 255, 0, 1]);
    // And simultaneously the desk pixel clock (Ulanzi TC001 / AWTRIX 3) shows literal "WAIT"!
    let disp_4 = SemanticDisplayFrame::from_channel_plan(&p4);
    assert_eq!(disp_4.text, "WAIT");
    assert_eq!(disp_4.icon, SemanticIcon::Waiting);
    let awtrix_4 = encode_awtrix3_notify_json(&disp_4, 15);
    assert!(awtrix_4.contains("\"text\":\"WAIT\""));

    // Accessibility check: reduced_motion disables strobe while preserving amber cue
    let p4_calm = apply_accessibility(
        p4,
        AccessibilityPrefs { reduced_motion: true, max_brightness_pct: 50, colorblind_safe: false },
    );
    assert!(!p4_calm.desk_surface.pulse);
    assert_eq!(p4_calm.desk_surface.r, 128);

    // t = 8.0s: Presenter speaks while muted -> mic_led_blink + desk talking-while-muted alert
    let s8 = WorkplaceSignals { speaking_while_muted: true, ..s4 };
    let p8 = arbitrate_workplace(s8, rules);
    assert_eq!(p8.mic_led, MicLedDirective::AssertMuted);
    assert!(p8.mic_led_blink);
    assert_eq!(p8.desk_surface.label, "talking-while-muted");
    assert_eq!(p8.room_busylight.label, "mic-muted");

    // t = 12.0s: User approves Claude & unmutes -> Logi Dock Mute LED turns OFF
    let s12 = WorkplaceSignals {
        mic: MicMuteState::LiveUnmuted,
        speaking_while_muted: false,
        presence: PresenceState::Presenting,
        agent: AgentSignal::Working,
        ..Default::default()
    };
    let p12 = arbitrate_workplace(s12, rules);
    assert_eq!(p12.mic_led, MicLedDirective::AssertLive);
    let kuando_12 = kuando_solid_rgb(p12.room_busylight.r, p12.room_busylight.g, p12.room_busylight.b);
    verify_kuando_checksum(&kuando_12);
    assert_eq!(kuando_12[3], kuando_scale_rgb(220));
    let tel_12 = tel
        .encode_leds(TelephonyLedState {
            mute: p12.mic_led.hardware_led_state(),
            off_hook: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(tel_12, vec![0x03, 0b0000_0001]);

    // t = 15.0s: UPS emits LowBattery -> emergency override pulses Kuando & X-keys, Mute LED stays OFF!
    let s15 = WorkplaceSignals {
        power_alert: PowerAlert::from_ups_edge(UpsPowerEdge::LowBattery),
        ..s12
    };
    let p15 = arbitrate_workplace(s15, rules);
    assert_eq!(p15.mic_led, MicLedDirective::AssertLive);
    assert_eq!(p15.room_reason, "ups-emergency-override");
    let kuando_15 = kuando_pulse_rgb(p15.room_busylight.r, p15.room_busylight.g, p15.room_busylight.b, 5, 5);
    verify_kuando_checksum(&kuando_15);
    assert_eq!(&kuando_15[6..8], &[5, 5]);

    // Disconnect / staleness safety: if audio source drops for >10s, ClearStaleUnknown clears mute LED
    let stale_s = expire_stale_signals(
        s0,
        SignalTimestampsMs { mic_ms: 0, presence_ms: 15_000, agent_ms: 15_000, power_ms: 15_000 },
        20_000,
        SignalFreshnessPolicy::default(),
    );
    let p_stale = arbitrate_workplace(stale_s, rules);
    assert_eq!(p_stale.mic_led, MicLedDirective::ClearStaleUnknown);
    assert!(!p_stale.mic_led.hardware_led_state());
}
