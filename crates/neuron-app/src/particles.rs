// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Lightweight celebratory/seasonal particle physics (`Confetti`, `Snow`) with UI-shelf collision.
//!
//! Pure state + fixed-step integrator driven only while particles exist (0% CPU at rest).
//! Collision shelves are passed as logical-pixel rectangles from the window frame so pieces
//! genuinely land, bounce softly, settle flat on headers/ledges, and fade out.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Expected lamp-dot click sequence (`HTTP` -> `SHM` -> `WYVRN`) for the confetti easter egg.
pub const CONFETTI_EGG_SEQ: &[u8] = &[0, 1, 2];

/// Timeout between consecutive taps before the easter-egg sequence resets.
pub const CONFETTI_EGG_TIMEOUT: Duration = Duration::from_millis(2500);

/// Stateful sequence matcher for hidden celebratory triggers.
#[derive(Clone, Copy, Debug, Default)]
pub struct SequenceEgg {
    step: usize,
    last_tap: Option<Instant>,
}

impl SequenceEgg {
    /// Record one tap (`0` = HTTP, `1` = SHM, `2` = WYVRN) and return `true` when completed.
    pub fn tap(&mut self, id: u8, now: Instant) -> bool {
        if let Some(prev) = self.last_tap {
            if now.saturating_duration_since(prev) > CONFETTI_EGG_TIMEOUT {
                self.step = 0;
            }
        }
        self.last_tap = Some(now);
        if self.step < CONFETTI_EGG_SEQ.len() && id == CONFETTI_EGG_SEQ[self.step] {
            self.step += 1;
            if self.step == CONFETTI_EGG_SEQ.len() {
                self.step = 0;
                return true;
            }
            return false;
        }
        self.step = usize::from(id == CONFETTI_EGG_SEQ[0]);
        false
    }
}

/// Maximum concurrent particles so overlays stay lightweight even on rapid triggers.
pub const MAX_PARTICLES: usize = 96;

/// Visual & physical preset for spawned particles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticleKind {
    Confetti,
    Snow,
}

/// Axis-aligned horizontal ledge in window logical pixels that particles can land on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shelf {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// One live particle ready for rendering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Particle {
    pub kind: ParticleKind,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub w: f32,
    pub h: f32,
    pub angle: f32,
    pub spin: f32,
    pub phase: f32,
    pub color: [u8; 3],
    pub age: f32,
    pub rest_secs: f32,
    pub max_rest: f32,
    pub life: f32,
    pub resting: bool,
}

impl Particle {
    /// Current opacity (`0.0..=1.0`), fading smoothly near end-of-life or after resting.
    #[must_use]
    pub fn opacity(&self) -> f32 {
        let life_fade = ((self.life - self.age) / 0.65).clamp(0.0, 1.0);
        let rest_fade = if self.resting {
            ((self.max_rest - self.rest_secs) / 0.9).clamp(0.0, 1.0)
        } else {
            1.0
        };
        life_fade.min(rest_fade)
    }

    #[must_use]
    pub fn is_round(&self) -> bool {
        self.kind == ParticleKind::Snow
    }
}

/// Self-contained particle simulation engine.
pub struct Engine {
    particles: Vec<Particle>,
    rng: u64,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(0x4E45_5552_4F4E_2026)
    }
}

impl Engine {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { particles: Vec::new(), rng: seed.max(1) }
    }

    fn next_u32(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x.max(1);
        (x >> 16) as u32
    }

    fn unit(&mut self) -> f32 {
        (self.next_u32() as f32) / (u32::MAX as f32)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    #[cfg(test)]
    #[must_use]
    pub fn active(&self) -> bool {
        !self.particles.is_empty()
    }

    #[must_use]
    pub fn particles(&self) -> &[Particle] {
        &self.particles
    }

    /// Spawn a playful burst of `count` particles centered near `(origin_x, origin_y)`.
    pub fn burst(&mut self, kind: ParticleKind, origin_x: f32, origin_y: f32, count: usize, accent: [u8; 3]) {
        let palette: [[u8; 3]; 6] = [
            accent,
            [0xE8, 0xEC, 0xF1], // crisp off-white
            [0xF2, 0xB3, 0x4A], // warm amber
            [0x5E, 0xE6, 0xFF], // sky cyan
            [0xFF, 0x6B, 0x9D], // coral pink
            [0x9D, 0x8C, 0xFF], // violet
        ];
        for _ in 0..count {
            if self.particles.len() >= MAX_PARTICLES {
                self.particles.remove(0);
            }
            let p = match kind {
                ParticleKind::Confetti => {
                    let color = palette[(self.next_u32() as usize) % palette.len()];
                    let w = self.range(5.0, 9.0);
                    let h = self.range(3.0, 5.5);
                    let spread_x = self.range(-190.0, 190.0);
                    let launch_y = self.range(-300.0, -90.0);
                    Particle {
                        kind,
                        x: origin_x + self.range(-36.0, 36.0),
                        y: origin_y + self.range(-12.0, 12.0),
                        vx: spread_x,
                        vy: launch_y,
                        w,
                        h,
                        angle: self.range(0.0, 360.0),
                        spin: self.range(-420.0, 420.0),
                        phase: self.range(0.0, std::f32::consts::TAU),
                        color,
                        age: 0.0,
                        rest_secs: 0.0,
                        max_rest: self.range(1.8, 3.0),
                        life: self.range(4.8, 6.8),
                        resting: false,
                    }
                }
                ParticleKind::Snow => {
                    let size = self.range(2.5, 5.0);
                    Particle {
                        kind,
                        x: origin_x + self.range(-260.0, 260.0),
                        y: origin_y + self.range(-16.0, 8.0),
                        vx: self.range(-18.0, 18.0),
                        vy: self.range(28.0, 62.0),
                        w: size,
                        h: size,
                        angle: 0.0,
                        spin: 0.0,
                        phase: self.range(0.0, std::f32::consts::TAU),
                        color: [0xE8, 0xEC, 0xF1],
                        age: 0.0,
                        rest_secs: 0.0,
                        max_rest: self.range(2.2, 4.0),
                        life: self.range(7.0, 11.0),
                        resting: false,
                    }
                }
            };
            self.particles.push(p);
        }
    }

    /// Advance physics by `dt` seconds against the current viewport and collision `shelves`.
    pub fn step(&mut self, dt: f32, viewport_w: f32, viewport_h: f32, shelves: &[Shelf]) {
        let dt = dt.clamp(0.0, 0.05);
        if dt <= 0.0 || self.particles.is_empty() {
            return;
        }
        let max_y = viewport_h.max(64.0);
        let max_x = viewport_w.max(64.0);
        for p in &mut self.particles {
            p.age += dt;
            if p.resting {
                p.rest_secs += dt;
                // Settle flat onto the ledge smoothly.
                let nearest = (p.angle / 180.0).round() * 180.0;
                p.angle += (nearest - p.angle) * (dt * 12.0).min(1.0);
                continue;
            }
            let prev_bottom = p.y + p.h;
            match p.kind {
                ParticleKind::Confetti => {
                    let flutter = (p.age * 7.5 + p.phase).sin() * 140.0;
                    p.vx = (p.vx + flutter * dt) * (1.0 - (dt * 2.1).min(0.8));
                    p.vy = (p.vy + 540.0 * dt) * (1.0 - (dt * 0.45).min(0.5));
                    p.x += p.vx * dt;
                    p.y += p.vy * dt;
                    p.angle = (p.angle + p.spin * dt).rem_euclid(360.0);
                    p.spin *= 1.0 - (dt * 0.5).min(0.5);
                }
                ParticleKind::Snow => {
                    let sway = (p.age * 1.9 + p.phase).sin() * 24.0;
                    p.x += (p.vx + sway) * dt;
                    p.y += p.vy * dt;
                }
            }

            // Soft horizontal wall bounce so confetti stays visible inside the window.
            if p.x < 4.0 {
                p.x = 4.0;
                p.vx = p.vx.abs() * 0.45;
            } else if p.x + p.w > max_x - 4.0 {
                p.x = (max_x - 4.0 - p.w).max(4.0);
                p.vx = -p.vx.abs() * 0.45;
            }

            // Shelf collision: land on the top face when descending across it.
            let next_bottom = p.y + p.h;
            if p.vy > 0.0 {
                let cx = p.x + p.w * 0.5;
                for s in shelves {
                    if cx >= s.x && cx <= s.x + s.w && prev_bottom <= s.y + 4.0 && next_bottom >= s.y {
                        p.y = s.y - p.h;
                        if p.kind == ParticleKind::Confetti && p.vy > 115.0 {
                            p.vy = -p.vy * 0.28;
                            p.vx *= 0.65;
                            p.spin *= 0.55;
                        } else {
                            p.vy = 0.0;
                            p.vx = 0.0;
                            p.spin = 0.0;
                            p.resting = true;
                        }
                        break;
                    }
                }
            }

            // Floor fallback along the bottom status strip.
            let floor_y = (max_y - 26.0).max(24.0);
            if !p.resting && p.y + p.h >= floor_y {
                p.y = floor_y - p.h;
                if p.kind == ParticleKind::Confetti && p.vy > 125.0 {
                    p.vy = -p.vy * 0.24;
                    p.vx *= 0.6;
                } else {
                    p.vy = 0.0;
                    p.vx = 0.0;
                    p.spin = 0.0;
                    p.resting = true;
                }
            }
        }
        self.particles.retain(|p| p.age < p.life && (!p.resting || p.rest_secs < p.max_rest));
    }
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
    let mut g = ENGINE.lock().unwrap_or_else(PoisonError::into_inner);
    let eng = g.get_or_insert_with(Engine::default);
    f(eng)
}

/// Queue a celebratory burst of particles in the global UI overlay engine.
pub fn burst(kind: ParticleKind, origin_x: f32, origin_y: f32, count: usize, accent: [u8; 3]) {
    with_engine(|e| e.burst(kind, origin_x, origin_y, count, accent));
}

/// Step the global engine and return a snapshot of live particles (empty when idle).
pub fn tick(dt: f32, viewport_w: f32, viewport_h: f32, shelves: &[Shelf]) -> Vec<Particle> {
    with_engine(|e| {
        e.step(dt, viewport_w, viewport_h, shelves);
        e.particles().to_vec()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confetti_collides_rests_on_shelf_and_expires_to_idle() {
        let mut eng = Engine::new(7);
        eng.burst(ParticleKind::Confetti, 200.0, 40.0, 12, [0x4A, 0xF2, 0xB0]);
        assert!(eng.active());
        let shelves = [Shelf { x: 0.0, y: 200.0, w: 600.0, h: 4.0 }];
        let mut saw_resting = false;
        for _ in 0..400 {
            eng.step(0.016, 600.0, 400.0, &shelves);
            if eng.particles().iter().any(|p| p.resting && (p.y + p.h - 200.0).abs() < 1.5) {
                saw_resting = true;
            }
        }
        assert!(saw_resting, "expected at least one particle to rest on shelf");
        for _ in 0..500 {
            eng.step(0.016, 600.0, 400.0, &shelves);
        }
        assert!(!eng.active(), "particles must expire cleanly to 0% CPU idle");
    }

    #[test]
    fn burst_respects_cap_and_snow_drifts_downward() {
        let mut eng = Engine::new(99);
        eng.burst(ParticleKind::Snow, 300.0, 0.0, MAX_PARTICLES + 40, [0x4A, 0xF2, 0xB0]);
        assert_eq!(eng.particles().len(), MAX_PARTICLES);
        assert!(eng.particles().iter().all(Particle::is_round));
        let y0 = eng.particles()[0].y;
        eng.step(0.03, 900.0, 600.0, &[]);
        assert!(eng.particles()[0].y > y0, "snow should fall downward");
    }

    #[test]
    fn sequence_egg_triggers_only_on_ordered_http_shm_wyvrn_taps() {
        let t0 = Instant::now();
        let mut egg = SequenceEgg::default();
        assert!(!egg.tap(1, t0));
        assert!(!egg.tap(2, t0 + Duration::from_millis(100)));
        assert!(!egg.tap(0, t0 + Duration::from_millis(200)));
        assert!(!egg.tap(1, t0 + Duration::from_millis(400)));
        assert!(egg.tap(2, t0 + Duration::from_millis(700)));
        // Repeating after completion requires the full sequence again.
        assert!(!egg.tap(2, t0 + Duration::from_millis(800)));
    }

    #[test]
    fn sequence_egg_restarts_on_repeated_start_and_resets_after_timeout() {
        let t0 = Instant::now();
        let mut egg = SequenceEgg::default();
        assert!(!egg.tap(0, t0));
        assert!(!egg.tap(0, t0 + Duration::from_millis(200)));
        assert!(!egg.tap(1, t0 + Duration::from_millis(400)));
        assert!(egg.tap(2, t0 + Duration::from_millis(600)));

        assert!(!egg.tap(0, t0 + Duration::from_secs(1)));
        assert!(!egg.tap(1, t0 + Duration::from_millis(1200)));
        // Exceed CONFETTI_EGG_TIMEOUT before the final tap.
        assert!(!egg.tap(2, t0 + Duration::from_millis(1200) + CONFETTI_EGG_TIMEOUT + Duration::from_millis(1)));
        // Fresh sequence still succeeds.
        let t1 = t0 + Duration::from_secs(10);
        assert!(!egg.tap(0, t1));
        assert!(!egg.tap(1, t1 + Duration::from_millis(50)));
        assert!(egg.tap(2, t1 + Duration::from_millis(100)));
    }
}
