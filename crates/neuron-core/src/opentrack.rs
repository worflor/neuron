// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! OpenTrack 6-DoF UDP receiver (port `4242`) for vendor-agnostic head and gaze triggers.
//!
//! Decodes OpenTrack's 48-byte little-endian `6 × f64` (`x, y, z, yaw, pitch, roll`) datagrams
//! while keeping camera/ML head-tracking pipelines strictly out of process. Rejects non-finite
//! (`NaN`/`Inf`) payloads, uses overflow-free convex-combination smoothing, validates hysteresis
//! config invariants, and defaults UDP binding to loopback addresses only.

use std::net::{SocketAddr, UdpSocket};

use anyhow::{bail, ensure, Result};

/// Default OpenTrack UDP output port.
pub const OPENTRACK_DEFAULT_PORT: u16 = 4242;
/// Exact OpenTrack UDP datagram size (`6 × 8`-byte IEEE 754 `f64` little-endian).
pub const OPENTRACK_PACKET_LEN: usize = 48;

/// Decoded 6-DoF head pose (`x/y/z` in centimeters, `yaw/pitch/roll` in degrees).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OpenTrackPose {
    pub x_cm: f64,
    pub y_cm: f64,
    pub z_cm: f64,
    pub yaw_deg: f64,
    pub pitch_deg: f64,
    pub roll_deg: f64,
}

impl OpenTrackPose {
    /// Decode a 48-byte little-endian OpenTrack UDP datagram.
    /// Returns `None` if length != 48 or any coordinate is non-finite (`NaN` / `±Inf`).
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != OPENTRACK_PACKET_LEN {
            return None;
        }
        let read = |offset: usize| -> Option<f64> {
            let v = f64::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ]);
            v.is_finite().then_some(v)
        };
        Some(Self {
            x_cm: read(0)?,
            y_cm: read(8)?,
            z_cm: read(16)?,
            yaw_deg: read(24)?,
            pitch_deg: read(32)?,
            roll_deg: read(40)?,
        })
    }

    /// Encode this pose into OpenTrack's 48-byte little-endian wire format.
    #[must_use]
    pub fn encode(self) -> [u8; OPENTRACK_PACKET_LEN] {
        let mut out = [0u8; OPENTRACK_PACKET_LEN];
        out[0..8].copy_from_slice(&self.x_cm.to_le_bytes());
        out[8..16].copy_from_slice(&self.y_cm.to_le_bytes());
        out[16..24].copy_from_slice(&self.z_cm.to_le_bytes());
        out[24..32].copy_from_slice(&self.yaw_deg.to_le_bytes());
        out[32..40].copy_from_slice(&self.pitch_deg.to_le_bytes());
        out[40..48].copy_from_slice(&self.roll_deg.to_le_bytes());
        out
    }
}

/// Hysteresis-backed trigger thresholds for head-pose transitions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpenTrackTriggerConfig {
    /// Exponential smoothing factor in `(0.0, 1.0]` (`1.0` = no smoothing).
    pub smoothing_alpha: f64,
    /// `z_cm <= lean_in_enter_z` activates `LeanIn`; `z_cm >= lean_in_exit_z` releases it.
    pub lean_in_enter_z: f64,
    pub lean_in_exit_z: f64,
    /// `|yaw_deg| >= gaze_away_enter_yaw` activates `GazeAway`; `|yaw_deg| <= gaze_away_exit_yaw` releases it.
    pub gaze_away_enter_yaw: f64,
    pub gaze_away_exit_yaw: f64,
}

impl Default for OpenTrackTriggerConfig {
    fn default() -> Self {
        Self {
            smoothing_alpha: 0.35,
            lean_in_enter_z: -12.0,
            lean_in_exit_z: -8.0,
            gaze_away_enter_yaw: 35.0,
            gaze_away_exit_yaw: 25.0,
        }
    }
}

impl OpenTrackTriggerConfig {
    /// Validate that all thresholds are finite, non-inverted, and within sensible bounds.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.smoothing_alpha.is_finite()
                && self.smoothing_alpha >= 1e-6
                && self.smoothing_alpha <= 1.0,
            "smoothing_alpha must be finite and in [1e-6, 1.0]"
        );
        ensure!(
            self.lean_in_enter_z.is_finite() && self.lean_in_exit_z.is_finite(),
            "lean-in Z thresholds must be finite"
        );
        ensure!(
            self.lean_in_enter_z < self.lean_in_exit_z,
            "invalid lean-in hysteresis: require enter ({}) < exit ({})",
            self.lean_in_enter_z,
            self.lean_in_exit_z
        );
        ensure!(
            self.gaze_away_enter_yaw.is_finite() && self.gaze_away_exit_yaw.is_finite(),
            "gaze-away yaw thresholds must be finite"
        );
        ensure!(
            self.gaze_away_exit_yaw >= 0.0 && self.gaze_away_exit_yaw < self.gaze_away_enter_yaw,
            "invalid gaze-away hysteresis: require 0 <= exit ({}) < enter ({})",
            self.gaze_away_exit_yaw,
            self.gaze_away_enter_yaw
        );
        Ok(())
    }
}

/// Edge-triggered pose transitions suitable for Neuron's `Trigger -> Action` spine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenTrackEvent {
    LeanInEntered,
    LeanInExited,
    GazeAwayEntered,
    GazeAwayExited,
}

/// Stateful OpenTrack smoother + hysteresis trigger tracker.
#[derive(Debug, Clone)]
pub struct OpenTrackTracker {
    cfg: OpenTrackTriggerConfig,
    pose: Option<OpenTrackPose>,
    lean_in_active: bool,
    gaze_away_active: bool,
}

impl OpenTrackTracker {
    /// Construct a validated tracker, rejecting `NaN`/inverted hysteresis configs.
    pub fn try_new(cfg: OpenTrackTriggerConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            pose: None,
            lean_in_active: false,
            gaze_away_active: false,
        })
    }

    #[must_use]
    pub fn current_pose(&self) -> Option<OpenTrackPose> {
        self.pose
    }

    /// Feed a raw 48-byte UDP packet and return any edge-triggered pose events.
    pub fn apply_packet(&mut self, bytes: &[u8]) -> Option<Vec<OpenTrackEvent>> {
        let raw = OpenTrackPose::decode(bytes)?;
        let alpha = self.cfg.smoothing_alpha;
        let smoothed = match self.pose {
            None => raw,
            Some(prev) => OpenTrackPose {
                x_cm: lerp_safe(prev.x_cm, raw.x_cm, alpha),
                y_cm: lerp_safe(prev.y_cm, raw.y_cm, alpha),
                z_cm: lerp_safe(prev.z_cm, raw.z_cm, alpha),
                yaw_deg: lerp_angle_deg(prev.yaw_deg, raw.yaw_deg, alpha),
                pitch_deg: lerp_safe(prev.pitch_deg, raw.pitch_deg, alpha),
                roll_deg: lerp_safe(prev.roll_deg, raw.roll_deg, alpha),
            },
        };
        self.pose = Some(smoothed);

        let mut events = Vec::new();
        if !self.lean_in_active && smoothed.z_cm <= self.cfg.lean_in_enter_z {
            self.lean_in_active = true;
            events.push(OpenTrackEvent::LeanInEntered);
        } else if self.lean_in_active && smoothed.z_cm >= self.cfg.lean_in_exit_z {
            self.lean_in_active = false;
            events.push(OpenTrackEvent::LeanInExited);
        }

        let abs_yaw = smoothed.yaw_deg.abs();
        if !self.gaze_away_active && abs_yaw >= self.cfg.gaze_away_enter_yaw {
            self.gaze_away_active = true;
            events.push(OpenTrackEvent::GazeAwayEntered);
        } else if self.gaze_away_active && abs_yaw <= self.cfg.gaze_away_exit_yaw {
            self.gaze_away_active = false;
            events.push(OpenTrackEvent::GazeAwayExited);
        }

        Some(events)
    }
}

/// Bind a non-blocking **loopback-only** OpenTrack UDP listener (e.g. `127.0.0.1:4242`).
/// Rejects non-loopback addresses because OpenTrack UDP is unauthenticated.
pub fn bind_listener(addr: SocketAddr) -> Result<UdpSocket> {
    if !addr.ip().is_loopback() {
        bail!("OpenTrack UDP listener requires a loopback address (got {addr})");
    }
    let sock = UdpSocket::bind(addr)?;
    sock.set_nonblocking(true)?;
    Ok(sock)
}

/// Overflow-safe convex-combination smoothing: `a * (1 - alpha) + b * alpha` never overflows
/// `b - a` when `a = -1e308` and `b = +1e308`, and guards against non-finite outputs.
#[inline]
fn lerp_safe(a: f64, b: f64, alpha: f64) -> f64 {
    if a == b {
        return a;
    }
    let out = a * (1.0 - alpha) + b * alpha;
    if out.is_finite() {
        out
    } else {
        b
    }
}

/// Shortest-arc angular EMA in degrees, keeping the result wrapped to `[-180, 180]` so crossing
/// the back-angle seam (`+179° -> -179°`) never sweeps through `0°` and fires false gaze events.
#[inline]
fn lerp_angle_deg(a: f64, b: f64, alpha: f64) -> f64 {
    if a == b {
        return a;
    }
    let delta = (b - a).rem_euclid(360.0);
    let shortest = if delta > 180.0 { delta - 360.0 } else { delta };
    let out = a + shortest * alpha;
    if !out.is_finite() {
        return b;
    }
    let wrapped = (out + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 && out > 0.0 {
        180.0
    } else {
        wrapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_rejects_nan_inf_and_wrong_lengths() {
        assert!(OpenTrackPose::decode(&[0u8; 47]).is_none());
        assert!(OpenTrackPose::decode(&[0u8; 49]).is_none());

        let bad_nan = OpenTrackPose {
            yaw_deg: f64::NAN,
            ..OpenTrackPose::default()
        };
        assert!(OpenTrackPose::decode(&bad_nan.encode()).is_none());

        let bad_inf = OpenTrackPose {
            z_cm: f64::INFINITY,
            ..OpenTrackPose::default()
        };
        assert!(OpenTrackPose::decode(&bad_inf.encode()).is_none());
    }

    #[test]
    fn extreme_finite_coordinates_do_not_overflow_lerp_or_poison_state() -> Result<()> {
        let mut tracker = OpenTrackTracker::try_new(OpenTrackTriggerConfig::default())?;
        let p1 = OpenTrackPose {
            x_cm: -1e308,
            z_cm: -1e308,
            yaw_deg: -1e308,
            ..OpenTrackPose::default()
        };
        let p2 = OpenTrackPose {
            x_cm: 1e308,
            z_cm: 1e308,
            yaw_deg: 1e308,
            ..OpenTrackPose::default()
        };
        assert!(tracker.apply_packet(&p1.encode()).is_some());
        assert!(tracker.apply_packet(&p2.encode()).is_some());
        let cur = tracker.current_pose().unwrap_or_default();
        assert!(cur.x_cm.is_finite() && cur.z_cm.is_finite() && cur.yaw_deg.is_finite());
        Ok(())
    }

    #[test]
    fn config_validation_rejects_inverted_and_nan_thresholds() {
        assert!(OpenTrackTracker::try_new(OpenTrackTriggerConfig {
            lean_in_enter_z: -5.0,
            lean_in_exit_z: -10.0,
            ..OpenTrackTriggerConfig::default()
        })
        .is_err());

        assert!(OpenTrackTracker::try_new(OpenTrackTriggerConfig {
            gaze_away_enter_yaw: 20.0,
            gaze_away_exit_yaw: 30.0,
            ..OpenTrackTriggerConfig::default()
        })
        .is_err());

        assert!(OpenTrackTracker::try_new(OpenTrackTriggerConfig {
            smoothing_alpha: f64::NAN,
            ..OpenTrackTriggerConfig::default()
        })
        .is_err());
    }

    #[test]
    fn bind_listener_rejects_wildcard_and_accepts_loopback() -> Result<()> {
        assert!(bind_listener("0.0.0.0:0".parse()?).is_err());

        let rx = bind_listener("127.0.0.1:0".parse()?)?;
        let dst = rx.local_addr()?;
        let tx = UdpSocket::bind("127.0.0.1:0")?;
        let pose = OpenTrackPose {
            x_cm: 1.5,
            y_cm: -2.25,
            z_cm: -14.0,
            yaw_deg: 18.5,
            pitch_deg: -4.0,
            roll_deg: 2.0,
        };
        tx.send_to(&pose.encode(), dst)?;

        let mut buf = [0u8; 64];
        rx.set_nonblocking(false)?;
        let (n, _) = rx.recv_from(&mut buf)?;
        assert_eq!(OpenTrackPose::decode(&buf[..n]), Some(pose));
        Ok(())
    }

    #[test]
    fn yaw_ema_unwraps_across_180_degree_seam_without_false_gaze_exit() {
        let mut tracker = OpenTrackTracker::try_new(OpenTrackTriggerConfig {
            smoothing_alpha: 0.5,
            lean_in_enter_z: -10.0,
            lean_in_exit_z: -5.0,
            gaze_away_enter_yaw: 45.0,
            gaze_away_exit_yaw: 25.0,
        })
        .expect("valid config");
        let pkt = |yaw: f64| {
            let mut b = [0u8; 48];
            b[24..32].copy_from_slice(&yaw.to_le_bytes());
            b
        };
        let ev1 = tracker.apply_packet(&pkt(175.0)).expect("valid packet");
        assert_eq!(ev1, vec![OpenTrackEvent::GazeAwayEntered]);
        // Crossing +175 -> -175 is a 10-degree turn across the back seam, NOT through 0 degrees.
        let ev2 = tracker.apply_packet(&pkt(-175.0)).expect("valid packet");
        assert!(ev2.is_empty(), "must not emit false GazeAwayExited across ±180 seam: {ev2:?}");
        assert!(tracker.current_pose().expect("pose").yaw_deg.abs() >= 170.0);
    }
}
