// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! The updater's own record, `update/state.json` in the run root: the conditional-request tag,
//! the last release seen, the check schedule, a dismissal, and an install handed off but not yet
//! confirmed by the next launch.

use super::client::LatestRelease;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dismissal {
    pub version: String,
    pub at: u64,
}

/// An install handed to Setup or the update script. The next launch compares its own version
/// with `to` to learn whether it took.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub from: String,
    pub to: String,
    pub started: u64,
    /// Where the handoff writes its exit code, when it can.
    #[serde(default)]
    pub outcome: String,
    /// The installer uses a per-attempt lease to keep an early launch from clearing this record.
    #[serde(default)]
    pub leased: bool,
    /// The target's probation becomes active only when the target launches.
    #[serde(default)]
    pub next_probation: Option<Probation>,
    /// Contents of paths a chained install could replace, before the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_baseline: Option<std::collections::BTreeMap<String, Option<String>>>,
    #[serde(default)]
    pub baseline_whole_tree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<PathBuf>,
}

impl Pending {
    pub fn matches_install_dir(&self, dir: &Path) -> bool {
        matches_directory(self.install_dir.as_deref(), dir)
    }
}

pub(super) fn matches_directory(expected: Option<&Path>, dir: &Path) -> bool {
    expected.is_none_or(|expected| std::fs::canonicalize(dir).is_ok_and(|actual| actual == expected))
}

/// A freshly installed version that has not yet run long enough to count as healthy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probation {
    pub version: String,
    pub previous: String,
    /// The kept copy of `previous`'s program files.
    pub kept: String,
    /// Launches of `version` that have not exited cleanly or proved themselves.
    pub starts: u32,
    /// Identifies the restore work directory across retries.
    #[serde(default)]
    pub restore: Option<u128>,
    /// The version that was still running when a chained install partially applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<PathBuf>,
    /// Package files absent before the update, with their installed SHA-256.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub introduced: std::collections::BTreeMap<String, String>,
}

/// A version that failed probation and was replaced by the one before it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolledBack {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub crash_log: String,
    #[serde(default)]
    pub kept: String,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub release: Option<LatestRelease>,
    #[serde(default)]
    pub last_check: Option<u64>,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub retry_at: Option<u64>,
    #[serde(default)]
    pub dismissed: Option<Dismissal>,
    /// The newest version already announced with a notification.
    #[serde(default)]
    pub announced: Option<String>,
    #[serde(default)]
    pub pending: Option<Pending>,
    /// A version whose bundled notes still wait to be offered after an update landed.
    #[serde(default)]
    pub fresh_install: Option<String>,
    /// The landed version whose notes already opened by themselves, once.
    #[serde(default)]
    pub greeted: Option<String>,
    #[serde(default)]
    pub probation: Option<Probation>,
    #[serde(default)]
    pub rolled_back: Option<RolledBack>,
    /// A version that rolled back; never offered again, only newer ones are.
    #[serde(default)]
    pub skip: Option<String>,
}

pub fn dir(run_root: &Path) -> PathBuf {
    run_root.join("update")
}

/// What the running app's updater shows right now, `update/live.json`: written by the app on every
/// change so `neuron update` can read it without asking.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Live {
    /// "" · "available" · "downloading" · "ready" · "installing" · "error" · "updated" · "rolled-back"
    pub phase: String,
    /// The incoming (or just-installed) version, without the "v".
    pub version: String,
    /// 0..1 while downloading.
    pub progress: f32,
    pub error: String,
    /// The SYSTEM line: "v0.1.8 available", "v0.1.7 · up to date", or why this copy does not update.
    pub status: String,
    pub checking: bool,
    /// This copy updates itself at all.
    pub enabled: bool,
    /// The state shown is a preview (`neuron update preview`), not a real release.
    pub preview: bool,
    /// When this was written, unix milliseconds: fine enough that a view written before a request
    /// is never taken for its answer.
    pub at_ms: u64,
}

impl Live {
    pub fn path(run_root: &Path) -> PathBuf {
        dir(run_root).join("live.json")
    }

    pub fn load(run_root: &Path) -> Option<Self> {
        std::fs::read(Self::path(run_root)).ok().and_then(|b| serde_json::from_slice(&b).ok())
    }

    pub fn save(&self, run_root: &Path) -> std::io::Result<()> {
        let path = Self::path(run_root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::salvage::atomic_write(&path, &body)
    }
}

impl State {
    pub fn path(run_root: &Path) -> PathBuf {
        dir(run_root).join("state.json")
    }

    /// Never fails: a missing or unreadable record is a fresh one.
    pub fn load(run_root: &Path) -> Self {
        std::fs::read(Self::path(run_root)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub(super) fn save(&self, run_root: &Path) -> std::io::Result<()> {
        let path = Self::path(run_root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::salvage::atomic_write(&path, &body)
    }

    /// Read and change the latest record under the same cross-process lock as rollback.
    /// A prepared rollback owns the record until the helper commits or the launch guard retries.
    pub fn edit<T, E>(run_root: &Path, edit: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<(T, Self), E>
    where E: From<io::Error> {
        let start = Instant::now();
        let _lock = loop {
            match try_lock(run_root) {
                Ok(lock) => break lock,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < Duration::from_secs(2) =>
                    std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(e.into()),
            }
        };
        let mut latest = Self::load(run_root);
        if latest.probation.as_ref().is_some_and(|p| p.restore.is_some()) {
            return Err(io::Error::other("a rollback is pending").into());
        }
        let before = latest.clone();
        let result = edit(&mut latest)?;
        if latest != before {
            latest.save(run_root)?;
        }
        Ok((result, latest))
    }

    /// Publish a check only if no other check has changed the cache during the request.
    pub fn merge_check(&mut self, before: &Self, checked: &Self) {
        if self.etag == before.etag && self.release == before.release && self.last_check == before.last_check
            && self.failures == before.failures && self.retry_at == before.retry_at
        {
            self.etag.clone_from(&checked.etag);
            self.release.clone_from(&checked.release);
            self.last_check = checked.last_check;
            self.failures = checked.failures;
            self.retry_at = checked.retry_at;
        }
    }
}

pub(super) fn try_lock(run_root: &Path) -> io::Result<std::fs::File> {
    let work = dir(run_root).join("restore");
    std::fs::create_dir_all(&work)?;
    try_lock_file(&work.join("restore.lock"))
}

pub(super) fn try_lock_file(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) => {
            #[cfg(windows)]
            if error.raw_os_error() == Some(32) {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, error));
            }
            return Err(error);
        }
    };
    #[cfg(not(windows))]
    file.try_lock().map_err(io::Error::from)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_garbage() {
        let root = std::env::temp_dir().join(format!("neuron-update-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(State::load(&root), State::default());
        let s = State { etag: Some("\"abc\"".into()), failures: 2, pending: Some(Pending { from: "0.1.7".into(), to: "0.1.8".into(), started: 5, ..Pending::default() }), ..State::default() };
        s.save(&root).unwrap();
        assert_eq!(State::load(&root), s);
        std::fs::write(State::path(&root), b"{not json").unwrap();
        assert_eq!(State::load(&root), State::default());
        assert_eq!(Live::load(&root), None);
        let live = Live { phase: "downloading".into(), version: "0.1.8".into(), progress: 0.5, enabled: true, at_ms: 9, ..Live::default() };
        live.save(&root).unwrap();
        assert_eq!(Live::load(&root), Some(live));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_late_check_preserves_the_newer_check_and_install_record() {
        let root = std::env::temp_dir().join(format!("neuron-update-check-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let slow_before = State::load(&root);
        let mut slow = slow_before.clone();
        slow.last_check = Some(10);
        slow.etag = Some("slow".into());
        let pending = Pending { from: "1.0.0".into(), to: "2.0.0".into(), ..Pending::default() };
        let (_, after) = State::edit(&root, |st| -> io::Result<_> {
            st.pending = Some(pending.clone());
            st.greeted = Some("1.0.0".into());
            Ok(())
        }).unwrap();
        let mut fast = after.clone();
        fast.last_check = Some(11);
        fast.etag = Some("fast".into());
        State::edit(&root, |st| -> io::Result<_> { st.merge_check(&after, &fast); Ok(()) }).unwrap();
        State::edit(&root, |st| -> io::Result<_> { st.merge_check(&slow_before, &slow); Ok(()) }).unwrap();
        let latest = State::load(&root);
        assert_eq!(latest.last_check, Some(11));
        assert_eq!(latest.etag.as_deref(), Some("fast"));
        assert_eq!(latest.pending, Some(pending));
        assert_eq!(latest.greeted.as_deref(), Some("1.0.0"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
