// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! End-to-end heterogeneous peripheral desk orchestrator (`UniversalRuntime`).
//!
//! Connects Neuron's single `Engine` (`Trigger -> Action` spine), [`UniversalInputEvent`]
//! projection, [`crate::zone_resample::resample_canvas_to_zone`], and every physical lighting sink
//! (WLED DDP/DRGB, Art-Net 4 DMX, USB HID status beacons, DualSense lightbars, and Novation
//! Launchpad X 8×8 RGB SysEx grids) so a single rendered shader canvas paints an entire mixed
//! desk coherently without one failing sink blocking the others.

use std::borrow::Cow;
use std::net::UdpSocket;

use anyhow::Result;

use crate::artnet::ArtNetBackend;
use crate::device::Device;
use crate::lighting::{Lights, Rgb};
use crate::dualsense::{DualSenseBackend, DualSenseOutputState};
use crate::engine::{Engine, Rule, Trigger};
use crate::facet::ZoneGeometry;
use crate::midi::launchpad_x_matrix_sysex_array;
use crate::registry::CanonicalPid;
use crate::status_beacon::StatusBeaconBackend;
use crate::universal_bridge::{mean_rgb, project_to_triggers, visit_triggers, UniversalInputEvent};
use crate::wled::WledBackend;
use crate::zone_resample::ResamplePlan;

/// Callback transmitting one raw MIDI SysEx frame to a Launchpad X matrix.
pub type SysExWriter = Box<dyn FnMut(&[u8]) -> Result<()>>;

/// Non-blocking, 1-slot coalescing background worker for slow HTTP Elgato lights.
///
/// `paint_canvas` submits the latest RGB color via a Condvar-backed 1-slot coalescing mailbox (zero idle wakeups) so an
/// unresponsive HTTP light can NEVER stall 60 Hz WLED/Art-Net/Razer/DualSense/NZXT sinks.
/// The worker re-checks `active_workplace_policy_arc().allow_lighting` immediately before every
/// wire transmission so an IT policy revocation cancels queued writes immediately.
struct ElgatoMailbox {
    pending_rgb: Option<([u8; 3], bool)>,
    stop: bool,
}

pub struct AsyncElgatoSink {
    pub name: String,
    mailbox: std::sync::Arc<(std::sync::Mutex<ElgatoMailbox>, std::sync::Condvar)>,
    done: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AsyncElgatoSink {
    #[must_use]
    pub fn spawn(backend: crate::elgato_light::ElgatoLightBackend) -> Self {
        use std::sync::{Arc, Condvar, Mutex};
        let name = backend.name.clone();
        let mailbox = Arc::new((
            Mutex::new(ElgatoMailbox {
                pending_rgb: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let mb = Arc::clone(&mailbox);
        let done_worker = Arc::clone(&done);
        let worker = match crate::worker::spawn_named("elgato-light", move || {
            struct DoneGuard(Arc<(Mutex<bool>, Condvar)>);
            impl Drop for DoneGuard {
                fn drop(&mut self) {
                    let (lock, cv) = &*self.0;
                    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                }
            }
            let _done = DoneGuard(done_worker);
            let mut failures: u32 = 0;
            // Bounded <= 4 s circuit-breaker backoff (uses monotonic Instant; pauses across macOS sleep).
            let mut backoff_until: Option<std::time::Instant> = None;
            loop {
                let (rgb, is_blackout) = {
                    let (lock, cv) = &*mb;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if guard.stop {
                            if let Some((rgb, true)) = guard.pending_rgb.take() {
                                break (rgb, true);
                            }
                            return;
                        }
                        if let Some(until) = backoff_until {
                            let now = std::time::Instant::now();
                            if now < until {
                                let (g, _) = cv
                                    .wait_timeout(guard, until.saturating_duration_since(now))
                                    .unwrap_or_else(|e| e.into_inner());
                                guard = g;
                                continue;
                            }
                            backoff_until = None;
                        }
                        if let Some(item) = guard.pending_rgb.take() {
                            break item;
                        }
                        guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                };
                // Revocation-consistent policy check immediately before hitting the wire.
                if crate::safety::writes_paused() {
                    continue;
                }
                if !is_blackout && !crate::ambient_workplace::active_workplace_policy_arc().allow_lighting {
                    continue;
                }
                let res = if is_blackout {
                    backend.blackout()
                } else {
                    backend.set_rgb(rgb)
                };
                match res {
                    Ok(_) => {
                        failures = 0;
                        backoff_until = None;
                    }
                    Err(_) => {
                        failures = failures.saturating_add(1);
                        let shift = failures.saturating_sub(1).min(4);
                        backoff_until = Some(
                            std::time::Instant::now()
                                + std::time::Duration::from_millis(250u64 << shift),
                        );
                    }
                }
            }
        }) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("warning: failed to spawn elgato-light worker for '{name}': {e}");
                None
            }
        };
        Self {
            name,
            mailbox,
            done,
            worker,
        }
    }

    /// Submit the latest RGB frame non-blockingly (coalesces/overwrites any unsent prior frame).
    pub fn submit_rgb(&self, rgb: [u8; 3]) {
        let _ = self.submit_rgb_checked(rgb, false);
    }

    /// Submit a frame and fail if the background worker thread could not be spawned.
    pub fn submit_rgb_checked(&self, rgb: [u8; 3], is_blackout: bool) -> Result<()> {
        if self.worker.is_none() {
            anyhow::bail!("AsyncElgatoSink '{}' background worker is not running", self.name);
        }
        let (lock, cv) = &*self.mailbox;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending_rgb.replace((rgb, is_blackout)).is_none() {
            cv.notify_one();
        }
        Ok(())
    }
}

impl Drop for AsyncElgatoSink {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.mailbox;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            cv.notify_one();
        }
        if let Some(h) = self.worker.take() {
            let (lock, cv) = &*self.done;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(guard, rem).unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
            if *guard {
                let _ = h.join();
            }
        }
    }
}

/// One physical lighting destination on a heterogeneous desk.
pub enum DeskLightingSink {
    Wled {
        backend: Box<WledBackend>,
        socket: UdpSocket,
    },
    ArtNet {
        backend: Box<ArtNetBackend>,
        socket: UdpSocket,
    },
    StatusBeacon(StatusBeaconBackend),
    DualSense(DualSenseBackend),
    /// Any legacy (`0x03/0x0B`) or extended (`0x0F/0x03`) Razer lighting device.
    Razer(Box<Device>),
    /// Novation Launchpad X 8×8 RGB matrix fed via a raw MIDI SysEx output callback.
    LaunchpadX {
        name: String,
        /// Verified USB vendor id when known (`None` fails closed under `VidPolicy::AllowList`).
        vid: Option<u16>,
        write_sysex: SysExWriter,
    },
    /// Elgato Key Light / Key Light Air / Ring Light / Light Strip over local HTTP (synchronous).
    ElgatoLight(crate::elgato_light::ElgatoLightBackend),
    /// Non-blocking coalescing background-worker Elgato Key Light sink (never stalls 60 Hz loop).
    AsyncElgato(AsyncElgatoSink),
    /// LIFX LAN smart light over UDP 56700.
    Lifx {
        backend: Box<crate::lan_lights::LifxBackend>,
        socket: UdpSocket,
    },
    /// Govee LAN smart light over UDP 4003.
    Govee {
        backend: Box<crate::lan_lights::GoveeLanBackend>,
        socket: UdpSocket,
    },
    /// NZXT Hue 2 / Smart Device V2 / Kraken 2024 Elite direct RAM-only GRB ARGB channel.
    NzxtHue2(crate::argb_ecosystem::NzxtHue2Backend),
    /// OEM / laptop / handheld USB-HID & I2C-HID RAM-only keyboard RGB controller
    /// (ASUS ROG/TUF/Ally, Lenovo Legion/LOQ/IdeaPad/Spectrum, Tongfang/Mechrevo/XMG ITE8291,
    /// Acer ENE K5130 I2C-HID, Dell AlienFX, MSI SteelSeries `0x0E`, HyperX, EVision, Royal Kludge).
    OemKeyboardRgb(crate::oem_rgb::OemKeyboardRgbBackend),
}

impl DeskLightingSink {
    /// Physical [`ZoneGeometry`] of this sink, borrowing without cloning for `Spatial3D` sinks.
    #[must_use]
    pub fn geometry_ref(&self) -> Cow<'_, ZoneGeometry> {
        match self {
            Self::Wled { backend, .. } => Cow::Borrowed(&backend.geometry),
            Self::ArtNet { backend, .. } => Cow::Borrowed(&backend.geometry),
            Self::StatusBeacon(b) => Cow::Owned(match b.kind {
                crate::status_beacon::BeaconKind::Blink1 => ZoneGeometry::Linear { count: 2 },
                crate::status_beacon::BeaconKind::LuxaforFlag => ZoneGeometry::Linear { count: 6 },
                crate::status_beacon::BeaconKind::KuandoBusylight => ZoneGeometry::Single,
            }),
            Self::DualSense(_) => Cow::Owned(ZoneGeometry::Single),
            Self::Razer(dev) => Cow::Owned(
                dev.def
                    .lighting
                    .as_ref()
                    .map_or(ZoneGeometry::Single, crate::lighting::LightingDef::zone_geometry),
            ),
            Self::LaunchpadX { .. } => Cow::Owned(ZoneGeometry::Matrix { rows: 8, cols: 8 }),
            Self::ElgatoLight(_) | Self::AsyncElgato(_) | Self::Lifx { .. } | Self::Govee { .. } => {
                Cow::Owned(ZoneGeometry::Single)
            }
            Self::NzxtHue2(b) => Cow::Owned(ZoneGeometry::Linear {
                count: b.led_count,
            }),
            Self::OemKeyboardRgb(b) => Cow::Owned(b.zone_geometry()),
        }
    }

    /// Physical [`ZoneGeometry`] of this sink for spatial canvas resampling.
    #[must_use]
    pub fn geometry(&self) -> ZoneGeometry {
        self.geometry_ref().into_owned()
    }

    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Wled { backend, .. } => &backend.name,
            Self::ArtNet { backend, .. } => &backend.name,
            Self::StatusBeacon(b) => b.name.as_deref().unwrap_or(b.kind.dialect_name()),
            Self::DualSense(d) => d.name.as_deref().unwrap_or("dualsense"),
            Self::Razer(dev) => &dev.def.name,
            Self::LaunchpadX { name, .. } => name,
            Self::ElgatoLight(e) => &e.name,
            Self::AsyncElgato(e) => &e.name,
            Self::Lifx { backend, .. } => &backend.name,
            Self::Govee { backend, .. } => &backend.name,
            Self::NzxtHue2(b) => &b.name,
            Self::OemKeyboardRgb(b) => b.name.as_deref().unwrap_or("oem-keyboard-rgb"),
        }
    }

    /// Paint a resampled RGB slice matching `self.geometry()` onto the hardware sink.
    pub fn push_resampled(&mut self, pixels: &[[u8; 3]]) -> Result<()> {
        let mut scratch_rgb = Vec::new();
        let mut controlled = false;
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        self.push_resampled_cached(pixels, &mut scratch_rgb, &mut controlled, &policy, false)
    }

    fn push_resampled_cached(
        &mut self,
        pixels: &[[u8; 3]],
        scratch_rgb: &mut Vec<Rgb>,
        razer_controlled: &mut bool,
        policy: &crate::ambient_workplace::WorkplacePolicy,
        is_explicit_blackout: bool,
    ) -> Result<()> {
        if crate::safety::writes_paused() {
            anyhow::bail!("device writes are paused");
        }
        if !is_explicit_blackout && !policy.allow_lighting {
            anyhow::bail!("workplace policy denied lighting sink '{}'", self.label());
        }
        let usb_vid = match self {
            Self::Razer(dev) => Some(dev.def.vendor_id),
            Self::NzxtHue2(_) => Some(crate::argb_ecosystem::VID_NZXT),
            Self::OemKeyboardRgb(b) => Some(b.vid),
            Self::DualSense(_) => Some(0x054Cu16),
            Self::StatusBeacon(b) => Some(match b.kind {
                crate::status_beacon::BeaconKind::Blink1 => crate::status_beacon::VID_BLINK1,
                crate::status_beacon::BeaconKind::LuxaforFlag => crate::status_beacon::VID_LUXAFOR,
                crate::status_beacon::BeaconKind::KuandoBusylight => crate::status_beacon::VID_KUANDO,
            }),
            Self::LaunchpadX { vid, .. } => {
                if vid.is_none()
                    && matches!(
                        policy.vid_policy,
                        crate::ambient_workplace::VidPolicy::AllowList(_)
                    )
                {
                    anyhow::bail!(
                        "workplace policy denied usb-vid: LaunchpadX '{}' has no verified vendor id under enterprise allowlist",
                        self.label()
                    );
                }
                *vid
            }
            _ => None,
        };
        if let Some(vid) = usb_vid {
            let check = if is_explicit_blackout {
                policy.enforce_vid(vid)
            } else {
                policy.enforce_lighting(vid)
            };
            if let Err(denial) = check {
                anyhow::bail!("workplace policy denied {}: {}", denial.boundary, denial.reason);
            }
        }
        match self {
            Self::Wled { backend, socket } => {
                let _ = backend.send_frame_with_policy(socket, pixels, policy, is_explicit_blackout)?;
                Ok(())
            }
            Self::ArtNet { backend, socket } => {
                let _ = backend.send_frame_with_policy(socket, pixels, policy, is_explicit_blackout)?;
                Ok(())
            }
            Self::StatusBeacon(beacon) => {
                if is_explicit_blackout {
                    beacon.blackout()
                } else {
                    let [r, g, b] = mean_rgb(pixels);
                    beacon.set_rgb(r, g, b)
                }
            }
            Self::DualSense(ds) => {
                if is_explicit_blackout {
                    ds.blackout()
                } else {
                    let rgb = mean_rgb(pixels);
                    ds.write_state(DualSenseOutputState {
                        lightbar_rgb: Some(rgb),
                        ..DualSenseOutputState::default()
                    })
                }
            }
            Self::Razer(dev) => {
                let Some(ldef) = dev.def.lighting.as_ref() else {
                    anyhow::bail!("Razer device '{}' has no lighting definition", dev.def.name);
                };
                anyhow::ensure!(
                    ldef.rows > 0 && ldef.cols > 0 && ldef.custom_frame.is_some(),
                    "Razer device '{}' does not support custom-frame lighting",
                    dev.def.name
                );
                let expected = usize::from(ldef.rows) * usize::from(ldef.cols);
                anyhow::ensure!(
                    pixels.len() == expected,
                    "Razer frame length mismatch for '{}': got {} pixels, expected {expected}",
                    dev.def.name,
                    pixels.len()
                );
                scratch_rgb.clear();
                scratch_rgb.extend(pixels.iter().map(|&[r, g, b]| Rgb::new(r, g, b)));
                Lights::paint_razer_borrowed(dev, ldef, scratch_rgb, razer_controlled)
            }
            Self::LaunchpadX { write_sysex, .. } => {
                let mut grid = [[0u8; 3]; 64];
                for (dst, src) in grid.iter_mut().zip(pixels.iter().copied()) {
                    *dst = src;
                }
                let pkt = launchpad_x_matrix_sysex_array(&grid);
                write_sysex(&pkt)
            }
            Self::ElgatoLight(elgato) => {
                if is_explicit_blackout {
                    let _ = elgato.blackout()?;
                } else {
                    let rgb = mean_rgb(pixels);
                    let _ = elgato.set_rgb(rgb)?;
                }
                Ok(())
            }
            Self::AsyncElgato(elgato) => {
                elgato.submit_rgb_checked(mean_rgb(pixels), is_explicit_blackout)
            }
            Self::Lifx { backend, socket } => {
                if is_explicit_blackout {
                    backend.blackout_with_policy(socket, policy)
                } else {
                    let rgb = mean_rgb(pixels);
                    backend.send_rgb_with_policy(socket, rgb, 0, policy)
                }
            }
            Self::Govee { backend, socket } => {
                if is_explicit_blackout {
                    backend.blackout_with_policy(socket, policy)
                } else {
                    let rgb = mean_rgb(pixels);
                    backend.send_rgb_with_policy(socket, rgb, policy)
                }
            }
            Self::NzxtHue2(nzxt) => {
                if is_explicit_blackout {
                    nzxt.blackout_with_policy(pixels, policy)
                } else {
                    nzxt.push_rgb_frame_with_policy(pixels, policy)
                }
            }
            Self::OemKeyboardRgb(oem) => {
                if is_explicit_blackout {
                    oem.blackout_with_policy(policy)
                } else {
                    oem.push_rgb_frame_with_policy(pixels, policy)
                }
            }
        }
    }
}

/// Summary of one [`UniversalRuntime::paint_canvas`] pass across all attached desk sinks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PaintReport {
    pub succeeded: usize,
    pub failed: Vec<(String, String)>,
}

/// Summary of a bounded sleep/lock/shutdown blackout pass across attached sinks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlackoutReport {
    pub confirmed: usize,
    pub preserved: usize,
    pub skipped_budget: Vec<String>,
    pub failed: Vec<(String, String)>,
}

struct CachedSinkState {
    src_rows: usize,
    src_cols: usize,
    geom: ZoneGeometry,
    plan: ResamplePlan,
    razer_controlled: bool,
    consecutive_failures: u32,
    backoff_until: Option<std::time::Instant>,
    a11y_guard: crate::open_desk::AccessibilityLightingGuard,
}

/// Live orchestrator unifying universal peripheral input dispatch (`Engine`) and heterogeneous
/// multi-sink lighting (`DeskLightingSink`).
pub struct UniversalRuntime {
    pub engine: Engine,
    pub sinks: Vec<DeskLightingSink>,
    /// Accessibility preferences (WCAG 2.3.1 flash limiting, brightness ceiling, reduced motion)
    /// applied uniformly to every lighting sink before wire transmit.
    pub accessibility: crate::ambient_workplace::AccessibilityPrefs,
    started_at: std::time::Instant,
    scratch_pixels: Vec<[u8; 3]>,
    scratch_rgb: Vec<Rgb>,
    sink_cache: Vec<Option<CachedSinkState>>,
}

impl UniversalRuntime {
    #[must_use]
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            sinks: Vec::new(),
            accessibility: crate::ambient_workplace::AccessibilityPrefs::default(),
            started_at: std::time::Instant::now(),
            scratch_pixels: Vec::new(),
            scratch_rgb: Vec::new(),
            sink_cache: Vec::new(),
        }
    }

    pub fn add_sink(&mut self, sink: DeskLightingSink) {
        self.sinks.push(sink);
        self.sink_cache.push(None);
    }

    /// Remove a sink at `idx` while keeping `sink_cache` in lockstep.
    pub fn remove_sink(&mut self, idx: usize) -> Option<DeskLightingSink> {
        if idx < self.sinks.len() {
            if idx < self.sink_cache.len() {
                self.sink_cache.remove(idx);
            }
            Some(self.sinks.remove(idx))
        } else {
            None
        }
    }

    /// Clear all sinks and reset their cached backoff/ownership metadata in lockstep.
    pub fn clear_sinks(&mut self) {
        self.sinks.clear();
        self.sink_cache.clear();
    }

    /// Zero-allocation end-to-end input dispatch: projects `event` onto Neuron's single
    /// `Trigger::Input` spine and invokes `f(&trigger, rule)` for every matching rule with zero
    /// intermediate heap allocations (even at 8 kHz).
    pub fn dispatch_input<'a>(
        &'a self,
        event: &UniversalInputEvent,
        pid: Option<CanonicalPid>,
        mut f: impl FnMut(&Trigger, &'a Rule),
    ) {
        visit_triggers(event, pid, |trig| {
            self.engine.resolve_each(&trig, |rule| f(&trig, rule));
        });
    }

    /// Project any [`UniversalInputEvent`] onto Neuron's single `Trigger::Input` spine and
    /// resolve all matching [`Action`]s in `self.engine`.
    #[must_use]
    pub fn resolve_input(
        &self,
        event: &UniversalInputEvent,
        pid: Option<CanonicalPid>,
    ) -> Vec<(Trigger, Vec<&Rule>)> {
        project_to_triggers(event, pid)
            .into_iter()
            .map(|trig| {
                let rules = self.engine.resolve(&trig);
                (trig, rules)
            })
            .collect()
    }

    /// Resample one rendered `(src_rows × src_cols)` shader canvas onto every attached sink's
    /// [`ZoneGeometry`] and transmit to all sinks (isolating per-sink errors so one unplugged
    /// device never stalls the rest of the desk).
    pub fn paint_canvas(
        &mut self,
        src: &[[u8; 3]],
        src_rows: usize,
        src_cols: usize,
    ) -> PaintReport {
        let mut report = PaintReport::default();
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        if !policy.allow_lighting {
            return report;
        }
        let Some(expected) = src_rows.checked_mul(src_cols) else {
            return report;
        };
        if expected == 0 || src.len() < expected {
            return report;
        }
        if self.sink_cache.len() != self.sinks.len() {
            self.sink_cache.resize_with(self.sinks.len(), || None);
        }
        let frame_now = std::time::Instant::now();
        let now_ms = frame_now.saturating_duration_since(self.started_at).as_millis() as u64;
        for (sink, cache_slot) in self.sinks.iter_mut().zip(self.sink_cache.iter_mut()) {
            let geom_ref = sink.geometry_ref();
            let needs_compile = match cache_slot.as_ref() {
                Some(c) => c.src_rows != src_rows || c.src_cols != src_cols || c.geom != *geom_ref,
                None => true,
            };
            if needs_compile {
                let prev_controlled = cache_slot.as_ref().is_some_and(|c| c.razer_controlled);
                let plan = ResamplePlan::compile(src_rows, src_cols, &geom_ref);
                let (prev_fails, prev_backoff, prev_guard) = cache_slot.as_ref().map_or_else(
                    || (0, None, crate::open_desk::AccessibilityLightingGuard::default()),
                    |c| (c.consecutive_failures, c.backoff_until, c.a11y_guard.clone()),
                );
                *cache_slot = Some(CachedSinkState {
                    src_rows,
                    src_cols,
                    geom: geom_ref.into_owned(),
                    plan,
                    razer_controlled: prev_controlled,
                    consecutive_failures: prev_fails,
                    backoff_until: prev_backoff,
                    a11y_guard: prev_guard,
                });
            }
            let Some(cached) = cache_slot.as_mut() else {
                continue;
            };
            if let Some(until) = cached.backoff_until {
                if frame_now < until {
                    continue;
                }
            }
            cached.plan.apply(src, &mut self.scratch_pixels);
            if self.scratch_pixels.is_empty() {
                continue;
            }
            cached.a11y_guard.filter_frame(
                &mut self.scratch_pixels,
                self.accessibility,
                now_ms,
            );
            match sink.push_resampled_cached(
                &self.scratch_pixels,
                &mut self.scratch_rgb,
                &mut cached.razer_controlled,
                &policy,
                false,
            ) {
                Ok(()) => {
                    cached.consecutive_failures = 0;
                    cached.backoff_until = None;
                    report.succeeded += 1;
                }
                Err(e) => {
                    cached.consecutive_failures = cached.consecutive_failures.saturating_add(1);
                    // Exponential circuit-breaker backoff (250ms -> 500ms -> 1s -> 2s -> 4s cap)
                    // so an unresponsive HTTP/LAN sink cannot stall 60 Hz lighting for other sinks.
                    let shift = cached.consecutive_failures.saturating_sub(1).min(4);
                    let backoff_ms = 250u64 << shift;
                    cached.backoff_until =
                        Some(frame_now + std::time::Duration::from_millis(backoff_ms));
                    report.failed.push((sink.label().to_string(), e.to_string()));
                }
            }
        }
        report
    }

    /// Immediately blank attached lighting sinks to `[0, 0, 0]` within a default `500 ms` total
    /// shutdown/suspend budget (delegates to [`Self::blackout_all_sinks_with_budget`]).
    pub fn blackout_all_sinks(&mut self) -> PaintReport {
        let b = self.blackout_all_sinks_with_budget(
            std::time::Duration::from_millis(500),
            false,
        );
        PaintReport {
            succeeded: b.confirmed,
            failed: b.failed,
        }
    }

    /// Blank attached lighting sinks to `[0, 0, 0]` for OS sleep, lock-screen, or shutdown hooks
    /// with a strict total wall-clock `budget` so an unreachable network light never stalls suspend.
    ///
    /// When `preserve_safety_beacons` is `true`, dedicated `StatusBeacon` sinks (e.g. mic-mute or
    /// on-air safety indicators) are left intact instead of being blacked out.
    /// Clears cached resample/backoff/accessibility state so resume repaints cleanly.
    pub fn blackout_all_sinks_with_budget(
        &mut self,
        budget: std::time::Duration,
        preserve_safety_beacons: bool,
    ) -> BlackoutReport {
        let mut report = BlackoutReport::default();
        let policy = crate::ambient_workplace::active_workplace_policy_arc();
        if self.sink_cache.len() < self.sinks.len() {
            self.sink_cache.resize_with(self.sinks.len(), || None);
        }
        let start = std::time::Instant::now();
        for (sink, slot) in self.sinks.iter_mut().zip(self.sink_cache.iter_mut()) {
            if preserve_safety_beacons && matches!(sink, DeskLightingSink::StatusBeacon(_)) {
                report.preserved += 1;
                continue;
            }
            if start.elapsed() >= budget {
                report.skipped_budget.push(sink.label().to_string());
                continue;
            }
            let count = match sink.geometry_ref().as_ref() {
                ZoneGeometry::Single => 1,
                ZoneGeometry::Linear { count } => usize::from(*count).max(1),
                ZoneGeometry::Matrix { rows, cols } => {
                    (usize::from(*rows) * usize::from(*cols)).max(1)
                }
                ZoneGeometry::Spatial3D { positions_um, .. } => positions_um.len().max(1),
            };
            self.scratch_pixels.clear();
            self.scratch_pixels.resize(count, [0, 0, 0]);
            let razer_controlled = slot.as_ref().is_some_and(|c| c.razer_controlled);
            let mut rc = razer_controlled;
            match sink.push_resampled_cached(
                &self.scratch_pixels,
                &mut self.scratch_rgb,
                &mut rc,
                &policy,
                true,
            ) {
                Ok(()) => {
                    // Invalidate cached state only after confirmed blackout so resume repaints cleanly.
                    *slot = None;
                    report.confirmed += 1;
                }
                Err(e) => {
                    if let Some(cached) = slot.as_mut() {
                        cached.razer_controlled = rc;
                    }
                    report.failed.push((sink.label().to_string(), e.to_string()));
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use crate::artnet::ArtNetBackend;
    use crate::wled::{WledBackend, WledProtocol};

    #[test]
    fn paint_canvas_drives_wled_artnet_and_launchpad_x_simultaneously() -> Result<()> {
        let wled_rx = UdpSocket::bind("127.0.0.1:0")?;
        let artnet_rx = UdpSocket::bind("127.0.0.1:0")?;
        let lp_captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let lp_cap_clone = Arc::clone(&lp_captured);

        let mut rt = UniversalRuntime::new(Engine::from_rules(Vec::new()));
        rt.add_sink(DeskLightingSink::Wled {
            backend: Box::new(WledBackend::new(
                "Desk Strip",
                wled_rx.local_addr()?,
                ZoneGeometry::Linear { count: 4 },
                WledProtocol::Ddp,
            )),
            socket: UdpSocket::bind("127.0.0.1:0")?,
        });
        rt.add_sink(DeskLightingSink::ArtNet {
            backend: Box::new(ArtNetBackend::try_new(
                "Stage DMX",
                artnet_rx.local_addr()?,
                1,
                ZoneGeometry::Linear { count: 2 },
            )?),
            socket: UdpSocket::bind("127.0.0.1:0")?,
        });
        rt.add_sink(DeskLightingSink::LaunchpadX {
            name: "LPX".into(),
            vid: None,
            write_sysex: Box::new(move |pkt| {
                if let Ok(mut g) = lp_cap_clone.lock() {
                    g.push(pkt.to_vec());
                }
                Ok(())
            }),
        });

        // 2x2 red-to-blue gradient canvas
        let canvas = [[255, 0, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]];
        let rep = rt.paint_canvas(&canvas, 2, 2);
        assert_eq!(rep.succeeded, 3);
        assert!(rep.failed.is_empty());

        // Verify WLED received DDP packet
        let mut buf = [0u8; 64];
        let (n, _) = wled_rx.recv_from(&mut buf)?;
        assert_eq!(n, 10 + 12);
        assert_eq!(&buf[10..13], &[255, 0, 0]);

        // Verify Art-Net received 18B header + 6B DMX
        let (n2, _) = artnet_rx.recv_from(&mut buf)?;
        assert_eq!(n2, 18 + 6);
        assert_eq!(&buf[0..8], b"Art-Net\0");

        // Verify Launchpad X received 64-pad SysEx frame
        let lp_pkts = lp_captured.lock().map(|g| g.len()).unwrap_or(0);
        assert_eq!(lp_pkts, 1);

        // Sleep/lock blackout must zero every attached sink cleanly
        let b_rep = rt.blackout_all_sinks();
        assert_eq!(b_rep.succeeded, 3);
        assert!(b_rep.failed.is_empty());
        let (n3, _) = wled_rx.recv_from(&mut buf)?;
        assert_eq!(n3, 10 + 12);
        assert_eq!(&buf[10..22], &[0u8; 12]);
        Ok(())
    }
}
