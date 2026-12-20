// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The host API seam — the ONE surface adapters talk to.
//!
//! Adapters (Chroma REST, `OpenRGB` TCP, telemetry, the device writer) never
//! touch the arbiter/bus directly and never see each other. They speak this
//! trait, which has two implementations:
//!
//! - [`crate::Kernel`] implements it synchronously — what unit tests and the
//!   capture/replay harness use, so protocol logic is testable with zero
//!   threads and an injected clock;
//! - the shell's [`crate::shell::HostHandle`] implements it over channels to
//!   the one kernel actor thread — what production adapters hold.
//!
//! Because adapters only know this trait, "run the adapter against a mock"
//! and "run the adapter for real" are the same code path. That is the whole
//! capture/replay strategy.
//!
//! Design notes:
//! - [`LeaseSpec`] instead of raw `Lease`: adapters state INTENT ("15s ttl"),
//!   the kernel computes deadlines — adapters never do time arithmetic.
//! - [`HostApi::next_source`]: `SourceIds` are issued by the kernel, so two
//!   adapters can never collide on an owner id.
//! - Surface identity metadata (name/kind/grid) lives HERE, not in the
//!   arbiter — the arbiter is pure ownership math over (key, led-count);
//!   what a surface *is* is a host concern.

use std::time::{Duration, Instant};

use crate::arbiter::{Content, LayerId, Rgb, SourceId};
use crate::bus::Value;

/// What kind of thing a surface is — the vocabulary shared by protocol
/// adapters (Chroma device endpoints, `OpenRGB` device types) and, later, the
/// neuron-core registry bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    Keyboard,
    Mouse,
    Mousepad,
    Headset,
    Keypad,
    Generic,
}

/// Row-major LED matrix shape, for surfaces that are grids (keyboards).
/// LED index = row * cols + col.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub rows: usize,
    pub cols: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceInfo {
    /// Stable device key (the bridge derives it: `codename-{pid:04x}`, see `surface_key`).
    pub key: String,
    /// Human-readable name shown to protocol clients.
    pub name: String,
    pub kind: SurfaceKind,
    pub leds: usize,
    pub grid: Option<Grid>,
    /// Optional row-major `rows * cols` matrix cell -> linear LED index map (`None` cell = hole).
    pub matrix_map: Option<Vec<Option<usize>>>,
}

impl SurfaceInfo {
    /// Convenience for grid surfaces; leds is derived, so the two can't drift.
    #[must_use]
    pub fn grid(key: &str, name: &str, kind: SurfaceKind, rows: usize, cols: usize) -> Self {
        SurfaceInfo {
            key: key.to_string(),
            name: name.to_string(),
            kind,
            leds: rows * cols,
            grid: Some(Grid { rows, cols }),
            matrix_map: None,
        }
    }

    /// Resolve a `(row, col)` matrix coordinate to a linear LED index `< self.leds`, honouring
    /// `matrix_map` when present and falling back to dense row-major indexing.
    #[must_use]
    pub fn led_at(&self, row: usize, col: usize) -> Option<usize> {
        let g = self.grid?;
        if row >= g.rows || col >= g.cols {
            return None;
        }
        let cell_idx = row.checked_mul(g.cols)?.checked_add(col)?;
        let idx = if let Some(map) = &self.matrix_map {
            (*map.get(cell_idx)?)?
        } else {
            cell_idx
        };
        (idx < self.leds).then_some(idx)
    }
}

/// Lease INTENT, as adapters state it. The kernel turns it into a concrete
/// `Lease` with a deadline — adapters never compute deadlines themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseSpec {
    /// Lives until explicitly released (config/base layers, connection-scoped
    /// claims that the adapter releases on disconnect).
    Pinned,
    /// Must be refreshed (heartbeat or content push) within this window or it
    /// auto-drops — the Chroma 15s model. Mandatory for anything session-shaped.
    Ttl(Duration),
}

/// The one surface adapters see. `&mut self` throughout (including reads) so
/// the channel-backed implementation stays trivial.
pub trait HostApi {
    /// Declare (or re-declare — idempotent, claims survive) a surface.
    fn declare(&mut self, info: SurfaceInfo);
    fn undeclare(&mut self, key: &str);
    /// Declare a surface owned by `owner`. Returns `false` if `owner` has been revoked.
    fn declare_owned(&mut self, owner: SourceId, info: SurfaceInfo) -> bool;
    /// Undeclare `key` only if `owner` currently owns it.
    fn undeclare_owned(&mut self, owner: SourceId, key: &str);
    /// Permanently revoke `owner`'s surface-declaration authority and undeclare all its surfaces.
    fn revoke_surface_owner(&mut self, owner: SourceId);
    /// Enumerate declared surfaces, stable order (declaration order).
    fn surfaces(&mut self) -> Vec<SurfaceInfo>;
    /// Issue a fresh, process-unique source id for an adapter session.
    fn next_source(&mut self) -> SourceId;
    fn claim(
        &mut self,
        surface: &str,
        owner: SourceId,
        priority: i32,
        lease: LeaseSpec,
        content: Content,
        now: Instant,
    ) -> Option<LayerId>;
    /// Replace a layer's pixels; counts as liveness. `false` = layer gone
    /// (lease lapsed and was swept) — the adapter must re-claim.
    fn set_content(&mut self, id: LayerId, content: Content, now: Instant) -> bool;
    fn refresh(&mut self, id: LayerId, now: Instant) -> bool;
    fn release(&mut self, id: LayerId);
    fn release_owner(&mut self, owner: SourceId);
    fn resolve(&mut self, surface: &str, now: Instant) -> Option<Vec<Option<Rgb>>>;
    fn publish(&mut self, path: &str, value: Value);
    /// Give a source a human name ("Overwatch", "openrgb: hass") the moment the
    /// adapter learns it — what turns the GUI's ownership truth from "another
    /// app" into a NAME. Labels are advisory identity, never authority.
    fn label_source(&mut self, owner: SourceId, name: &str);
}

impl HostApi for crate::Kernel {
    fn declare(&mut self, info: SurfaceInfo) {
        self.arbiter.declare_surface(&info.key, info.leds);
        if let Some(existing) = self.infos.iter_mut().find(|i| i.key == info.key) {
            *existing = info;
        } else {
            self.infos.push(info);
        }
    }

    fn undeclare(&mut self, key: &str) {
        self.arbiter.undeclare_surface(key);
        self.infos.retain(|i| i.key != key);
        self.surface_owners.remove(key);
    }

    fn declare_owned(&mut self, owner: SourceId, info: SurfaceInfo) -> bool {
        if self.revoked_surface_owners.contains(&owner) {
            return false;
        }
        self.surface_owners.insert(info.key.clone(), owner);
        self.declare(info);
        true
    }

    fn undeclare_owned(&mut self, owner: SourceId, key: &str) {
        if self.surface_owners.get(key) == Some(&owner) {
            self.undeclare(key);
        }
    }

    fn revoke_surface_owner(&mut self, owner: SourceId) {
        self.revoked_surface_owners.insert(owner);
        let owned: Vec<String> = self
            .surface_owners
            .iter()
            .filter(|&(_, &o)| o == owner)
            .map(|(k, _)| k.clone())
            .collect();
        for key in owned {
            self.undeclare(&key);
        }
    }

    fn surfaces(&mut self) -> Vec<SurfaceInfo> {
        self.infos.clone()
    }

    fn next_source(&mut self) -> SourceId {
        let id = SourceId(self.next_source);
        self.next_source += 1;
        id
    }

    fn claim(
        &mut self,
        surface: &str,
        owner: SourceId,
        priority: i32,
        lease: LeaseSpec,
        content: Content,
        now: Instant,
    ) -> Option<LayerId> {
        let lease = match lease {
            LeaseSpec::Pinned => crate::arbiter::Lease::Pinned,
            LeaseSpec::Ttl(ttl) => crate::arbiter::Lease::heartbeat(ttl, now),
        };
        self.arbiter.claim(surface, owner, priority, lease, content)
    }

    fn set_content(&mut self, id: LayerId, content: Content, now: Instant) -> bool {
        self.arbiter.set_content(id, content, now)
    }

    fn refresh(&mut self, id: LayerId, now: Instant) -> bool {
        self.arbiter.refresh(id, now)
    }

    fn release(&mut self, id: LayerId) {
        let _ = self.arbiter.release(id);
    }

    fn release_owner(&mut self, owner: SourceId) {
        let _ = self.arbiter.release_owner(owner);
        // A released source is gone for good (ids are monotonic, never reused),
        // so drop its advisory label too — otherwise long connect/disconnect
        // churn leaks names into `labels` forever.
        self.labels.remove(&owner);
    }

    fn resolve(&mut self, surface: &str, now: Instant) -> Option<Vec<Option<Rgb>>> {
        self.arbiter.resolve(surface, now)
    }

    fn publish(&mut self, path: &str, value: Value) {
        self.bus.publish(path, value);
    }

    fn label_source(&mut self, owner: SourceId, name: &str) {
        self.labels.insert(owner, name.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arbiter::band;
    use crate::Kernel;

    #[test]
    fn kernel_issues_unique_sources_and_zero_is_reserved() {
        let mut k = Kernel::new();
        let a = k.next_source();
        let b = k.next_source();
        assert_ne!(a, b);
        // SourceId(0) is never issued — next_source starts at 1.
        assert_ne!(a, SourceId(0));
        assert_ne!(b, SourceId(0));
    }

    #[test]
    fn releasing_an_owner_prunes_its_label() {
        use crate::arbiter::{Content, Rgb};
        use std::time::Instant;
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 1, 1));
        let o = k.next_source();
        k.label_source(o, "Overwatch");
        k.claim("kbd", o, band::SESSION, LeaseSpec::Pinned, Content::Fill(Rgb(1, 1, 1)), Instant::now());
        assert_eq!(k.label_of(o), Some("Overwatch"));
        // Disconnect: the label must be pruned with the claims — no unbounded
        // growth across connect/disconnect churn (ids are never reused).
        k.release_owner(o);
        assert_eq!(k.label_of(o), None, "label pruned on owner release");
    }

    #[test]
    fn redeclare_updates_metadata_without_duplicating() {
        let mut k = Kernel::new();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 6, 22));
        k.declare(SurfaceInfo::grid("kbd", "Board v2", SurfaceKind::Keyboard, 6, 22));
        let s = k.surfaces();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].name, "Board v2");
        assert_eq!(s[0].leds, 132);
    }

    #[test]
    fn ttl_spec_becomes_a_real_expiring_lease() {
        use std::time::{Duration, Instant};
        let mut k = Kernel::new();
        let now = Instant::now();
        k.declare(SurfaceInfo::grid("kbd", "Board", SurfaceKind::Keyboard, 1, 2));
        let owner = k.next_source();
        k.claim(
            "kbd",
            owner,
            band::SESSION,
            LeaseSpec::Ttl(Duration::from_secs(15)),
            Content::Fill(Rgb(1, 2, 3)),
            now,
        )
        .unwrap();
        assert!(k.resolve("kbd", now).unwrap()[0].is_some());
        assert!(k.resolve("kbd", now + Duration::from_secs(16)).unwrap()[0].is_none());
    }

    #[test]
    fn undeclare_drops_surface_info_and_layers() {
        use crate::arbiter::{Content, Rgb};
        use std::time::Instant;
        let mut k = Kernel::new();
        let now = Instant::now();
        k.declare(SurfaceInfo::grid("openrgb-remote:0:dev", "Remote", SurfaceKind::Keyboard, 2, 3));
        let owner = k.next_source();
        assert!(k
            .claim(
                "openrgb-remote:0:dev",
                owner,
                band::SESSION,
                LeaseSpec::Pinned,
                Content::Fill(Rgb(5, 6, 7)),
                now,
            )
            .is_some());
        assert_eq!(k.surfaces().len(), 1);

        k.undeclare("openrgb-remote:0:dev");
        assert!(k.surfaces().is_empty());
        assert!(k.resolve("openrgb-remote:0:dev", now).is_none());
        assert!(k
            .claim(
                "openrgb-remote:0:dev",
                owner,
                band::SESSION,
                LeaseSpec::Pinned,
                Content::Fill(Rgb(1, 2, 3)),
                now,
            )
            .is_none());
    }

    #[test]
    fn owned_surface_lifecycle_guards_cross_owner_undeclare_and_revocation() {
        let mut k = Kernel::new();
        let owner_a = k.next_source();
        let owner_b = k.next_source();
        let info = SurfaceInfo::grid("openrgb-remote:0:dev", "Remote", SurfaceKind::Keyboard, 2, 2);
        assert!(k.declare_owned(owner_a, info.clone()));
        // Wrong owner cannot undeclare owner_a's surface.
        k.undeclare_owned(owner_b, "openrgb-remote:0:dev");
        assert_eq!(k.surfaces().len(), 1);
        // Revoking owner_a removes its surface and blocks late re-declarations.
        k.revoke_surface_owner(owner_a);
        assert!(k.surfaces().is_empty());
        assert!(!k.declare_owned(owner_a, info));
        assert!(k.surfaces().is_empty());
    }

    #[test]
    fn surface_info_led_at_respects_sparse_matrix_map() {
        let info = SurfaceInfo {
            key: "sparse".into(),
            name: "Sparse".into(),
            kind: SurfaceKind::Keyboard,
            leds: 3,
            grid: Some(Grid { rows: 2, cols: 2 }),
            matrix_map: Some(vec![Some(2), None, Some(0), Some(9)]),
        };
        assert_eq!(info.led_at(0, 0), Some(2));
        assert_eq!(info.led_at(0, 1), None);
        assert_eq!(info.led_at(1, 0), Some(0));
        assert_eq!(info.led_at(1, 1), None, "out-of-range LED index filtered");
        assert_eq!(info.led_at(2, 0), None);
    }
}
