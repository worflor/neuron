// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Helium Customs-Officer Verification & Real Allocation/Latency Audit Suite.
//!
//! Verifies every mathematical and state-machine invariant from the hardware-to-protocol
//! optimization pass AND measures real post-warmup heap allocations (asserting literal `0`
//! allocations on every hot path) plus real p50/p95/p99 nanosecond latencies.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::UdpSocket;
use std::time::Instant;

use neuron::artnet::ArtNetBackend;
use neuron::dualsense::dualsense_bt_crc32;
use neuron::action::Action;
use neuron::engine::{Engine, Rule, Trigger};
use neuron::facet::{SwitchTuning, ZoneGeometry};
use neuron::hall_effect::{
    decode_wooting_analog_v2_into, AnalogSwitchTracker,
};
use neuron::midi::launchpad_x_matrix_sysex_array;
use neuron::razer_universal::{hyperpolling_code_to_hz, hyperpolling_hz_to_code_floor};
use neuron::transport::hid_schema::{
    decode_unit_exponent, CompiledReportMap, HidEvent, HidStateTracker,
};
use neuron::universal_bridge::UniversalInputEvent;
use neuron::universal_runtime::{DeskLightingSink, UniversalRuntime};
use neuron::wled::{WledBackend, WledProtocol};
use neuron::zone_resample::{resample_canvas_to_zone, ResamplePlan};

struct CountingAlloc;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn record_thread_alloc() {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        let _ = THREAD_ALLOCS.try_with(|c| c.set(c.get().saturating_add(1)));
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

struct MeasureGuard;
impl Drop for MeasureGuard {
    fn drop(&mut self) {
        let _ = MEASURING.try_with(|f| f.set(false));
    }
}

/// Measure exact heap allocations performed on the current thread inside `f`.
/// Thread-local gating keeps this accurate even under Cargo's default parallel test runner.
fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let _ = THREAD_ALLOCS.try_with(|c| c.set(0));
    let _ = MEASURING.try_with(|f| f.set(true));
    let guard = MeasureGuard;
    let r = f();
    drop(guard);
    let n = THREAD_ALLOCS.try_with(Cell::get).unwrap_or(0);
    (r, n)
}

// ============================================================================
// 1. Helium Customs Officer — Word-Level Bitfield Adjacency & Truncation Proofs
// ============================================================================

#[test]
fn customs_word_bitfields_preserve_adjacent_bits_and_reject_truncated_buffers() {
    // Build a descriptor with unaligned fields of widths 1, 3, 7, 12, 17, and 32 bits.
    let desc: &[u8] = &[
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x04, // Usage (Joystick)
        0xA1, 0x01, // Collection (Application)
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x09, 0x30, 0x91, 0x02, // 1b @0
        0x25, 0x07, 0x75, 0x03, 0x95, 0x01, 0x09, 0x31, 0x91, 0x02, // 3b @1
        0x25, 0x7F, 0x75, 0x07, 0x95, 0x01, 0x09, 0x32, 0x91, 0x02, // 7b @4
        0x26, 0xFF, 0x0F, 0x75, 0x0C, 0x95, 0x01, 0x09, 0x33, 0x91, 0x02, // 12b @11
        0x27, 0xFF, 0xFF, 0x01, 0x00, 0x75, 0x11, 0x95, 0x01, 0x09, 0x34, 0x91, 0x02, // 17b @23
        0x27, 0xFF, 0xFF, 0xFF, 0xFF, 0x75, 0x20, 0x95, 0x01, 0x09, 0x35, 0x91, 0x02, // 32b @40 (total 72 bits = 9 bytes)
        0xC0,
    ];
    let map = CompiledReportMap::from_descriptor(desc);
    let fields = map.output_fields_for(0);
    assert_eq!(fields.len(), 6);

    // Adjacent-bit preservation on both 0xFF and 0xAA canaries:
    // writing field `i` must NEVER disturb any other field's bits.
    for canary in [0x00u8, 0xFFu8, 0xAAu8, 0x55u8] {
        let mut buf = [canary; 9];
        let before: Vec<u32> = fields.iter().map(|f| f.extract_u32(&buf).unwrap()).collect();
        for (idx, f) in fields.iter().enumerate() {
            let max_v = u32::MAX >> (32 - u32::from(f.bit_size));
            let val = 0x1234_5678 & max_v;
            assert!(f.write_u32(&mut buf, val));
            assert_eq!(f.extract_u32(&buf), Some(val));
            // Every OTHER field must still equal its canary value (or previously written value).
            for (other_idx, other_f) in fields.iter().enumerate() {
                if other_idx > idx {
                    assert_eq!(
                        other_f.extract_u32(&buf),
                        Some(before[other_idx]),
                        "field {idx} clobbered adjacent field {other_idx} on canary {canary:#04x}"
                    );
                }
            }
        }
    }

    // Truncated buffer proof: every length strictly smaller than end_byte must return None/false.
    let f32 = &fields[5]; // bit_offset=40, bit_size=32 -> requires 9 bytes
    for trunc_len in 0..9usize {
        let mut short = vec![0xFFu8; trunc_len];
        assert_eq!(f32.extract_u32(&short), None);
        assert!(!f32.write_u32(&mut short, 0xDEAD_BEEF));
    }

    // 4-bit signed unit exponent exhaustive proof (0..=15).
    let expected_exp = [0i8, 1, 2, 3, 4, 5, 6, 7, -8, -7, -6, -5, -4, -3, -2, -1];
    for raw in 0..16u32 {
        assert_eq!(decode_unit_exponent(raw), expected_exp[raw as usize]);
    }
}

// ============================================================================
// 2. Helium Customs Officer — Dense HidStateTracker Edge Cases
// ============================================================================

#[test]
fn customs_dense_hid_state_tracker_identity_mixed_ids_rollover_and_reset() {
    // Two report IDs:
    // Report ID 1: two DISTINCT 1-bit fields sharing the SAME (page=0x09, usage=0x01) at bit 0 & bit 1
    // Report ID 2: 6KRO keyboard array
    let desc: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01,
        0x85, 0x01, // Report ID 1
        0x05, 0x09, 0x09, 0x01, 0x09, 0x01, // duplicate usage (0x09, 0x01) at two bit offsets
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02, // 2 var bits
        0x75, 0x06, 0x95, 0x01, 0x81, 0x03, // 6 bits const padding
        0x85, 0x02, // Report ID 2 (6KRO keyboard)
        0x05, 0x07, 0x19, 0x00, 0x29, 0x65,
        0x15, 0x00, 0x25, 0x65, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00,
        0xC0,
    ];
    let map = CompiledReportMap::from_descriptor(desc);
    let mut tracker = HidStateTracker::new();

    // Press bit 0 only, then press bit 1 while bit 0 stays held -> both emit independent press events.
    let e1 = tracker.process_report(&map, &[0x01, 0b0000_0001]);
    assert_eq!(e1, vec![HidEvent::Button { page: 0x09, usage: 1, pressed: true }]);
    let e2 = tracker.process_report(&map, &[0x01, 0b0000_0011]);
    assert_eq!(e2, vec![HidEvent::Button { page: 0x09, usage: 1, pressed: true }]);

    // Keyboard press 'A' (0x04), then ErrorRollOver (0x01) must NOT release 'A'!
    let k1 = tracker.process_report(&map, &[0x02, 0x04, 0, 0, 0, 0, 0]);
    assert_eq!(k1, vec![HidEvent::Button { page: 0x07, usage: 0x04, pressed: true }]);
    let k_ro = tracker.process_report(&map, &[0x02, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01]);
    assert!(k_ro.is_empty(), "ErrorRollOver must invalidate frame without releasing held keys");
    // Release 'A' cleanly afterward.
    let k_rel = tracker.process_report(&map, &[0x02, 0, 0, 0, 0, 0, 0]);
    assert_eq!(k_rel, vec![HidEvent::Button { page: 0x07, usage: 0x04, pressed: false }]);

    // Disconnect / reset clears state so idle report emits zero spurious releases.
    let _ = tracker.process_report(&map, &[0x02, 0x05, 0, 0, 0, 0, 0]);
    tracker.reset();
    let after_reset = tracker.process_report(&map, &[0x02, 0, 0, 0, 0, 0, 0]);
    assert!(after_reset.is_empty());
}

// ============================================================================
// 3. Helium Customs Officer — Exhaustive Razer HyperPolling Integer Proofs
// ============================================================================

#[test]
fn customs_hyperpolling_algebra_matches_reference_exhaustively() {
    for hz in 0..=65_535u32 {
        let ref_code = if hz >= 8000 {
            0x01
        } else if hz >= 4000 {
            0x02
        } else if hz >= 2000 {
            0x04
        } else if hz >= 1000 {
            0x08
        } else if hz >= 500 {
            0x10
        } else if hz >= 250 {
            0x20
        } else {
            0x40
        };
        assert_eq!(hyperpolling_hz_to_code_floor(hz), ref_code, "mismatch at hz={hz}");
    }
    for code in 0..=255u8 {
        let ref_hz = match code {
            0x01 => Some(8000),
            0x02 => Some(4000),
            0x04 => Some(2000),
            0x08 => Some(1000),
            0x10 => Some(500),
            0x20 => Some(250),
            0x40 => Some(125),
            _ => None,
        };
        assert_eq!(hyperpolling_code_to_hz(code), ref_hz, "mismatch at code={code:#04x}");
    }
}

// ============================================================================
// 4. Helium Customs Officer — Q8 ResamplePlan Invalidation & Edge Cases
// ============================================================================

#[test]
fn customs_resample_plan_invalidates_on_resize_and_geometry_change() {
    let wled_rx = UdpSocket::bind("127.0.0.1:0").expect("bind");
    wled_rx.set_nonblocking(true).expect("nonblocking");
    let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
    let mut rt = UniversalRuntime::new(Engine::from_rules(Vec::new()));
    rt.add_sink(DeskLightingSink::Wled {
        backend: Box::new(WledBackend::new(
            "Strip",
            wled_rx.local_addr().expect("addr"),
            ZoneGeometry::Linear { count: 4 },
            WledProtocol::Drgb { timeout_secs: 2 },
        )),
        socket: tx_sock,
    });

    // Frame 1: 1x1 solid red -> 4 red pixels (2 + 12 = 14 bytes DRGB)
    let r1 = rt.paint_canvas(&[[255, 0, 0]], 1, 1);
    assert_eq!(r1.succeeded, 1);
    let mut pkt = [0u8; 64];
    let n1 = wled_rx.recv(&mut pkt).expect("recv 1");
    assert_eq!(n1, 2 + 4 * 3);
    assert_eq!(&pkt[2..5], &[255, 0, 0]);

    // Frame 2: Resize canvas to 2x2 (left red, right blue) -> must invalidate cached plan!
    let canvas_2x2 = [[255, 0, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]];
    let r2 = rt.paint_canvas(&canvas_2x2, 2, 2);
    assert_eq!(r2.succeeded, 1);
    let n2 = wled_rx.recv(&mut pkt).expect("recv 2");
    assert_eq!(n2, 2 + 4 * 3);
    assert_eq!(&pkt[2..5], &[255, 0, 0]);
    assert_eq!(&pkt[11..14], &[0, 0, 255]);

    // Frame 3: Mutate sink geometry from 4 -> 6 LEDs -> must invalidate cached plan!
    if let DeskLightingSink::Wled { backend, .. } = &mut rt.sinks[0] {
        backend.geometry = ZoneGeometry::Linear { count: 6 };
    }
    let r3 = rt.paint_canvas(&canvas_2x2, 2, 2);
    assert_eq!(r3.succeeded, 1);
    let n3 = wled_rx.recv(&mut pkt).expect("recv 3");
    assert_eq!(n3, 2 + 6 * 3);
}

// ============================================================================
// 5. Helium Customs Officer — Visitor Dispatch Priority & GameLight Guard
// ============================================================================

#[test]
fn customs_visitor_dispatch_preserves_priority_and_gamelight_guard() {
    let trig = Trigger::Input { page: 0xFF81, usage: 0x04, pid: None };
    let base_rule = Rule {
        trigger: trig.clone(),
        action: Action::Noop,
        layer: None,
        pass_through: false,
    };
    let held_rule = Rule {
        trigger: trig.clone(),
        action: Action::Noop,
        layer: Some("shift".into()),
        pass_through: false,
    };
    let mut engine = Engine::from_rules(vec![base_rule, held_rule]);
    engine.hold("shift");

    let expected: Vec<Option<String>> = engine.resolve(&trig).iter().map(|r| r.layer.clone()).collect();
    assert_eq!(expected, vec![Some("shift".to_string()), None]);
    assert_eq!(engine.resolve_top(&trig).and_then(|r| r.layer.as_deref()), Some("shift"));

    let rt = UniversalRuntime::new(engine);
    let ev = UniversalInputEvent::HidUsage { page: 0xFF81, usage: 0x04 };
    let mut visited = Vec::new();
    rt.dispatch_input(&ev, None, |_t, r| visited.push(r.layer.clone()));
    assert_eq!(visited, expected);
}

// ============================================================================
// 6. Real Zero-Alloc Proof + Release-Mode p50/p95/p99 Nanosecond Benchmarks
// ============================================================================

fn percentiles_ns(samples: &mut [u64]) -> (u64, u64, u64) {
    samples.sort_unstable();
    let n = samples.len();
    (samples[n / 2], samples[(n * 95) / 100], samples[(n * 99) / 100])
}

#[test]
fn verify_zero_alloc_hotpaths_and_measure_latency() {
    // --- A. HidStateTracker::process_report_into (Mouse + 6KRO Keyboard) ---
    let kbd_desc: &[u8] = &[
        0x05, 0x07, 0x19, 0x00, 0x29, 0x65,
        0x15, 0x00, 0x25, 0x65, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00,
    ];
    let kbd_map = CompiledReportMap::from_descriptor(kbd_desc);
    let mut hid_tracker = HidStateTracker::new();
    let mut hid_events = Vec::with_capacity(16);
    // Warmup
    hid_tracker.process_report_into(&kbd_map, &[0x04, 0x05, 0x06, 0, 0, 0], &mut hid_events);
    hid_events.clear();
    hid_tracker.process_report_into(&kbd_map, &[0, 0, 0, 0, 0, 0], &mut hid_events);
    hid_events.clear();

    let (_, hid_allocs) = count_allocs(|| {
        for i in 0..1000u32 {
            hid_events.clear();
            let rep = if i & 1 == 0 { [0x04, 0x05, 0, 0, 0, 0] } else { [0x04, 0x06, 0, 0, 0, 0] };
            hid_tracker.process_report_into(&kbd_map, &rep, &mut hid_events);
        }
    });
    assert_eq!(hid_allocs, 0, "HidStateTracker::process_report_into must do 0 allocs after warmup");

    // --- B. Wooting V2 Analog Decode + AnalogSwitchTracker (16-key chord!) ---
    let mut v2_report = [0u8; 64];
    for k in 0..16usize {
        v2_report[k * 4] = k as u8;
        v2_report[k * 4 + 1] = 0x04 + k as u8;
        v2_report[k * 4 + 2] = 0xC1; // actuated + lo=3
        v2_report[k * 4 + 3] = 0x80; // ~50% travel
    }
    let mut samples = Vec::with_capacity(32);
    let mut analog_events = Vec::with_capacity(32);
    let mut analog_tracker = AnalogSwitchTracker::new(SwitchTuning {
        actuation_um: Some(1200),
        rapid_trigger_press_um: Some(300),
        rapid_trigger_release_um: Some(300),
        socd: None,
    });
    // Warmup
    decode_wooting_analog_v2_into(&v2_report, &mut samples);
    analog_tracker.update_into(&samples, &mut analog_events);
    analog_events.clear();

    let (_, analog_allocs) = count_allocs(|| {
        for i in 0..1000u32 {
            v2_report[3] = if i & 1 == 0 { 0xC0 } else { 0x40 };
            decode_wooting_analog_v2_into(&v2_report, &mut samples);
            analog_events.clear();
            analog_tracker.update_into(&samples, &mut analog_events);
        }
    });
    assert_eq!(analog_allocs, 0, "Wooting V2 decode + 16-key AnalogSwitchTracker must do 0 allocs");

    // --- C. End-to-End UniversalRuntime::dispatch_input ---
    let trig = Trigger::Input { page: 0xFF81, usage: 0x04, pid: None };
    let engine = Engine::from_rules(vec![Rule {
        trigger: trig,
        action: Action::Noop,
        layer: None,
        pass_through: false,
    }]);
    let rt = UniversalRuntime::new(engine);
    let ev = UniversalInputEvent::HidUsage { page: 0xFF81, usage: 0x04 };
    let mut hits = 0usize;
    rt.dispatch_input(&ev, None, |_, _| hits += 1);
    assert_eq!(hits, 1);

    let (_, dispatch_allocs) = count_allocs(|| {
        for _ in 0..1000 {
            rt.dispatch_input(&ev, None, |_, _| hits += 1);
        }
    });
    assert_eq!(dispatch_allocs, 0, "UniversalRuntime::dispatch_input must do 0 allocs");

    // --- D. ResamplePlan Q8 + Launchpad X [u8; 328] + DualSense CRC32 LUT ---
    let canvas: Vec<[u8; 3]> = (0..128).map(|i| [(i * 2) as u8, 128, (255 - i) as u8]).collect();
    let plan = ResamplePlan::compile(8, 16, &ZoneGeometry::Matrix { rows: 8, cols: 8 });
    let mut resampled = Vec::with_capacity(64);
    plan.apply(&canvas, &mut resampled);
    let bt_prefix = [0x31u8; 74];
    let mut crc_acc = 0u32;

    let (_, light_allocs) = count_allocs(|| {
        for _ in 0..1000 {
            plan.apply(&canvas, &mut resampled);
            let mut grid = [[0u8; 3]; 64];
            grid.copy_from_slice(&resampled[..64]);
            let sysex = launchpad_x_matrix_sysex_array(&grid);
            crc_acc ^= u32::from(sysex[327]) ^ dualsense_bt_crc32(&bt_prefix);
        }
    });
    assert_eq!(light_allocs, 0, "Q8 ResamplePlan + LaunchpadX [u8; 328] + DualSense CRC32 must do 0 allocs");
    assert_ne!(crc_acc, 0xFFFF_FFFF);

    // --- E. WLED & Art-Net 4 UDP send_frame (0 allocs) ---
    let rx = UdpSocket::bind("127.0.0.1:0").expect("bind");
    rx.set_nonblocking(true).expect("nb");
    let tx = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let wled = WledBackend::new("s", rx.local_addr().expect("a"), ZoneGeometry::Linear { count: 64 }, WledProtocol::Ddp);
    let artnet = ArtNetBackend::try_new("a", rx.local_addr().expect("a"), 1, ZoneGeometry::Linear { count: 64 }).expect("an");
    // Warm up one-time lazy TLS/policy initialization before asserting steady-state 0-alloc sends.
    let _ = wled.send_frame(&tx, &resampled);
    let _ = artnet.send_frame(&tx, &resampled);
    let (_, net_allocs) = count_allocs(|| {
        let _ = wled.send_frame(&tx, &resampled);
        let _ = artnet.send_frame(&tx, &resampled);
    });
    assert_eq!(net_allocs, 0, "WLED + Art-Net send_frame must do 0 heap allocs");

    // --- F. Real Latency Telemetry (p50 / p95 / p99 in ns) ---
    const ITERS: usize = 2000;
    let mut times = vec![0u64; ITERS];

    for t in &mut times {
        let t0 = Instant::now();
        decode_wooting_analog_v2_into(&v2_report, &mut samples);
        analog_events.clear();
        analog_tracker.update_into(&samples, &mut analog_events);
        rt.dispatch_input(&ev, None, |_, _| {});
        *t = t0.elapsed().as_nanos() as u64;
    }
    let (a50, a95, a99) = percentiles_ns(&mut times);

    for t in &mut times {
        let t0 = Instant::now();
        plan.apply(&canvas, &mut resampled);
        *t = t0.elapsed().as_nanos() as u64;
    }
    let (q50, q95, q99) = percentiles_ns(&mut times);

    let mut f64_out = Vec::with_capacity(64);
    for t in &mut times {
        let t0 = Instant::now();
        f64_out = resample_canvas_to_zone(&canvas, 8, 16, &ZoneGeometry::Matrix { rows: 8, cols: 8 });
        *t = t0.elapsed().as_nanos() as u64;
    }
    let (f50, f95, f99) = percentiles_ns(&mut times);
    assert_eq!(f64_out.len(), 64);

    eprintln!(
        "\n[HOTPATH LATENCY] 16-key Wooting V2 -> RT -> Engine::dispatch_input: p50={a50}ns p95={a95}ns p99={a99}ns (0 allocs)\n\
         [HOTPATH LATENCY] Q8 ResamplePlan (8x16 -> 8x8):                     p50={q50}ns p95={q95}ns p99={q99}ns (0 allocs)\n\
         [HOTPATH LATENCY] f64 reference resample (8x16 -> 8x8):              p50={f50}ns p95={f95}ns p99={f99}ns"
    );
}

// ============================================================================
// 7. Memory Layout Budgets & Extended Zero-Alloc / Math Invariant Proofs
// ============================================================================

struct ZeroAllocMockTransport {
    aquacomputer_report: [u8; 64],
}

impl ZeroAllocMockTransport {
    fn new() -> Self {
        let mut r = [0u8; 64];
        r[0] = 0x01; // Report ID 1
        // Quadro probe 0..3 at 0x34..0x3C: 25.00 C, 0x7FFF (disconnected), 31.25 C, 28.50 C
        r[0x34..0x36].copy_from_slice(&2500i16.to_be_bytes());
        r[0x36..0x38].copy_from_slice(&0x7FFFi16.to_be_bytes());
        r[0x38..0x3A].copy_from_slice(&3125i16.to_be_bytes());
        r[0x3A..0x3C].copy_from_slice(&2850i16.to_be_bytes());
        Self {
            aquacomputer_report: r,
        }
    }
}

impl neuron::transport::Transport for ZeroAllocMockTransport {
    fn set_feature(&self, _data: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    fn get_feature(&self, _buf: &mut [u8]) -> anyhow::Result<usize> {
        Ok(0)
    }
    fn write_output(&self, _data: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }
    fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> anyhow::Result<usize> {
        let n = self.aquacomputer_report.len().min(buf.len());
        buf[..n].copy_from_slice(&self.aquacomputer_report[..n]);
        Ok(n)
    }
}

#[test]
fn memory_layout_budgets_and_universal_spine_zero_alloc_proofs() {
    use std::mem::size_of;
    use neuron::ambient_workplace::{AccessibilityPrefs, WorkplacePolicy};
    use neuron::budget_peripherals::BragiBackend;
    use neuron::desk_hardware::{
        crc16_usb, CoolingHubBackend, CoolingHubFamily, DeskAudioBackend, DeskAudioFamily,
        VID_AQUACOMPUTER, VID_HP_HYPERX,
    };
    use neuron::oem_rgb::{
        encode_rk_per_key_rgb_packets, OemKeyboardRgbBackend, OemRgbFamily,
    };
    use neuron::open_desk::{AccessibilityLightingGuard, FlashRateLimiter};
    use neuron::router::{CandidateEndpoint, DescriptorProbeHint};
    use neuron::zone_resample::BilinearTapQ8;

    // 1. Compiler-verified struct & enum memory footprint budgets (LP64).
    #[cfg(target_pointer_width = "64")]
    {
        let sz_map = size_of::<CompiledReportMap>();
        let sz_tracker = size_of::<HidStateTracker>();
        let sz_tap = size_of::<BilinearTapQ8>();
        let sz_limiter = size_of::<FlashRateLimiter>();
        let sz_event = size_of::<UniversalInputEvent>();
        let sz_sink = size_of::<DeskLightingSink>();
        let sz_cand = size_of::<CandidateEndpoint>();
        let sz_hint = size_of::<DescriptorProbeHint>();
        let sz_oem = size_of::<OemKeyboardRgbBackend>();
        let sz_audio = size_of::<DeskAudioBackend>();
        let sz_cool = size_of::<CoolingHubBackend>();

        eprintln!(
            "\n[MEMORY LAYOUTS (LP64)]\n             CompiledReportMap={sz_map}B  HidStateTracker={sz_tracker}B  BilinearTapQ8={sz_tap}B\n             FlashRateLimiter={sz_limiter}B  UniversalInputEvent={sz_event}B  DeskLightingSink={sz_sink}B\n             CandidateEndpoint={sz_cand}B  DescriptorProbeHint={sz_hint}B\n             OemKeyboardRgbBackend={sz_oem}B  DeskAudioBackend={sz_audio}B  CoolingHubBackend={sz_cool}B"
        );

        assert!(sz_map <= 80, "CompiledReportMap regressed: {sz_map}B > 80B");
        assert!(sz_tracker <= 280, "HidStateTracker regressed: {sz_tracker}B > 280B");
        assert!(sz_tap <= 20, "BilinearTapQ8 regressed: {sz_tap}B > 20B");
        assert!(sz_limiter <= 32, "FlashRateLimiter regressed: {sz_limiter}B > 32B");
        assert!(sz_event <= 24, "UniversalInputEvent regressed: {sz_event}B > 24B");
        assert!(sz_sink <= 72, "DeskLightingSink regressed: {sz_sink}B > 72B");
        // Includes +8B for Option<Arc<research::Metadata>> (`hid_meta`) carried on Windows.
        assert!(sz_cand <= 168, "CandidateEndpoint regressed: {sz_cand}B > 168B");
        assert_eq!(sz_hint, 1, "DescriptorProbeHint must stay 1B");
        assert!(sz_oem <= 48, "OemKeyboardRgbBackend regressed: {sz_oem}B > 48B");
        assert!(sz_audio <= 48, "DeskAudioBackend regressed: {sz_audio}B > 48B");
        assert!(sz_cool <= 48, "CoolingHubBackend regressed: {sz_cool}B > 48B");
    }

    // 2. Exhaustive Q8 BilinearTapQ8 weight conservation proof (all 65,536 (tx, ty) pairs).
    for tx in 0..=255u8 {
        for ty in 0..=255u8 {
            let tap = BilinearTapQ8 {
                idx: [0, 1, 2, 3],
                tx,
                ty,
            };
            let [w00, w10, w01, w11] = tap.weights();
            assert_eq!(w00 + w10 + w01 + w11, 65_536);
        }
    }

    // 3. CRC-16/USB LUT exact equivalence against bit-by-bit reference + standard check vector.
    assert_eq!(crc16_usb(b"123456789"), 0xB4C8);
    let mut all_bytes = [0u8; 256];
    for (i, b) in all_bytes.iter_mut().enumerate() {
        *b = i as u8;
    }
    let ref_crc = {
        let mut crc = 0xFFFFu16;
        for &b in &all_bytes {
            crc ^= u16::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xA001;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    };
    assert_eq!(crc16_usb(&all_bytes), ref_crc);

    // 4. Royal Kludge encoder empty & overflow boundary proof.
    assert!(encode_rk_per_key_rgb_packets(&[]).is_empty());
    let huge = vec![[1u8, 2, 3]; 5200];
    let rk_pkts = encode_rk_per_key_rgb_packets(&huge);
    assert_eq!(rk_pkts.len(), 255);
    assert_eq!(rk_pkts[0][1], 255);
    assert_eq!(rk_pkts[254][2], 255);

    // 5. Zero-allocation hot-path proofs across all new universal-spine encoders & telemetry polls.
    let policy = WorkplacePolicy::default();
    let pixels_108: [[u8; 3]; 108] = [[0x44, 0x88, 0xCC]; 108];

    // 5a. All 7 OEM Keyboard RGB families -> 0 allocs/frame
    for family in [
        OemRgbFamily::AlienFxElc,
        OemRgbFamily::LenovoLegion4Zone,
        OemRgbFamily::LenovoLegion7,
        OemRgbFamily::EvisionPerKey,
        OemRgbFamily::HyperXAlloy,
        OemRgbFamily::AsusAura,
        OemRgbFamily::RoyalKludge,
    ] {
        let backend = OemKeyboardRgbBackend::new(
            None,
            0x048D,
            family,
            Box::new(ZeroAllocMockTransport::new()),
        );
        let (res, allocs) = count_allocs(|| backend.push_rgb_frame_with_policy(&pixels_108, &policy));
        assert!(res.is_ok(), "OEM RGB family {family:?} push failed: {res:?}");
        assert_eq!(allocs, 0, "OEM RGB family {family:?} must do 0 heap allocs per frame");
    }

    // 5b. Corsair Bragi multi-packet RGB -> 0 allocs/frame
    let bragi = BragiBackend::new(None, 0x08, 0x00, Box::new(ZeroAllocMockTransport::new()));
    let (res, bragi_allocs) = count_allocs(|| bragi.push_rgb_frame_with_policy(&pixels_108, &policy));
    assert!(res.is_ok());
    assert_eq!(bragi_allocs, 0, "BragiBackend::push_rgb_frame_with_policy must do 0 heap allocs");

    // 5c. HyperX QuadCast 2 S RGB -> 0 allocs/frame
    let qc2s = DeskAudioBackend::new(
        None,
        VID_HP_HYPERX,
        DeskAudioFamily::HyperXQuadCast2S,
        Box::new(ZeroAllocMockTransport::new()),
    );
    let (res, qc_allocs) = count_allocs(|| qc2s.push_rgb_frame_with_policy(&pixels_108, &policy));
    assert!(res.is_ok());
    assert_eq!(qc_allocs, 0, "DeskAudioBackend::push_rgb_frame_with_policy must do 0 heap allocs");

    // 5d. Aquacomputer Quadro zero-alloc stack temperature poll -> 0 allocs/poll
    let quadro = CoolingHubBackend::new(
        None,
        VID_AQUACOMPUTER,
        CoolingHubFamily::AquacomputerQuadro,
        Box::new(ZeroAllocMockTransport::new()),
    );
    let mut temps = [None; 4];
    let (count_res, cool_allocs) = count_allocs(|| quadro.read_temps_c_into(&mut temps));
    assert_eq!(count_res.expect("poll"), 4);
    assert_eq!(temps[0], Some(25.0));
    assert_eq!(temps[1], None);
    assert_eq!(temps[2], Some(31.25));
    assert_eq!(temps[3], Some(28.5));
    assert_eq!(cool_allocs, 0, "CoolingHubBackend::read_temps_c_into must do 0 heap allocs");

    // 5e. Single-pass fused AccessibilityLightingGuard::filter_frame -> 0 allocs/frame
    let mut guard = AccessibilityLightingGuard::default();
    let prefs = AccessibilityPrefs {
        reduced_motion: true,
        max_brightness_pct: 80,
        colorblind_safe: false,
    };
    let mut buf108 = pixels_108;
    let (_, guard_allocs) = count_allocs(|| {
        guard.filter_frame(&mut buf108, prefs, 1_000);
        guard.filter_frame(&mut buf108, prefs, 1_016);
    });
    assert_eq!(guard_allocs, 0, "AccessibilityLightingGuard::filter_frame must do 0 heap allocs");
}
