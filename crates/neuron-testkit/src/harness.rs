// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo Research Components Exception 1.0.
// See ../../../LICENSE.md.

//! Shared headless test-environment primitives.
//!
//! Bundles the recurring RAII guards required for hermetic, hardware-free tests across the
//! workspace:
//! - [`IsolatedRunRoot`] pins `neuron::runroot::RunDirPin` to a unique temporary directory and
//!   removes it on drop while the pin is still held.
//! - [`HeadlessEnv`] serializes tests that install a process-wide mock/replay [`Backend`],
//!   denies real hardware I/O by default, optionally pins an [`IsolatedRunRoot`], and uninstalls
//!   the backend on drop.
//! - [`hid_device_info`] builds a [`HidDeviceInfo`] with sensible defaults so tests specify only
//!   the fields relevant to the behavior under test.

use anyhow::Result;
use neuron::{
    runroot::RunDirPin,
    transport::{self, Backend, BackendGuard, DevicePath, HidDeviceInfo},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, MutexGuard, PoisonError,
    },
    time::{SystemTime, UNIX_EPOCH},
};

static ROOT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A private temporary run-root directory pinned for the lifetime of the guard.
///
/// The directory is removed before `RunDirPin` drops, guaranteeing no test leaks files into a
/// caller's real `%APPDATA%` / `$XDG_CONFIG_HOME` or collides with a parallel test.
pub struct IsolatedRunRoot {
    path: PathBuf,
    _pin: RunDirPin,
}

impl IsolatedRunRoot {
    /// Creates a uniquely named temporary directory under `std::env::temp_dir()` and pins
    /// `neuron::runroot` to it.
    pub fn new(tag: &str) -> Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = ROOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let safe_tag: String = tag
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        let path = std::env::temp_dir().join(format!(
            "neuron_test_{safe_tag}_{}_{nonce}_{seq}",
            std::process::id()
        ));
        std::fs::create_dir(&path)?;
        let pin = RunDirPin::to(&path);
        Ok(Self { path, _pin: pin })
    }

    /// Returns the pinned temporary directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedRunRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Hermetic headless environment combining transport serialization, deny-by-default hardware
/// isolation, an optional installed [`Backend`], and an [`IsolatedRunRoot`].
pub struct HeadlessEnv {
    _backend_guard: Option<BackendGuard>,
    _root: IsolatedRunRoot,
    _deny: BackendGuard,
    _serial: MutexGuard<'static, ()>,
}

impl HeadlessEnv {
    /// Creates a hermetic environment with hardware denied and an isolated run root.
    pub fn new(tag: &str) -> Result<Self> {
        let serial = transport::mock::test_lock()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let deny = transport::deny_hardware();
        let root = IsolatedRunRoot::new(tag)?;
        Ok(Self {
            _backend_guard: None,
            _root: root,
            _deny: deny,
            _serial: serial,
        })
    }

    /// Creates a hermetic environment with `backend` installed as the process transport backend.
    pub fn with_backend(tag: &str, backend: Arc<dyn Backend>) -> Result<Self> {
        let mut env = Self::new(tag)?;
        env._backend_guard = Some(transport::install_backend(backend));
        Ok(env)
    }

    /// Returns the isolated run-root directory path.
    #[must_use]
    pub fn run_root(&self) -> &Path {
        self._root.path()
    }
}

/// Concise builder for a [`HidDeviceInfo`] fixture so tests only specify meaningful protocol
/// attributes instead of repeating 15-field struct literals.
#[must_use]
pub fn hid_device_info(
    vid: u16,
    pid: u16,
    usage_page: u16,
    usage: u16,
    path: DevicePath,
) -> HidDeviceInfo {
    HidDeviceInfo {
        vid,
        pid,
        usage_page,
        usage,
        feature_len: 0,
        input_len: 0,
        output_len: 0,
        input_reports: BTreeMap::new(),
        output_reports: BTreeMap::new(),
        feature_reports: BTreeMap::new(),
        path,
        product: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_env_isolates_run_root_and_cleans_up_on_drop() {
        let root_path = {
            let env = HeadlessEnv::new("harness_check").expect("HeadlessEnv::new");
            let p = env.run_root().to_path_buf();
            assert!(p.is_dir(), "isolated run root must exist while env is live");
            assert_eq!(neuron::runroot::run_root(), p);
            p
        };
        assert!(!root_path.exists(), "isolated run root must be removed on drop");
    }
}

/// Deterministic fault-injecting [`neuron::transport::Transport`] wrapper for compositional
/// failure-mode testing (mid-command disconnect, truncated read, corrupt echo, wire counting).
pub struct FaultyTransport {
    inner: Box<dyn neuron::transport::Transport>,
    disconnected: std::sync::atomic::AtomicBool,
    truncate_reads: std::sync::atomic::AtomicBool,
    corrupt_echo: std::sync::atomic::AtomicBool,
    writes_seen: std::sync::atomic::AtomicUsize,
}

impl FaultyTransport {
    #[must_use]
    pub fn wrap(inner: Box<dyn neuron::transport::Transport>) -> Self {
        Self {
            inner,
            disconnected: std::sync::atomic::AtomicBool::new(false),
            truncate_reads: std::sync::atomic::AtomicBool::new(false),
            corrupt_echo: std::sync::atomic::AtomicBool::new(false),
            writes_seen: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn set_disconnected(&self, v: bool) {
        self.disconnected.store(v, Ordering::Release);
    }

    pub fn set_truncate_reads(&self, v: bool) {
        self.truncate_reads.store(v, Ordering::Release);
    }

    pub fn set_corrupt_echo(&self, v: bool) {
        self.corrupt_echo.store(v, Ordering::Release);
    }

    #[must_use]
    pub fn writes_seen(&self) -> usize {
        self.writes_seen.load(Ordering::Acquire)
    }
}

impl neuron::transport::Transport for FaultyTransport {
    fn set_feature(&self, buf: &[u8]) -> Result<()> {
        self.writes_seen.fetch_add(1, Ordering::AcqRel);
        if self.disconnected.load(Ordering::Acquire) {
            anyhow::bail!("injected ENODEV: device disconnected mid-command");
        }
        self.inner.set_feature(buf)
    }

    fn get_feature(&self, buf: &mut [u8]) -> Result<usize> {
        if self.disconnected.load(Ordering::Acquire) {
            anyhow::bail!("injected ENODEV: device disconnected mid-read");
        }
        let n = self.inner.get_feature(buf)?;
        if self.truncate_reads.load(Ordering::Acquire) {
            return Ok(n.min(4));
        }
        if self.corrupt_echo.load(Ordering::Acquire) && n > 8 {
            buf[8] ^= 0xFF;
        }
        Ok(n)
    }

    fn is_synchronous(&self) -> bool {
        self.inner.is_synchronous()
    }

    fn wire_lock(&self) -> Option<Arc<neuron::transport::WireLock>> {
        self.inner.wire_lock()
    }
}
