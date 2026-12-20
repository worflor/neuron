// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable)]

//! End-to-end integration tests for OpenRGB client mode and loop avoidance (`#9`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use neuron_host::adapters::openrgb::{
    decode_header, ids, packet, parse_controller, serialize_controller, OrgbConn,
    REMOTE_SURFACE_PREFIX,
};
use neuron_host::api::{Grid, HostApi, LeaseSpec, SurfaceInfo, SurfaceKind};
use neuron_host::arbiter::{band, Content, Rgb};
use neuron_host::net::{is_blocked_self_target, OrgbClientConn, OrgbServer, SelfAddrSlot};
use neuron_host::paint::PaintPolicy;
use neuron_host::shell::Host;
use neuron_host::Kernel;

fn build_linear_controller(
    name: &str,
    vendor: &str,
    description: &str,
    location: &str,
    modes: &[(&str, i32, u32, u32)],
    active_mode: i32,
    leds: usize,
    colors: &[Rgb],
    ver: u32,
) -> Vec<u8> {
    let mut b: Vec<u8> = Vec::new();
    let push_str = |out: &mut Vec<u8>, s: &str| {
        out.extend_from_slice(&((s.len() + 1) as u16).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    };
    b.extend_from_slice(&5i32.to_le_bytes()); // KEYBOARD
    push_str(&mut b, name);
    if ver >= 1 {
        push_str(&mut b, vendor);
    }
    push_str(&mut b, description);
    push_str(&mut b, "1.0");
    push_str(&mut b, "SN-01");
    push_str(&mut b, location);

    b.extend_from_slice(&(modes.len() as u16).to_le_bytes());
    b.extend_from_slice(&active_mode.to_le_bytes());
    for (m_name, value, flags, color_mode) in modes {
        push_str(&mut b, m_name);
        b.extend_from_slice(&value.to_le_bytes());
        b.extend_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        if ver >= 3 {
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        if ver >= 3 {
            b.extend_from_slice(&0u32.to_le_bytes());
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&color_mode.to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
    }

    b.extend_from_slice(&1u16.to_le_bytes()); // num_zones
    push_str(&mut b, "Main");
    b.extend_from_slice(&1i32.to_le_bytes()); // LINEAR
    b.extend_from_slice(&(leds as u32).to_le_bytes());
    b.extend_from_slice(&(leds as u32).to_le_bytes());
    b.extend_from_slice(&(leds as u32).to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // matrix_len
    if ver >= 4 {
        b.extend_from_slice(&0u16.to_le_bytes()); // num_segments
    }
    if ver >= 5 {
        b.extend_from_slice(&0u32.to_le_bytes()); // zone_flags
    }

    b.extend_from_slice(&(leds as u16).to_le_bytes());
    for i in 0..leds {
        push_str(&mut b, &format!("LED {i}"));
        b.extend_from_slice(&(i as u32).to_le_bytes());
    }
    b.extend_from_slice(&(colors.len() as u16).to_le_bytes());
    for c in colors {
        b.extend_from_slice(&[c.0, c.1, c.2, 0]);
    }
    if ver >= 5 {
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
    }

    let mut out = Vec::with_capacity(4 + b.len());
    out.extend_from_slice(&((b.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(&b);
    out
}

#[test]
fn parse_controller_round_trips_all_protocol_versions_0_through_5() {
    let grid_info = SurfaceInfo::grid("razer-kbd-0221", "BlackWidow V4", SurfaceKind::Keyboard, 2, 3);
    let grid_colors = vec![
        Rgb(1, 2, 3),
        Rgb(4, 5, 6),
        Rgb(7, 8, 9),
        Rgb(10, 11, 12),
        Rgb(13, 14, 15),
        Rgb(16, 17, 18),
    ];
    let linear_info = SurfaceInfo {
        key: "mousemat-1234".into(),
        name: "Firefly".into(),
        kind: SurfaceKind::Mousepad,
        leds: 4,
        grid: None,
        matrix_map: None,
    };
    let linear_colors = vec![Rgb(255, 0, 0), Rgb(0, 255, 0), Rgb(0, 0, 255), Rgb(9, 9, 9)];

    for ver in 0..=5u32 {
        let grid_wire = serialize_controller(&grid_info, &grid_colors, ver);
        let parsed_grid = parse_controller(&grid_wire, ver).expect("parse grid controller");
        assert_eq!(parsed_grid.name, "BlackWidow V4");
        assert_eq!(parsed_grid.kind, SurfaceKind::Keyboard);
        assert_eq!(parsed_grid.leds, 6);
        assert_eq!(parsed_grid.grid, Some(Grid { rows: 2, cols: 3 }));
        assert_eq!(parsed_grid.colors, grid_colors);
        assert_eq!(parsed_grid.direct_mode_index(), Some(0));
        assert!(parsed_grid.is_neuron_echo(), "serialized neuron controller flagged echo");

        let lin_wire = serialize_controller(&linear_info, &linear_colors, ver);
        let parsed_lin = parse_controller(&lin_wire, ver).expect("parse linear controller");
        assert_eq!(parsed_lin.name, "Firefly");
        assert_eq!(parsed_lin.kind, SurfaceKind::Mousepad);
        assert_eq!(parsed_lin.leds, 4);
        assert_eq!(parsed_lin.grid, None);
        assert_eq!(parsed_lin.colors, linear_colors);
    }
}

#[test]
fn parse_controller_rejects_truncated_and_corrupt_payloads_without_panic() {
    let info = SurfaceInfo::grid("kbd", "Test", SurfaceKind::Keyboard, 2, 2);
    let wire = serialize_controller(&info, &[Rgb(1, 2, 3); 4], 5);

    for len in 0..wire.len() {
        assert!(
            parse_controller(&wire[..len], 5).is_none(),
            "truncated payload at {len} bytes should fail closed"
        );
    }

    let mut bad_size = wire;
    bad_size[0..4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    assert!(parse_controller(&bad_size, 5).is_none());

    let bad_hdr: [u8; 16] = *b"NOPE\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
    assert!(decode_header(&bad_hdr).is_none());
}

#[test]
fn loop_avoidance_layer1_self_dial_and_layer3_server_filtering() {
    // Layer 1 predicate checks.
    assert!(is_blocked_self_target(
        "127.0.0.1:6742".parse::<SocketAddr>().unwrap(),
        "127.0.0.1:6742".parse::<SocketAddr>().unwrap()
    ));
    assert!(is_blocked_self_target(
        "127.0.0.1:6742".parse::<SocketAddr>().unwrap(),
        "0.0.0.0:6742".parse::<SocketAddr>().unwrap()
    ));
    assert!(!is_blocked_self_target(
        "127.0.0.1:6743".parse::<SocketAddr>().unwrap(),
        "127.0.0.1:6742".parse::<SocketAddr>().unwrap()
    ));

    // Layer 3: OrgbConn must never expose openrgb-remote:* surfaces or hotplug on them.
    let mut k = Kernel::new();
    k.declare(SurfaceInfo::grid("local-kbd", "Local Board", SurfaceKind::Keyboard, 1, 2));
    k.declare(SurfaceInfo::grid(
        &format!("{REMOTE_SURFACE_PREFIX}0:corsair-ram"),
        "Corsair RAM",
        SurfaceKind::Generic,
        1,
        4,
    ));
    let mut conn = OrgbConn::new(&mut k, PaintPolicy::opaque());
    let count_reply = conn.feed(&packet(0, ids::REQUEST_CONTROLLER_COUNT, &[]), &mut k, Instant::now());
    assert_eq!(u32::from_le_bytes(count_reply[16..20].try_into().unwrap()), 1);

    // Adding/removing remote surfaces triggers no OpenRGB server hotplug packet.
    k.declare(SurfaceInfo::grid(
        &format!("{REMOTE_SURFACE_PREFIX}1:fan"),
        "Remote Fan",
        SurfaceKind::Generic,
        1,
        8,
    ));
    assert!(conn.check_hotplug(&mut k).is_empty());

    // Live Layer 1 test: OrgbClientConn refuses to dial Neuron's own OrgbServer.
    let host = Host::spawn().expect("spawn host");
    let server = OrgbServer::bind_with_policy(
        "127.0.0.1:0",
        host.handle(),
        PaintPolicy::opaque(),
    )
    .expect("bind server");
    let addr = server.addr();
    let client = OrgbClientConn::start(&addr.to_string(), Some(addr), host.handle())
        .expect("start client");
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if client.last_error().contains("blocked:") {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(!client.is_connected());
    assert_eq!(client.device_count(), 0);
    assert!(
        client.last_error().contains("blocked:"),
        "expected self-dial block, got: {}",
        client.last_error()
    );
}

#[derive(Default)]
struct MockState {
    controllers: Vec<Vec<u8>>,
    received_names: Vec<String>,
    update_modes: Vec<(u32, i32)>,
    set_custom_modes: Vec<u32>,
    received_leds: Vec<(u32, Vec<Rgb>)>,
    send_hotplug: bool,
    mid_enum_hotplug: Option<Vec<Vec<u8>>>,
    answer_proto_ver: Option<u32>,
}

fn spawn_mock_orgb_server(
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
) -> (SocketAddr, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openrgb server");
    listener.set_nonblocking(true).expect("set nonblocking");
    let addr = listener.local_addr().unwrap();
    let join = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(15)));
                    let mut buf: Vec<u8> = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while !stop.load(Ordering::Relaxed) {
                        {
                            let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
                            if st.send_hotplug {
                                st.send_hotplug = false;
                                let _ = stream.write_all(&packet(0, ids::DEVICE_LIST_UPDATED, &[]));
                                let _ = stream.flush();
                            }
                        }
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break,
                        }
                        while buf.len() >= 16 {
                            let hdr: [u8; 16] = buf[..16].try_into().unwrap();
                            let Some((dev, pkt, len)) = decode_header(&hdr) else {
                                break;
                            };
                            if buf.len() < 16 + len as usize {
                                break;
                            }
                            let payload = buf[16..16 + len as usize].to_vec();
                            buf.drain(..16 + len as usize);
                            let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
                            match pkt {
                                ids::REQUEST_PROTOCOL_VERSION => {
                                    if let Some(v) = st.answer_proto_ver {
                                        let _ = stream.write_all(&packet(
                                            0,
                                            ids::REQUEST_PROTOCOL_VERSION,
                                            &v.to_le_bytes(),
                                        ));
                                    }
                                }
                                ids::SET_CLIENT_NAME => {
                                    let end = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
                                    st.received_names
                                        .push(String::from_utf8_lossy(&payload[..end]).into_owned());
                                }
                                ids::REQUEST_CONTROLLER_COUNT => {
                                    let n = st.controllers.len() as u32;
                                    let _ = stream.write_all(&packet(
                                        0,
                                        ids::REQUEST_CONTROLLER_COUNT,
                                        &n.to_le_bytes(),
                                    ));
                                    if let Some(next_ctrls) = st.mid_enum_hotplug.take() {
                                        st.controllers = next_ctrls;
                                        let _ = stream.write_all(&packet(
                                            0,
                                            ids::DEVICE_LIST_UPDATED,
                                            &[],
                                        ));
                                    }
                                }
                                ids::REQUEST_CONTROLLER_DATA => {
                                    if let Some(wire) = st.controllers.get(dev as usize) {
                                        let _ = stream.write_all(&packet(
                                            dev,
                                            ids::REQUEST_CONTROLLER_DATA,
                                            wire,
                                        ));
                                    }
                                }
                                ids::UPDATEMODE if payload.len() >= 8 => {
                                    let m_idx = i32::from_le_bytes(payload[4..8].try_into().unwrap());
                                    st.update_modes.push((dev, m_idx));
                                }
                                ids::SETCUSTOMMODE => {
                                    st.set_custom_modes.push(dev);
                                }
                                ids::UPDATELEDS if payload.len() >= 6 => {
                                    let n = u16::from_le_bytes([payload[4], payload[5]]) as usize;
                                    let mut cols = Vec::with_capacity(n);
                                    for i in 0..n {
                                        let off = 6 + i * 4;
                                        if off + 3 <= payload.len() {
                                            cols.push(Rgb(
                                                payload[off],
                                                payload[off + 1],
                                                payload[off + 2],
                                            ));
                                        }
                                    }
                                    st.received_leds.push((dev, cols));
                                }
                                _ => {}
                            }
                            let _ = stream.flush();
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (addr, join)
}

#[test]
fn client_e2e_switches_direct_delivers_frames_and_tracks_hotplug() {
    let kbd_v5 = build_linear_controller(
        "Corsair K70",
        "Corsair",
        "USB Keyboard",
        "USB-01",
        &[("Rainbow", 0, 0, 0), ("Direct", 1, 1 << 5, 1)],
        0, // currently NOT in Direct
        3,
        &[Rgb(0, 0, 0); 3],
        5,
    );
    // Echo controller from Neuron itself (Loop Avoidance Layer 2 must drop it).
    let echo_v5 = serialize_controller(
        &SurfaceInfo::grid("razer-echo", "Echo Board", SurfaceKind::Keyboard, 1, 2),
        &[Rgb(1, 2, 3); 2],
        5,
    );
    let pad_custom_only = build_linear_controller(
        "HyperX Mat",
        "HyperX",
        "Mouse Mat",
        "USB-02",
        &[("Wave", 0, 0, 0)], // no Direct name or per-LED flag -> falls back to SETCUSTOMMODE
        0,
        2,
        &[Rgb(0, 0, 0); 2],
        5,
    );

    let state = Arc::new(Mutex::new(MockState {
        controllers: vec![kbd_v5, echo_v5],
        answer_proto_ver: Some(5),
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, server_thread) = spawn_mock_orgb_server(Arc::clone(&state), Arc::clone(&stop));

    let host = Host::spawn().expect("spawn host");
    let mut handle = host.handle();
    let client = OrgbClientConn::start(&addr.to_string(), None, host.handle()).expect("start client");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if client.is_connected() && handle.surfaces().len() == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(client.is_connected());
    assert_eq!(client.device_count(), 1, "echo controller skipped by Layer 2");

    let surfaces = handle.surfaces();
    assert_eq!(surfaces.len(), 1);
    let kbd_key = surfaces[0].key.clone();
    assert!(kbd_key.starts_with(REMOTE_SURFACE_PREFIX));
    // M9 lazy custody: unclaimed remote controllers must NOT switch mode until first paint.
    assert!(
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .update_modes
            .is_empty(),
        "unclaimed remote surface must remain in its original mode"
    );

    // Paint via arbiter layer -> writer -> OrgbSink -> UPDATEMODE(Direct) + UPDATELEDS over TCP.
    let owner = handle.next_source();
    let layer1 = handle
        .claim(
            &kbd_key,
            owner,
            band::SESSION,
            LeaseSpec::Pinned,
            Content::Cells(vec![Some(Rgb(11, 22, 33)), Some(Rgb(44, 55, 66)), Some(Rgb(77, 88, 99))]),
            Instant::now(),
        )
        .expect("claim remote surface");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        {
            let st = state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.received_leds.iter().any(|(dev, cols)| {
                *dev == 0 && cols == &vec![Rgb(11, 22, 33), Rgb(44, 55, 66), Rgb(77, 88, 99)]
            }) {
                break;
            }
        }
        assert!(Instant::now() < deadline, "never received expected UPDATELEDS packet");
        std::thread::sleep(Duration::from_millis(20));
    }

    {
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(st.received_names.iter().any(|n| n == "Neuron"));
        assert!(st.update_modes.contains(&(0, 1)), "expected UPDATEMODE Direct index 1");
    }

    // Release layer1 before hotplug, and clear recorded packets to prove no stale 3-LED frame lands post-hotplug.
    handle.release(layer1);
    {
        let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
        st.received_leds.clear();
        st.controllers = vec![pad_custom_only];
        st.send_hotplug = true;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let s = handle.surfaces();
        if s.len() == 1 && s[0].key != kbd_key && s[0].leds == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let after_hotplug = handle.surfaces();
    assert_eq!(after_hotplug.len(), 1);
    assert_eq!(after_hotplug[0].name, "HyperX Mat");
    assert_eq!(after_hotplug[0].leds, 2);
    {
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            st.set_custom_modes.is_empty(),
            "post-hotplug unclaimed surface must not receive eager SETCUSTOMMODE"
        );
        assert!(
            st.received_leds.iter().all(|(_, cols)| cols.len() != 3),
            "no stale 3-LED frame may land after hotplug replaces index 0"
        );
    }

    let mat_key = after_hotplug[0].key.clone();
    let _layer2 = handle
        .claim(
            &mat_key,
            owner,
            band::SESSION,
            LeaseSpec::Pinned,
            Content::Cells(vec![Some(Rgb(1, 2, 3)), Some(Rgb(4, 5, 6))]),
            Instant::now(),
        )
        .expect("claim post-hotplug remote surface");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        {
            let st = state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.received_leds.iter().any(|(dev, cols)| {
                *dev == 0 && cols == &vec![Rgb(1, 2, 3), Rgb(4, 5, 6)]
            }) && st.set_custom_modes.contains(&0)
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "never received SETCUSTOMMODE + 2-LED UPDATELEDS after claim");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Dropping the client undeclares remote surfaces cleanly.
    drop(client);
    assert!(handle.surfaces().is_empty(), "remote surfaces undeclared on drop");

    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}

#[test]
fn client_falls_back_to_v0_when_server_ignores_protocol_version() {
    let v0_ctrl = build_linear_controller(
        "Legacy v0 Bar",
        "",
        "Old Strip",
        "USB-V0",
        &[("Direct", 0, 1 << 5, 1)],
        0,
        2,
        &[Rgb(0, 0, 0); 2],
        0,
    );
    let state = Arc::new(Mutex::new(MockState {
        controllers: vec![v0_ctrl],
        answer_proto_ver: None, // ignores packet 40 like OpenRGB 0.4
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, server_thread) = spawn_mock_orgb_server(Arc::clone(&state), Arc::clone(&stop));

    let host = Host::spawn().expect("spawn host");
    let mut handle = host.handle();
    let client = OrgbClientConn::start(&addr.to_string(), None, host.handle()).expect("start client");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if client.is_connected() && handle.surfaces().len() == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(client.is_connected());
    assert_eq!(handle.surfaces()[0].name, "Legacy v0 Bar");

    drop(client);
    assert!(handle.surfaces().is_empty());
    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}

#[test]
fn client_drop_is_bounded_when_peer_accepts_and_never_speaks() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent peer");
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel::<TcpStream>();
    let holder = std::thread::spawn(move || {
        if let Ok((s, _)) = listener.accept() {
            let _ = accepted_tx.send(s);
            std::thread::sleep(Duration::from_secs(5));
        }
    });

    let host = Host::spawn().expect("spawn host");
    let client = OrgbClientConn::start(&addr.to_string(), None, host.handle()).expect("start client");
    let _held = accepted_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client connected");

    let t0 = Instant::now();
    drop(client);
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "OrgbClientConn drop took {elapsed:?} against a silent peer"
    );
    let _ = holder.join();
}

#[test]
fn client_restores_prior_mode_and_colors_on_clean_drop() {
    let prior_colors = vec![Rgb(9, 8, 7), Rgb(6, 5, 4), Rgb(3, 2, 1)];
    let kbd_v5 = build_linear_controller(
        "Prior Mode Board",
        "Corsair",
        "Keyboard",
        "USB-RESTORE",
        &[("StaticPerLed", 0, 1 << 5, 1), ("Direct", 1, 1 << 5, 1)],
        0,
        3,
        &prior_colors,
        5,
    );
    let state = Arc::new(Mutex::new(MockState {
        controllers: vec![kbd_v5],
        answer_proto_ver: Some(5),
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, server_thread) = spawn_mock_orgb_server(Arc::clone(&state), Arc::clone(&stop));

    let host = Host::spawn().expect("spawn host");
    let mut handle = host.handle();
    let client = OrgbClientConn::start(&addr.to_string(), None, host.handle()).expect("start client");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if client.is_connected() && handle.surfaces().len() == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let key = handle.surfaces()[0].key.clone();
    let owner = handle.next_source();
    let _layer = handle
        .claim(
            &key,
            owner,
            band::SESSION,
            LeaseSpec::Pinned,
            Content::Cells(vec![Some(Rgb(100, 0, 0)), Some(Rgb(0, 100, 0)), Some(Rgb(0, 0, 100))]),
            Instant::now(),
        )
        .expect("claim surface");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .update_modes
            .contains(&(0, 1))
        {
            break;
        }
        assert!(Instant::now() < deadline, "never switched to Direct mode");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(client);

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        {
            let st = state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.update_modes.contains(&(0, 0))
                && st.received_leds.last().is_some_and(|(d, cols)| *d == 0 && cols == &prior_colors)
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "prior mode + prior colors not restored on clean drop");
        std::thread::sleep(Duration::from_millis(20));
    }

    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}

#[test]
fn client_respects_writes_paused_and_resyncs_on_resume() {
    let paused = Arc::new(AtomicBool::new(true));
    let kbd_v5 = build_linear_controller(
        "Paused Guard Board",
        "Corsair",
        "Keyboard",
        "USB-PAUSE",
        &[("Rainbow", 0, 0, 0), ("Direct", 1, 1 << 5, 1)],
        0,
        2,
        &[Rgb(0, 0, 0); 2],
        5,
    );
    let state = Arc::new(Mutex::new(MockState {
        controllers: vec![kbd_v5],
        answer_proto_ver: Some(5),
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, server_thread) = spawn_mock_orgb_server(Arc::clone(&state), Arc::clone(&stop));

    let host = Host::spawn().expect("spawn host");
    let mut handle = host.handle();
    let paused_flag = Arc::clone(&paused);
    let client = OrgbClientConn::start_with_options(
        &addr.to_string(),
        SelfAddrSlot::new(),
        host.handle(),
        Arc::new(move || paused_flag.load(Ordering::Acquire)),
    )
    .expect("start client");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if client.is_connected() && handle.surfaces().len() == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let key = handle.surfaces()[0].key.clone();
    let owner = handle.next_source();
    let _layer = handle
        .claim(
            &key,
            owner,
            band::SESSION,
            LeaseSpec::Pinned,
            Content::Cells(vec![Some(Rgb(12, 34, 56)), Some(Rgb(65, 43, 21))]),
            Instant::now(),
        )
        .expect("claim surface");

    std::thread::sleep(Duration::from_millis(120));
    {
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(st.received_names.is_empty(), "must not set client name while writes are paused");
        assert!(st.update_modes.is_empty(), "must not switch modes while writes are paused");
        assert!(st.received_leds.is_empty(), "must not send LEDs while writes are paused");
    }

    paused.store(false, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        {
            let st = state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.update_modes.contains(&(0, 1))
                && st
                    .received_leds
                    .iter()
                    .any(|(d, cols)| *d == 0 && cols == &vec![Rgb(12, 34, 56), Rgb(65, 43, 21)])
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "static frame never resynced when writes resumed");
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(client);
    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}

#[test]
fn client_self_target_slot_clears_on_server_drop_and_blocks_mapped_ipv6() {
    let slot = SelfAddrSlot::new();
    let host = Host::spawn().expect("spawn host");
    let srv = OrgbServer::bind_with_policy_and_slot(
        "127.0.0.1:0",
        host.handle(),
        PaintPolicy::opaque(),
        Some(slot.clone()),
    )
    .expect("bind OpenRGB server with SelfAddrSlot");
    let bound = srv.addr();
    assert_eq!(slot.get(), Some(bound));

    let mapped: SocketAddr = format!("[::ffff:127.0.0.1]:{}", bound.port()).parse().unwrap();
    let unspec4: SocketAddr = format!("0.0.0.0:{}", bound.port()).parse().unwrap();
    let unspec6: SocketAddr = format!("[::]:{}", bound.port()).parse().unwrap();
    let v6_loop: SocketAddr = format!("[::1]:{}", bound.port()).parse().unwrap();
    assert!(is_blocked_self_target(mapped, bound));
    assert!(is_blocked_self_target(unspec4, bound));
    assert!(is_blocked_self_target(unspec6, bound));
    // IPv4 loopback listener only shares IPv4/mapped-IPv4, whereas a wildcard listener covers ::1 too.
    assert!(!is_blocked_self_target(v6_loop, bound));
    assert!(is_blocked_self_target(v6_loop, unspec6));
    assert!(is_blocked_self_target(bound, unspec4));

    drop(srv);
    assert_eq!(slot.get(), None, "dropping OrgbServer must clear SelfAddrSlot");
}

#[test]
fn client_handles_mid_enumeration_hotplug_without_stale_surfaces() {
    let old_ctrl = build_linear_controller(
        "Old MidEnum",
        "Corsair",
        "Keyboard",
        "USB-MID-OLD",
        &[("Direct", 0, 1 << 5, 1)],
        0,
        3,
        &[Rgb(0, 0, 0); 3],
        5,
    );
    let new_ctrl = build_linear_controller(
        "New MidEnum",
        "HyperX",
        "Mouse",
        "USB-MID-NEW",
        &[("Direct", 0, 1 << 5, 1)],
        0,
        2,
        &[Rgb(0, 0, 0); 2],
        5,
    );
    let state = Arc::new(Mutex::new(MockState {
        controllers: vec![old_ctrl],
        mid_enum_hotplug: Some(vec![new_ctrl]),
        answer_proto_ver: Some(5),
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, server_thread) = spawn_mock_orgb_server(Arc::clone(&state), Arc::clone(&stop));

    let host = Host::spawn().expect("spawn host");
    let mut handle = host.handle();
    let client = OrgbClientConn::start(&addr.to_string(), None, host.handle()).expect("start client");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let s = handle.surfaces();
        if client.is_connected() && s.len() == 1 && s[0].name == "New MidEnum" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let final_surfaces = handle.surfaces();
    assert_eq!(final_surfaces.len(), 1);
    assert_eq!(final_surfaces[0].name, "New MidEnum");
    assert_eq!(final_surfaces[0].leds, 2);

    drop(client);
    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();
}
