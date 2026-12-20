// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Host-side FEEL INTENT — the durable record of what the user last APPLIED to a device
//! (active DPI + the DPI stage cycle + LOD), keyed per physical unit with legacy pid fallback.
//!
//! Why this exists: the wake-reconcile used to treat the DEVICE'S persisted varstore plane as
//! "the user's intent". Live incident 2026-07-23 disproved that: the Naga's unmapped
//! onboard-PROFILE flash (class 0x05) restored the FACTORY stage table into BOTH varstore
//! planes, so the reconcile faithfully re-enforced 400/800/1600/3200/6400 against the user —
//! the device can corrupt its own "persisted truth", so the device can never be the sole
//! authority on what the user wanted. This file is the authority: written atomically under an OS
//! advisory file lock (`feel-intent.toml` + `.feel-intent.lock` in the run root) and read by every
//! reassert path (wake, DPI-announce, startup). Loads are failure-tolerant (one malformed record is
//! salvaged rather than costing sibling devices).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

/// Durable sensor lift-off distance intent captured on verified writes and restored after
/// sleep/battery swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LodIntent {
    Symmetric { level: u8 },
    Asymmetric { lift: u8, landing: u8 },
}

/// The recorded feel intent for one device (pid).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeelIntent {
    /// Active DPI as (x, y), if the user ever applied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpi: Option<(u16, u16)>,
    /// The DPI stage cycle (X values, symmetric), empty = never applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stages: Vec<u16>,
    /// Active stage index, 0-based, meaningful only when `stages` is non-empty.
    #[serde(default)]
    pub active: u8,
    /// Sensor lift-off distance intent (symmetric level 0..=2 or asymmetric lift/landing pair).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lod: Option<LodIntent>,
}

impl FeelIntent {
    /// True when nothing has ever been recorded — a reassert must then fall back to
    /// device-derived truth (or do nothing), never invent values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.dpi.is_none() && self.stages.is_empty() && self.lod.is_none()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct FileShape {
    /// pid (lowercase hex, e.g. "00a8") -> intent (legacy / single-unit fallback).
    #[serde(default)]
    devices: BTreeMap<String, FeelIntent>,
    /// Physical unit key ("{pid:04x}:{unit}") -> intent, keeping twin devices independent.
    #[serde(default)]
    units: BTreeMap<String, FeelIntent>,
}

static LOCK: Mutex<()> = Mutex::new(());

fn path() -> PathBuf {
    crate::runroot::run_root().join("feel-intent.toml")
}

fn lock_path() -> PathBuf {
    crate::runroot::run_root().join(".feel-intent.lock")
}

fn with_lock<R>(f: impl FnOnce() -> R) -> R {
    let _in_proc = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let lp = lock_path();
    if let Some(parent) = lp.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file_guard = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lp)
        .ok()
        .and_then(|file| file.lock().ok().map(|()| file));
    let out = f();
    if let Some(file) = file_guard {
        let _ = file.unlock();
    }
    out
}

fn pid_key(pid: u16) -> String {
    format!("{pid:04x}")
}

fn unit_key(pid: u16, unit: &str) -> Option<String> {
    let trimmed = unit.trim();
    if trimmed.is_empty() || trimmed == format!("pid:{pid:04x}") {
        None
    } else {
        Some(format!("{pid:04x}:{trimmed}"))
    }
}

fn pid_has_any_unit(f: &FileShape, pid: u16) -> bool {
    let prefix = format!("{pid:04x}:");
    f.units.keys().any(|k| k.starts_with(&prefix))
}

fn pid_has_other_unit(f: &FileShape, pid: u16, uk: &str) -> bool {
    let prefix = format!("{pid:04x}:");
    f.units.keys().any(|k| k.starts_with(&prefix) && k != uk)
}

/// The recorded intents. Salvaged record-by-record across both `devices` and `units`: one
/// malformed entry is dropped (after backing up raw bytes) instead of wiping sibling records.
fn load_file() -> FileShape {
    let p = path();
    let Ok(raw) = std::fs::read_to_string(&p) else { return FileShape::default() };
    if let Ok(f) = toml::from_str::<FileShape>(&raw) {
        return f;
    }
    crate::salvage::backup_degraded_bytes(&p, raw.as_bytes());
    let mut f = FileShape::default();
    if let Ok(table) = toml::from_str::<toml::Table>(&raw) {
        if let Some(devices) = table.get("devices").and_then(|d| d.as_table()) {
            for (pid, intent) in devices {
                if let Ok(i) = intent.clone().try_into::<FeelIntent>() {
                    f.devices.insert(pid.clone(), i);
                }
            }
        }
        if let Some(units) = table.get("units").and_then(|d| d.as_table()) {
            for (uk, intent) in units {
                if let Ok(i) = intent.clone().try_into::<FeelIntent>() {
                    f.units.insert(uk.clone(), i);
                }
            }
        }
    }
    eprintln!(
        "neuron: {} had unreadable entries; kept {} device + {} unit record(s)",
        p.display(),
        f.devices.len(),
        f.units.len(),
    );
    f
}

fn save_file(f: &FileShape) -> anyhow::Result<()> {
    let s = toml::to_string_pretty(f)?;
    crate::salvage::atomic_write(&path(), s.as_bytes())?;
    Ok(())
}

fn apply_dpi_fields(e: &mut FeelIntent, x: u16, y: u16) {
    e.dpi = Some((x, y));
    if let Some(i) = e.stages.iter().position(|&s| s == x) {
        if let Ok(i) = u8::try_from(i) {
            e.active = i;
        }
    }
}

fn apply_stages_fields(e: &mut FeelIntent, stages: &[u16], active: u8) {
    e.stages = stages.to_vec();
    e.active = usize::from(active).min(stages.len().saturating_sub(1)) as u8;
    if let Some(&x) = stages.get(e.active as usize) {
        e.dpi = Some((x, x));
    }
}

/// The recorded intent for `pid` (device-level fallback), if any non-empty one exists.
#[must_use]
pub fn get(pid: u16) -> Option<FeelIntent> {
    with_lock(|| {
        let f = load_file();
        f.devices.get(&pid_key(pid)).filter(|i| !i.is_empty()).cloned()
    })
}

/// The recorded intent for `(pid, unit)`. Checks `units` first; only falls back to the legacy
/// `devices[pid]` record when no `units` entry exists for `pid` yet (so configured twins never
/// bleed into unconfigured siblings).
#[must_use]
pub fn get_unit(pid: u16, unit: &str) -> Option<FeelIntent> {
    with_lock(|| {
        let f = load_file();
        if let Some(uk) = unit_key(pid, unit) {
            if let Some(u) = f.units.get(&uk) {
                return (!u.is_empty()).then(|| u.clone());
            }
            if pid_has_any_unit(&f, pid) {
                return None;
            }
        }
        f.devices.get(&pid_key(pid)).filter(|i| !i.is_empty()).cloned()
    })
}

/// Field-scoped CAS token returned by [`begin_dpi_write`], ensuring a confirmed failure restores
/// ONLY the DPI/active fields written here if nobody else updated DPI concurrently, leaving
/// concurrent `lod` or `stages` edits intact.
#[derive(Clone, Debug)]
pub struct DpiWriteClaim {
    pid: u16,
    uk: Option<String>,
    written_dpi: (u16, u16),
    prev_unit_existed: bool,
    prev_unit_dpi: Option<(u16, u16)>,
    prev_unit_active: u8,
    updated_device: bool,
    prev_device_existed: bool,
    prev_device_dpi: Option<(u16, u16)>,
    prev_device_active: u8,
}

/// Record a DPI write claim for `(pid, unit)` before wire execution so cross-process `05 02`
/// attribution succeeds even if the announce races ahead of return; pair with [`rollback_dpi`] on
/// confirmed hardware refusal.
pub fn begin_dpi_write(pid: u16, unit: &str, x: u16, y: u16) -> anyhow::Result<DpiWriteClaim> {
    with_lock(|| {
        let mut f = load_file();
        let pk = pid_key(pid);
        let uk = unit_key(pid, unit);
        let mut claim = DpiWriteClaim {
            pid,
            uk: uk.clone(),
            written_dpi: (x, y),
            prev_unit_existed: false,
            prev_unit_dpi: None,
            prev_unit_active: 0,
            updated_device: false,
            prev_device_existed: f.devices.contains_key(&pk),
            prev_device_dpi: None,
            prev_device_active: 0,
        };
        if let Some(ref uk) = uk {
            let migrate = !f.units.contains_key(uk) && !pid_has_any_unit(&f, pid);
            let legacy_seed = if migrate { f.devices.get(&pk).cloned() } else { None };
            claim.prev_unit_existed = f.units.contains_key(uk);
            let e = f.units.entry(uk.clone()).or_insert_with(|| legacy_seed.unwrap_or_default());
            claim.prev_unit_dpi = e.dpi;
            claim.prev_unit_active = e.active;
            apply_dpi_fields(e, x, y);
            if !pid_has_other_unit(&f, pid, uk) {
                claim.updated_device = true;
                let de = f.devices.entry(pk).or_default();
                claim.prev_device_dpi = de.dpi;
                claim.prev_device_active = de.active;
                apply_dpi_fields(de, x, y);
            }
        } else {
            claim.updated_device = true;
            let de = f.devices.entry(pk).or_default();
            claim.prev_device_dpi = de.dpi;
            claim.prev_device_active = de.active;
            apply_dpi_fields(de, x, y);
        }
        save_file(&f)?;
        Ok(claim)
    })
}

/// Undo a [`begin_dpi_write`] claim strictly on DPI/active fields when unchanged since claim.
pub fn rollback_dpi(claim: DpiWriteClaim) -> anyhow::Result<()> {
    with_lock(|| {
        let mut f = load_file();
        if let Some(uk) = claim.uk {
            if let Some(e) = f.units.get_mut(&uk) {
                if e.dpi == Some(claim.written_dpi) {
                    e.dpi = claim.prev_unit_dpi;
                    e.active = claim.prev_unit_active;
                    if !claim.prev_unit_existed && e.is_empty() {
                        f.units.remove(&uk);
                    }
                }
            }
        }
        if claim.updated_device {
            let pk = pid_key(claim.pid);
            if let Some(de) = f.devices.get_mut(&pk) {
                if de.dpi == Some(claim.written_dpi) {
                    de.dpi = claim.prev_device_dpi;
                    de.active = claim.prev_device_active;
                    if !claim.prev_device_existed && de.is_empty() {
                        f.devices.remove(&pk);
                    }
                }
            }
        }
        save_file(&f)
    })
}

/// Field-scoped CAS token returned by [`begin_stages_write`].
#[derive(Clone, Debug)]
pub struct StagesWriteClaim {
    pid: u16,
    uk: Option<String>,
    written_stages: Vec<u16>,
    written_active: u8,
    prev_unit_existed: bool,
    prev_unit_stages: Vec<u16>,
    prev_unit_active: u8,
    prev_unit_dpi: Option<(u16, u16)>,
    updated_device: bool,
    prev_device_existed: bool,
    prev_device_stages: Vec<u16>,
    prev_device_active: u8,
    prev_device_dpi: Option<(u16, u16)>,
}

/// Record a stage-table write claim before wire execution; pair with [`rollback_stages`] on
/// confirmed hardware refusal.
pub fn begin_stages_write(
    pid: u16,
    unit: &str,
    stages: &[u16],
    active: u8,
) -> anyhow::Result<StagesWriteClaim> {
    with_lock(|| {
        let mut f = load_file();
        let pk = pid_key(pid);
        let uk = unit_key(pid, unit);
        let clamped_active = usize::from(active).min(stages.len().saturating_sub(1)) as u8;
        let mut claim = StagesWriteClaim {
            pid,
            uk: uk.clone(),
            written_stages: stages.to_vec(),
            written_active: clamped_active,
            prev_unit_existed: false,
            prev_unit_stages: Vec::new(),
            prev_unit_active: 0,
            prev_unit_dpi: None,
            updated_device: false,
            prev_device_existed: f.devices.contains_key(&pk),
            prev_device_stages: Vec::new(),
            prev_device_active: 0,
            prev_device_dpi: None,
        };
        if let Some(ref uk) = uk {
            let migrate = !f.units.contains_key(uk) && !pid_has_any_unit(&f, pid);
            let legacy_seed = if migrate { f.devices.get(&pk).cloned() } else { None };
            claim.prev_unit_existed = f.units.contains_key(uk);
            let e = f.units.entry(uk.clone()).or_insert_with(|| legacy_seed.unwrap_or_default());
            claim.prev_unit_stages = e.stages.clone();
            claim.prev_unit_active = e.active;
            claim.prev_unit_dpi = e.dpi;
            apply_stages_fields(e, stages, clamped_active);
            if !pid_has_other_unit(&f, pid, uk) {
                claim.updated_device = true;
                let de = f.devices.entry(pk).or_default();
                claim.prev_device_stages = de.stages.clone();
                claim.prev_device_active = de.active;
                claim.prev_device_dpi = de.dpi;
                apply_stages_fields(de, stages, clamped_active);
            }
        } else {
            claim.updated_device = true;
            let de = f.devices.entry(pk).or_default();
            claim.prev_device_stages = de.stages.clone();
            claim.prev_device_active = de.active;
            claim.prev_device_dpi = de.dpi;
            apply_stages_fields(de, stages, clamped_active);
        }
        save_file(&f)?;
        Ok(claim)
    })
}

/// Undo a [`begin_stages_write`] claim strictly on stages/active/dpi fields when unchanged.
pub fn rollback_stages(claim: StagesWriteClaim) -> anyhow::Result<()> {
    with_lock(|| {
        let mut f = load_file();
        if let Some(uk) = claim.uk {
            if let Some(e) = f.units.get_mut(&uk) {
                if e.stages == claim.written_stages && e.active == claim.written_active {
                    e.stages = claim.prev_unit_stages;
                    e.active = claim.prev_unit_active;
                    e.dpi = claim.prev_unit_dpi;
                    if !claim.prev_unit_existed && e.is_empty() {
                        f.units.remove(&uk);
                    }
                }
            }
        }
        if claim.updated_device {
            let pk = pid_key(claim.pid);
            if let Some(de) = f.devices.get_mut(&pk) {
                if de.stages == claim.written_stages && de.active == claim.written_active {
                    de.stages = claim.prev_device_stages;
                    de.active = claim.prev_device_active;
                    de.dpi = claim.prev_device_dpi;
                    if !claim.prev_device_existed && de.is_empty() {
                        f.devices.remove(&pk);
                    }
                }
            }
        }
        save_file(&f)
    })
}

/// Record a proven-landed active-DPI apply for `(pid, unit)`.
pub fn record_dpi_unit(pid: u16, unit: &str, x: u16, y: u16) -> anyhow::Result<()> {
    begin_dpi_write(pid, unit, x, y).map(|_| ())
}

/// Record a proven-landed active-DPI apply. Merges into the pid's record (stage list is kept).
/// Best-effort persistence: a failed disk write is returned but callers treat it as a log-line,
/// never as a failed device apply (the device write already succeeded).
pub fn record_dpi(pid: u16, x: u16, y: u16) -> anyhow::Result<()> {
    record_dpi_unit(pid, "", x, y)
}

/// Record a proven-landed stage-table apply for `(pid, unit)`.
pub fn record_stages_unit(pid: u16, unit: &str, stages: &[u16], active: u8) -> anyhow::Result<()> {
    begin_stages_write(pid, unit, stages, active).map(|_| ())
}

/// Record a proven-landed stage-table apply (the cycle + active index, 0-based).
pub fn record_stages(pid: u16, stages: &[u16], active: u8) -> anyhow::Result<()> {
    record_stages_unit(pid, "", stages, active)
}

/// Record a proven-landed sensor lift-off distance setting for `(pid, unit)`.
pub fn record_lod_unit(pid: u16, unit: &str, lod: LodIntent) -> anyhow::Result<()> {
    with_lock(|| {
        let mut f = load_file();
        let pk = pid_key(pid);
        if let Some(uk) = unit_key(pid, unit) {
            let migrate = !f.units.contains_key(&uk) && !pid_has_any_unit(&f, pid);
            let legacy_seed = if migrate { f.devices.get(&pk).cloned() } else { None };
            let e = f.units.entry(uk.clone()).or_insert_with(|| legacy_seed.unwrap_or_default());
            e.lod = Some(lod);
            if !pid_has_other_unit(&f, pid, &uk) {
                f.devices.entry(pk).or_default().lod = Some(lod);
            }
        } else {
            f.devices.entry(pk).or_default().lod = Some(lod);
        }
        save_file(&f)
    })
}

/// Record a proven-landed sensor lift-off distance setting.
pub fn record_lod(pid: u16, lod: LodIntent) -> anyhow::Result<()> {
    record_lod_unit(pid, "", lod)
}

/// This pid's record exactly as stored, empty or not — kept for unit tests and inspection.
#[must_use]
pub fn snapshot(pid: u16) -> Option<FeelIntent> {
    with_lock(|| load_file().devices.get(&pid_key(pid)).cloned())
}

/// Forget a device's record (including any unit entries for `pid`).
pub fn clear(pid: u16) -> anyhow::Result<()> {
    with_lock(|| {
        let mut f = load_file();
        f.devices.remove(&pid_key(pid));
        let prefix = format!("{pid:04x}:");
        f.units.retain(|k, _| !k.starts_with(&prefix));
        save_file(&f)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_roundtrips_through_toml() {
        let mut f = FileShape::default();
        f.devices.insert(
            "00a8".into(),
            FeelIntent { dpi: Some((800, 800)), stages: vec![800, 30000], active: 0, lod: Some(LodIntent::Symmetric { level: 2 }) },
        );
        let s = toml::to_string_pretty(&f).unwrap();
        let back: FileShape = toml::from_str(&s).unwrap();
        assert_eq!(back.devices["00a8"].stages, vec![800, 30000]);
        assert_eq!(back.devices["00a8"].dpi, Some((800, 800)));
        assert_eq!(back.devices["00a8"].lod, Some(LodIntent::Symmetric { level: 2 }));
    }

    #[test]
    fn lod_intent_roundtrips_and_counts_as_non_empty() {
        let _r = crate::authoring::test_run_root();
        let _ = clear(0x00B9);
        record_lod(0x00B9, LodIntent::Symmetric { level: 1 }).unwrap();
        let loaded = get(0x00B9).unwrap();
        assert!(!loaded.is_empty());
        assert_eq!(loaded.lod, Some(LodIntent::Symmetric { level: 1 }));
        record_lod(0x00B9, LodIntent::Asymmetric { lift: 10, landing: 4 }).unwrap();
        assert_eq!(
            get(0x00B9).unwrap().lod,
            Some(LodIntent::Asymmetric { lift: 10, landing: 4 })
        );
        let _ = clear(0x00B9);
    }

    #[test]
    fn corrupt_file_reads_as_empty_not_a_crash() {
        let f: FileShape = toml::from_str("devices = 3").unwrap_or_default();
        assert_eq!(f.devices.len(), 0);
    }

    #[test]
    fn one_bad_device_record_keeps_the_others() {
        let _r = crate::authoring::test_run_root();
        std::fs::write(
            path(),
            "[devices.00a8]\ndpi = [800, 800]\nstages = [800, 1600]\nactive = 1\n\n[devices.0099]\ndpi = \"fast\"\n",
        )
        .unwrap();
        let f = load_file();
        assert_eq!(f.devices.len(), 1);
        assert_eq!(f.devices["00a8"].stages, vec![800, 1600]);
    }

    #[test]
    fn empty_intent_is_reported_empty() {
        assert!(FeelIntent::default().is_empty());
        assert_ne!(FeelIntent { dpi: Some((800, 800)), ..Default::default() }, FeelIntent::default());
    }

    #[test]
    fn unit_records_isolate_twins_and_cas_rollback_preserves_concurrent_lod() {
        let _r = crate::authoring::test_run_root();
        const PID: u16 = 0xFE11;
        let _ = clear(PID);

        record_dpi_unit(PID, "unit-a", 800, 800).unwrap();
        record_lod_unit(PID, "unit-a", LodIntent::Symmetric { level: 2 }).unwrap();
        record_dpi_unit(PID, "unit-b", 3200, 3200).unwrap();

        assert_eq!(get_unit(PID, "unit-a").and_then(|i| i.dpi), Some((800, 800)));
        assert_eq!(get_unit(PID, "unit-b").and_then(|i| i.dpi), Some((3200, 3200)));
        assert_eq!(get_unit(PID, "unit-c"), None, "configured units must not bleed into a third unconfigured twin");

        // Concurrent LOD write lands while a DPI claim is in flight; CAS rollback restores DPI without erasing LOD.
        let claim = begin_dpi_write(PID, "unit-a", 1600, 1600).unwrap();
        record_lod_unit(PID, "unit-a", LodIntent::Asymmetric { lift: 12, landing: 4 }).unwrap();
        rollback_dpi(claim).unwrap();
        let after = get_unit(PID, "unit-a").unwrap();
        assert_eq!(after.dpi, Some((800, 800)));
        assert_eq!(after.lod, Some(LodIntent::Asymmetric { lift: 12, landing: 4 }));

        // If another DPI write overtook our claim, stale rollback must not overwrite the newer DPI.
        let stale = begin_dpi_write(PID, "unit-a", 2400, 2400).unwrap();
        record_dpi_unit(PID, "unit-a", 4000, 4000).unwrap();
        rollback_dpi(stale).unwrap();
        assert_eq!(get_unit(PID, "unit-a").and_then(|i| i.dpi), Some((4000, 4000)));

        let _ = clear(PID);
    }
}
