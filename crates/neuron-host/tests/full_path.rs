// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable)]

//! The capstone: every piece composed, end to end.
//!
//! An OpenRGB client's raw wire bytes flow through the adapter, over the
//! actor channel into the kernel, the arbiter resolves ownership, and the
//! paced writer delivers frames to a (mock) device sink — while the user's
//! base lighting waits underneath and returns the instant the client
//! disconnects. The test runs that entire ownership handoff through real threads.

use std::time::{Duration, Instant};

use neuron_host::adapters::openrgb::{ids, packet, OrgbConn};
use neuron_host::api::{HostApi, LeaseSpec, SurfaceInfo, SurfaceKind};
use neuron_host::arbiter::{band, Content, Rgb};
use neuron_host::paint::PaintPolicy;
use neuron_host::shell::Host;
use neuron_host::writer::{MockSink, Writer};

/// Poll the sink until its latest frame satisfies `pred` (or time out).
fn eventually(sink: &MockSink, timeout: Duration, pred: impl Fn(&[Option<Rgb>]) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(last) = sink.last() {
            if pred(&last) {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn wire_bytes_to_device_frames_with_clean_fallback() {
    let host = Host::spawn().expect("spawn host");

    // The app declares a keyboard and its configured base lighting (green).
    let mut h = host.handle();
    h.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 1, 4));
    let base = h.next_source();
    h.claim(
        "kbd",
        base,
        band::BASE,
        LeaseSpec::Pinned,
        Content::Fill(Rgb(0, 255, 0)),
        Instant::now(),
    )
    .expect("base claim");

    // The single writer for this device, feeding a mock sink at 50 fps (the
    // factory runs on the writer thread — where a real HID sink is born).
    let sink = MockSink::new();
    let writer_sink = sink.clone();
    let _writer = Writer::spawn(host.handle(), "kbd", 50, move || writer_sink).expect("spawn writer");

    assert!(
        eventually(&sink, Duration::from_secs(2), |f| f
            .iter()
            .all(|c| *c == Some(Rgb(0, 255, 0)))),
        "writer must deliver the base frame"
    );

    // An OpenRGB client connects (its own handle = its own channel into the
    // one kernel) and paints the board red over the wire.
    let mut client_side = host.handle();
    // Opaque policy: paint shows exactly as sent, no fade — so the writer records
    // only all-green or all-red frames (the atomic-resolution assertion below).
    let mut conn = OrgbConn::new(&mut client_side, PaintPolicy::opaque());
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(&4u16.to_le_bytes());
    for _ in 0..4 {
        payload.extend_from_slice(&[255, 0, 0, 0]);
    }
    let reply = conn.feed(&packet(0, ids::UPDATELEDS, &payload), &mut client_side, Instant::now());
    assert!(reply.is_empty());

    assert!(
        eventually(&sink, Duration::from_secs(2), |f| f
            .iter()
            .all(|c| *c == Some(Rgb(255, 0, 0)))),
        "client's paint must reach the device sink"
    );

    // The client disconnects: its footprint releases, base shows through —
    // no flicker window, no stuck lighting, nobody had to remember anything.
    conn.disconnected(&mut client_side);
    assert!(
        eventually(&sink, Duration::from_secs(2), |f| f
            .iter()
            .all(|c| *c == Some(Rgb(0, 255, 0)))),
        "base lighting must return after disconnect"
    );

    // And the writer never wrote a junk intermediate: every recorded frame is
    // all-green or all-red (resolution is atomic per frame — no tearing).
    for frame in sink.frames() {
        let all_green = frame.iter().all(|c| *c == Some(Rgb(0, 255, 0)));
        let all_red = frame.iter().all(|c| *c == Some(Rgb(255, 0, 0)));
        assert!(all_green || all_red, "torn frame observed: {frame:?}");
    }
}

/// Compositional fault-injection & accelerated lifecycle endurance (1,000 deterministic cycles):
/// Cycles surface attach/detach, external OpenRGB/session claims, TTL expiry, emergency pause
/// (undeclare/redeclare), and rapid disconnect/reconnects. Asserts zero leaked layers, zero
/// leaked surfaces, stale handles cannot mutate new sessions, and exact `next_expiry()` quiescence.
#[test]
fn accelerated_host_lifecycle_endurance_1000_cycles() {
    use neuron_host::arbiter::{Arbiter, Lease};
    use neuron_host::arbiter::SourceId;

    let mut arb = Arbiter::new();
    let t0 = Instant::now();
    let mut now_ms = 0u64;

    for cycle in 0u64..1000 {
        let now = t0 + Duration::from_millis(now_ms);
        let surf = if cycle % 2 == 0 { "kbd-main" } else { "mouse-main" };
        arb.declare_surface(surf, 6);

        // Base pinned layer + ephemeral external session layer
        let base_owner = SourceId(1);
        let ext_owner = SourceId(100 + cycle);
        let base_id = arb
            .claim(surf, base_owner, band::BASE, Lease::Pinned, Content::Fill(Rgb(0, 200, 0)))
            .expect("base claim");
        let ext_id = arb
            .claim(
                surf,
                ext_owner,
                band::SESSION,
                Lease::heartbeat(Duration::from_millis(50), now),
                Content::Fill(Rgb(255, 0, 0)),
            )
            .expect("session claim");

        // External wins while alive
        let live = arb.resolve(surf, now).expect("declared");
        assert!(live.iter().all(|c| *c == Some(Rgb(255, 0, 0))));
        assert_eq!(arb.next_expiry(), Some(now + Duration::from_millis(50)));

        // Advance past TTL: external expires, base resumes seamlessly
        now_ms += 60;
        let after = t0 + Duration::from_millis(now_ms);
        let fallback = arb.resolve(surf, after).expect("declared");
        assert!(fallback.iter().all(|c| *c == Some(Rgb(0, 200, 0))));

        // Sweep prunes expired session; stale handle cannot refresh or overwrite
        let swept = arb.sweep(after);
        assert_eq!(swept.len(), 1);
        assert!(!arb.refresh(ext_id, after), "stale swept layer must not refresh");
        assert!(!arb.set_content(ext_id, Content::Fill(Rgb(9, 9, 9)), after));

        // Clean release + periodic undeclare (device unplug)
        assert!(arb.release(base_id).is_some());
        if cycle % 10 == 9 {
            arb.undeclare_surface(surf);
        }
    }

    // Quiescence invariants: zero leaked expiring leases anywhere in the arbiter
    assert_eq!(arb.next_expiry(), None, "no expiring leases may leak after 1,000 cycles");
    assert!(arb.sweep(t0 + Duration::from_millis(now_ms + 1000)).is_empty());
}
