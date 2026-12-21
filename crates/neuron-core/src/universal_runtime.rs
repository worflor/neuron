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

use std::net::UdpSocket;

use anyhow::Result;

use crate::artnet::ArtNetBackend;
use crate::device::Device;
use crate::lighting::{Lights, Rgb};
use crate::dualsense::{DualSenseBackend, DualSenseOutputState};
use crate::engine::{Engine, Rule, Trigger};
use crate::facet::ZoneGeometry;
use crate::midi::launchpad_x_matrix_sysex;
use crate::registry::CanonicalPid;
use crate::status_beacon::StatusBeaconBackend;
use crate::universal_bridge::{mean_rgb, project_to_triggers, UniversalInputEvent};
use crate::wled::WledBackend;
use crate::zone_resample::resample_canvas_to_zone;

/// Callback transmitting one raw MIDI SysEx frame to a Launchpad X matrix.
pub type SysExWriter = Box<dyn FnMut(&[u8]) -> Result<()>>;

/// One physical lighting destination on a heterogeneous desk.
pub enum DeskLightingSink {
    Wled {
        backend: WledBackend,
        socket: UdpSocket,
    },
    ArtNet {
        backend: ArtNetBackend,
        socket: UdpSocket,
    },
    StatusBeacon(StatusBeaconBackend),
    DualSense(DualSenseBackend),
    /// Any legacy (`0x03/0x0B`) or extended (`0x0F/0x03`) Razer lighting device.
    Razer(Box<Device>),
    /// Novation Launchpad X 8×8 RGB matrix fed via a raw MIDI SysEx output callback.
    LaunchpadX {
        name: String,
        write_sysex: SysExWriter,
    },
}

impl DeskLightingSink {
    /// Physical [`ZoneGeometry`] of this sink for spatial canvas resampling.
    #[must_use]
    pub fn geometry(&self) -> ZoneGeometry {
        match self {
            Self::Wled { backend, .. } => backend.geometry.clone(),
            Self::ArtNet { backend, .. } => backend.geometry.clone(),
            Self::StatusBeacon(b) => match b.kind {
                crate::status_beacon::BeaconKind::Blink1 => ZoneGeometry::Linear { count: 2 },
                crate::status_beacon::BeaconKind::LuxaforFlag => ZoneGeometry::Linear { count: 6 },
                crate::status_beacon::BeaconKind::KuandoBusylight => ZoneGeometry::Single,
            },
            Self::DualSense(_) => ZoneGeometry::Single,
            Self::Razer(dev) => match &dev.def.lighting {
                Some(l) if l.rows == 1 && l.cols > 0 => ZoneGeometry::Linear {
                    count: u16::from(l.cols),
                },
                Some(l) if l.rows > 0 && l.cols > 0 => ZoneGeometry::Matrix {
                    rows: u16::from(l.rows),
                    cols: u16::from(l.cols),
                },
                _ => ZoneGeometry::Single,
            },
            Self::LaunchpadX { .. } => ZoneGeometry::Matrix { rows: 8, cols: 8 },
        }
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
        }
    }

    /// Paint a resampled RGB slice matching `self.geometry()` onto the hardware sink.
    pub fn push_resampled(&mut self, pixels: &[[u8; 3]]) -> Result<()> {
        match self {
            Self::Wled { backend, socket } => {
                let _ = backend.send_frame(socket, pixels)?;
                Ok(())
            }
            Self::ArtNet { backend, socket } => {
                let _ = backend.send_frame(socket, pixels)?;
                Ok(())
            }
            Self::StatusBeacon(beacon) => {
                let [r, g, b] = mean_rgb(pixels);
                beacon.set_rgb(r, g, b)
            }
            Self::DualSense(ds) => {
                let rgb = mean_rgb(pixels);
                ds.write_state(DualSenseOutputState {
                    lightbar_rgb: Some(rgb),
                    ..DualSenseOutputState::default()
                })
            }
            Self::Razer(dev) => {
                let Some(ldef) = dev.def.lighting.clone() else {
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
                let frame: Vec<Rgb> = pixels.iter().map(|&[r, g, b]| Rgb::new(r, g, b)).collect();
                Lights::new(dev, ldef).paint_frame(&frame)
            }
            Self::LaunchpadX { write_sysex, .. } => {
                let mut grid = [[0u8; 3]; 64];
                for (dst, src) in grid.iter_mut().zip(pixels.iter().copied()) {
                    *dst = src;
                }
                let pkt = launchpad_x_matrix_sysex(&grid);
                write_sysex(&pkt)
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

/// Live orchestrator unifying universal peripheral input dispatch (`Engine`) and heterogeneous
/// multi-sink lighting (`DeskLightingSink`).
pub struct UniversalRuntime {
    pub engine: Engine,
    pub sinks: Vec<DeskLightingSink>,
}

impl UniversalRuntime {
    #[must_use]
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            sinks: Vec::new(),
        }
    }

    pub fn add_sink(&mut self, sink: DeskLightingSink) {
        self.sinks.push(sink);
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
        let Some(expected) = src_rows.checked_mul(src_cols) else {
            return report;
        };
        if expected == 0 || src.len() < expected {
            return report;
        }
        for sink in &mut self.sinks {
            let geom = sink.geometry();
            let resampled = resample_canvas_to_zone(src, src_rows, src_cols, &geom);
            if resampled.is_empty() {
                continue;
            }
            match sink.push_resampled(&resampled) {
                Ok(()) => report.succeeded += 1,
                Err(e) => report.failed.push((sink.label().to_string(), e.to_string())),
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
            backend: WledBackend::new(
                "Desk Strip",
                wled_rx.local_addr()?,
                ZoneGeometry::Linear { count: 4 },
                WledProtocol::Ddp,
            ),
            socket: UdpSocket::bind("127.0.0.1:0")?,
        });
        rt.add_sink(DeskLightingSink::ArtNet {
            backend: ArtNetBackend::try_new(
                "Stage DMX",
                artnet_rx.local_addr()?,
                1,
                ZoneGeometry::Linear { count: 2 },
            )?,
            socket: UdpSocket::bind("127.0.0.1:0")?,
        });
        rt.add_sink(DeskLightingSink::LaunchpadX {
            name: "LPX".into(),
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
        Ok(())
    }
}
