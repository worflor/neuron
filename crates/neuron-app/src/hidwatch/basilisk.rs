// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

use neuron::device::Device;
use neuron::registry::{Custody, DeviceDef, Registry};
use neuron::transport::{self, research::Grouping, HidDeviceInfo};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PID: u16 = 0x00B9;
const DRIVER_MODE: u8 = 0x03;
const WAKE_WINDOW: Duration = Duration::from_secs(5);
const IO_GATE_ATTEMPTS: usize = 3;
const IO_GATE_RETRY_GAP: Duration = Duration::from_millis(20);

fn is_basilisk(info: &HidDeviceInfo) -> bool {
    info.vid == neuron::dialect::RAZER_VID && info.pid == PID
}

/// The Windows Container ID can join collections whose HID instance paths differ.
pub(super) fn container(info: &HidDeviceInfo) -> Option<String> {
    if !is_basilisk(info) {
        return None;
    }
    let metadata = transport::research_metadata(&info.path).ok()?;
    (metadata.grouping == Grouping::WindowsContainer)
        .then_some(metadata.group_key)
        .flatten()
        .filter(|key| !key.trim().is_empty())
}

pub(super) fn is_wake_report(pid: u16, buf: &[u8]) -> bool {
    pid == PID && matches!(buf, [0x05, 0x09, 0x03, _, _, _, ..])
}

fn take_wake_slot(stamps: &mut HashMap<String, Instant>, container: &str, now: Instant) -> bool {
    stamps.retain(|_, last| now.saturating_duration_since(*last) < WAKE_WINDOW);
    !stamps.contains_key(container)
}

fn in_flight() -> &'static Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InFlightGuard(String);

impl InFlightGuard {
    fn acquire(unit: &str) -> Option<Self> {
        let mut set = in_flight().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(unit.to_owned()).then(|| Self(unit.to_owned()))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        in_flight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.0);
    }
}

pub(super) fn queue_recovery(container: &str) {
    if !neuron::action::input_armed() || neuron::writes::writes_paused() {
        return;
    }
    if in_flight().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(container) {
        return;
    }
    static STAMPS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut stamps = STAMPS.get_or_init(|| Mutex::new(HashMap::new()))
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    if !take_wake_slot(&mut stamps, container, now) {
        return;
    }
    let unit = container.to_owned();
    let key = crate::runtime::DeviceIoKey {
        pid: PID,
        unit: unit.clone(),
        dialect: "razer".into(),
        op: crate::runtime::OpKind::WakeRecovery,
    };
    match crate::runtime::queue_device_io_keyed(Some(key), move || {
        if now.elapsed() < WAKE_WINDOW {
            match recover(&unit) {
                Ok(true) => crate::flight::trace("custody", "Basilisk Driver Mode verified", u64::from(PID)),
                Ok(false) => {}
                Err(error) => {
                    crate::flight::trace("custody", "Basilisk wake recovery failed", u64::from(PID));
                    eprintln!("[custody] Basilisk wake recovery: {error:#}");
                }
            }
        }
    }) {
        Ok(()) => { stamps.insert(container.to_owned(), now); }
        Err(error) => eprintln!("[custody] Basilisk wake recovery: {error}"),
    }
}

pub(super) fn recover_all_on_resume() {
    if !recover_allowed() {
        return;
    }
    let Ok(infos) = transport::enumerate() else { return };
    let containers: BTreeSet<String> = infos.iter().filter_map(container).collect();
    for unit in containers {
        match recover(&unit) {
            Ok(true) => crate::flight::trace("custody", "Basilisk host-resume Driver Mode verified", u64::from(PID)),
            Ok(false) => {}
            Err(error) => {
                crate::flight::trace("custody", "Basilisk host-resume recovery failed", u64::from(PID));
                eprintln!("[custody] Basilisk host-resume recovery: {error:#}");
            }
        }
    }
}

fn control<'a>(
    registry: &'a Registry, infos: &'a [HidDeviceInfo], unit: &str,
) -> Option<(&'a DeviceDef, &'a HidDeviceInfo)> {
    infos.iter().filter(|info| is_basilisk(info)).find_map(|info| {
        let def = registry.find_for_pipe(info)?;
        (def.dialect == "razer"
            && def.custody() == Custody::Driver
            && !neuron::writes::refuses_mode_writes(def)
            && def.command("device_mode").is_some()
            && container(info).as_deref() == Some(unit))
            .then_some((def, info))
    })
}

fn recover_allowed() -> bool {
    neuron::action::input_armed() && !neuron::writes::writes_paused()
}

#[derive(Debug)]
enum GateWait<G> {
    Ready(Option<G>),
    Cancelled,
}

fn acquire_io_gate_with<G>(
    attempts: usize,
    retry_gap: Duration,
    can_run: impl Fn() -> bool,
    mut try_gate: impl FnMut() -> anyhow::Result<Option<G>>,
) -> anyhow::Result<GateWait<G>> {
    let tries = attempts.max(1);
    for attempt in 0..tries {
        if !can_run() {
            return Ok(GateWait::Cancelled);
        }
        match try_gate() {
            Ok(gate) => return Ok(GateWait::Ready(gate)),
            Err(error) if attempt + 1 == tries => return Err(error),
            Err(_) => {
                // Wireless frames paced at 31 ms per packet can straddle the writer's 100 ms park
                // timeout; pause briefly and re-park rather than dropping wake recovery.
                if !retry_gap.is_zero() {
                    std::thread::sleep(retry_gap);
                }
            }
        }
    }
    Ok(GateWait::Cancelled)
}

fn recover(unit: &str) -> anyhow::Result<bool> {
    if !recover_allowed() {
        return Ok(false);
    }
    let Some(_flight) = InFlightGuard::acquire(unit) else {
        return Ok(false);
    };
    let registry = neuron::registry::shared();
    let infos = transport::enumerate()?;
    let (def, info) = control(&registry, &infos, unit)
        .ok_or_else(|| anyhow::anyhow!("no control pipe in the wake event's Container ID"))?;
    let GateWait::Ready(_host_gate) = acquire_io_gate_with(
        IO_GATE_ATTEMPTS,
        IO_GATE_RETRY_GAP,
        recover_allowed,
        || crate::host::require_io_gate(info.pid),
    )? else {
        return Ok(false);
    };
    let device = Device::open_path(def.clone(), info.pid, &info.path)?;
    let Some(_input) = neuron::safety::while_input_armed() else { return Ok(false) };
    let outcome = recover_mode_with(&device, recover_allowed)?;
    if outcome.should_reconcile() {
        // Reconcile even when wake retained Driver Mode (0x03), because firmware often reverts volatile tables across sleep.
        super::reconcile_now(info.pid, &device);
    }
    Ok(outcome.was_restored())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeRecovery {
    PausedOrDisarmed,
    Restored,
    AlreadyDriver,
}

impl ModeRecovery {
    fn should_reconcile(self) -> bool {
        !matches!(self, Self::PausedOrDisarmed)
    }

    fn was_restored(self) -> bool {
        matches!(self, Self::Restored)
    }
}

#[cfg(test)]
fn recover_mode(device: &Device) -> anyhow::Result<bool> {
    recover_mode_with(device, || !neuron::writes::writes_paused()).map(ModeRecovery::was_restored)
}

fn recover_mode_with(device: &Device, allow_write: impl Fn() -> bool) -> anyhow::Result<ModeRecovery> {
    if !allow_write() {
        return Ok(ModeRecovery::PausedOrDisarmed);
    }
    match neuron::capability::device_mode(device)? {
        DRIVER_MODE => return Ok(ModeRecovery::AlreadyDriver),
        0x00 => {}
        mode => anyhow::bail!("unexpected device mode {mode:#04x} after wake"),
    }
    if !allow_write() {
        return Ok(ModeRecovery::PausedOrDisarmed);
    }
    neuron::writes::set_device_mode(device, DRIVER_MODE)?;
    anyhow::ensure!(
        neuron::capability::device_mode(device)? == DRIVER_MODE,
        "Driver Mode read-back mismatch"
    );
    Ok(ModeRecovery::Restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neuron::transport::firmware::{self, Behaviour, Board, FirmwareBackend, Role, Scope, Unit};
    use std::sync::Arc;

    fn definition() -> DeviceDef {
        toml::from_str(r#"
            name = "Basilisk V3 X HyperSpeed"
            codename = "test-basilisk"
            vendor_id = 0x1532
            transaction_id = 0x1F
            custody = "driver"
            [[modes]]
            name = "dongle"
            product_id = 0x00B9
            [control_interface]
            usage_page = 1
            usage = 2
            feature_report_len = 91
            [commands.device_mode]
            class = 0
            id = 0x84
            size = 2
            transaction_id = 0x3F
        "#).unwrap()
    }

    struct PauseGuard(bool);

    impl PauseGuard {
        fn set(paused: bool) -> Self {
            let prior = neuron::writes::writes_paused();
            neuron::writes::set_writes_paused(paused);
            Self(prior)
        }
    }

    impl Drop for PauseGuard {
        fn drop(&mut self) {
            neuron::writes::set_writes_paused(self.0);
        }
    }

    #[test]
    fn wake_report_matches_only_the_wake_edge() {
        let mut report = [0x05, 0x09, 0x03, 0x01, 0, 0];
        assert!(is_wake_report(PID, &report));
        assert!(!is_wake_report(0x00A8, &report));
        assert!((0..report.len()).all(|len| !is_wake_report(PID, &report[..len])));
        for byte in 0..=u8::MAX {
            report[2] = byte;
            assert_eq!(is_wake_report(PID, &report), byte == 0x03);
        }
    }

    #[test]
    fn control_pipe_matches_the_event_container_across_collections() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-container");
        let _bus = transport::mock::test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut backend = FirmwareBackend::new();
        let behaviour = Behaviour::extended(&[0x1F], 1, 1);
        let _ = backend.with(
            Unit::new(PID, "Twin", "twin", behaviour.clone())
                .collection(0, 1, 2, 91, Role::Control),
        );
        let board = backend.with(
            Unit::new(PID, "Basilisk", "event-unit", behaviour)
                .collection(2, 0xFF00, 1, 0, Role::Mute)
                .collection(0, 1, 2, 91, Role::Control),
        );
        let _backend = transport::install_backend(Arc::new(backend));
        let mut infos = transport::enumerate().unwrap();
        let registry = Registry { devices: vec![definition()] };
        let unit = container(&infos[1]).unwrap();
        let (_, found) = control(&registry, &infos, &unit).unwrap();
        assert_ne!(found.instance(), infos[1].instance());
        assert_eq!(found.path, infos[2].path);
        assert!(control(&registry, &infos[..2], &unit).is_none());
        assert!(control(&registry, &infos, "missing").is_none());
        infos[1].vid = 0x1234;
        assert!(container(&infos[1]).is_none());
        assert!(!neuron::action::input_armed());
        assert!(!recover(&unit).unwrap());
        assert!(board.log().is_empty());
    }

    #[test]
    fn control_pipe_requires_razer_driver_custody_and_device_mode() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-eligibility");
        let _bus = transport::mock::test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut backend = FirmwareBackend::new();
        let behaviour = Behaviour::extended(&[0x1F], 1, 1);
        let _ = backend.with(
            Unit::new(PID, "Basilisk", "unit-check", behaviour)
                .collection(2, 0xFF00, 1, 0, Role::Mute)
                .collection(0, 1, 2, 91, Role::Control),
        );
        let _backend = transport::install_backend(Arc::new(backend));
        let infos = transport::enumerate().unwrap();
        let unit = container(&infos[0]).unwrap();

        let mut firmware_custody = definition();
        firmware_custody.custody = Some(Custody::Firmware);
        assert!(control(&Registry { devices: vec![firmware_custody] }, &infos, &unit).is_none());

        let mut no_mode = definition();
        no_mode.commands.remove("device_mode");
        assert!(control(&Registry { devices: vec![no_mode] }, &infos, &unit).is_none());

        let mut foreign_dialect = definition();
        foreign_dialect.dialect = "hidpp".into();
        assert!(control(&Registry { devices: vec![foreign_dialect] }, &infos, &unit).is_none());
    }

    #[test]
    fn wake_debounce_coalesces_per_container_and_expires() {
        let mut stamps = HashMap::new();
        let t0 = Instant::now();
        assert!(take_wake_slot(&mut stamps, "unit-a", t0));
        stamps.insert("unit-a".into(), t0);

        assert!(!take_wake_slot(&mut stamps, "unit-a", t0 + Duration::from_secs(4)));
        assert!(take_wake_slot(&mut stamps, "unit-b", t0 + Duration::from_secs(4)));
        stamps.insert("unit-b".into(), t0 + Duration::from_secs(4));

        assert!(take_wake_slot(&mut stamps, "unit-a", t0 + WAKE_WINDOW));
        assert!(!stamps.contains_key("unit-a"));
        assert!(stamps.contains_key("unit-b"));
    }

    struct InterceptTransport {
        inner: Box<dyn transport::Transport>,
        override_mode: Option<u8>,
        pause_after_first_read: bool,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl transport::Transport for InterceptTransport {
        fn set_feature(&self, buf: &[u8]) -> anyhow::Result<()> {
            self.inner.set_feature(buf)
        }

        fn get_feature(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
            let n = self.inner.get_feature(buf)?;
            if n >= 90 && buf[7] == 0x00 && buf[8] == 0x84 {
                if let Some(mode) = self.override_mode {
                    let delta = buf[9] ^ mode;
                    buf[9] = mode;
                    buf[89] ^= delta;
                }
                if self.pause_after_first_read
                    && self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
                {
                    neuron::writes::set_writes_paused(true);
                }
            }
            Ok(n)
        }
    }

    #[test]
    fn unexpected_mode_after_wake_refuses_to_write() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-unexpected-mode");
        let board = Arc::new(Board::new(PID, Behaviour::extended(&[0x1F, 0x3F], 1, 1)));
        let transport = Box::new(InterceptTransport {
            inner: firmware::control(&board),
            override_mode: Some(0x02),
            pause_after_first_read: false,
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let device = Device::with_transport(definition(), PID, transport);
        let _pause = PauseGuard::set(false);
        let result = recover_mode(&device);

        assert!(result.unwrap_err().to_string().contains("unexpected device mode 0x02"));
        assert!(board.log().iter().all(|seen| seen.id == 0x84));
        assert!(board.applied().is_empty());
    }

    #[test]
    fn pausing_writes_during_initial_mode_read_skips_the_write() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-mid-read-pause");
        let board = Arc::new(Board::new(PID, Behaviour::extended(&[0x1F, 0x3F], 1, 1)));
        let transport = Box::new(InterceptTransport {
            inner: firmware::control(&board),
            override_mode: None,
            pause_after_first_read: true,
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let device = Device::with_transport(definition(), PID, transport);
        let _pause = PauseGuard::set(false);
        let result = recover_mode(&device);

        assert!(!result.unwrap());
        assert_eq!(board.device_mode(), 0);
        assert!(board.log().iter().all(|seen| seen.id == 0x84));
        assert!(board.applied().is_empty());
    }

    #[test]
    fn disarming_during_initial_mode_read_skips_the_write() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-mid-read-disarm");
        let board = Arc::new(Board::new(PID, Behaviour::extended(&[0x1F, 0x3F], 1, 1)));
        let device = Device::with_transport(definition(), PID, firmware::control(&board));
        let _pause = PauseGuard::set(false);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let result = recover_mode_with(&device, || {
            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        }).map(ModeRecovery::was_restored);

        assert!(!result.unwrap());
        assert_eq!(board.device_mode(), 0);
        assert!(board.log().iter().all(|seen| seen.id == 0x84));
        assert!(board.applied().is_empty());
    }

    #[test]
    fn io_gate_retries_transient_writer_busy_and_fails_closed() {
        let mut calls = 0;
        let recovered = acquire_io_gate_with(
            3,
            Duration::ZERO,
            || true,
            || {
                calls += 1;
                if calls < 3 {
                    anyhow::bail!("lighting writer is busy");
                }
                Ok(Some("parked"))
            },
        );
        assert!(matches!(recovered.unwrap(), GateWait::Ready(Some("parked"))));
        assert_eq!(calls, 3);

        let no_host = acquire_io_gate_with::<()>(3, Duration::ZERO, || true, || Ok(None));
        assert!(matches!(no_host.unwrap(), GateWait::Ready(None)));

        let cancelled_calls = std::sync::atomic::AtomicUsize::new(0);
        let cancelled = acquire_io_gate_with::<()>(
            3,
            Duration::ZERO,
            || cancelled_calls.load(std::sync::atomic::Ordering::SeqCst) == 0,
            || {
                cancelled_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("lighting writer is busy")
            },
        );
        assert!(matches!(cancelled.unwrap(), GateWait::Cancelled));
        assert_eq!(cancelled_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let exhausted = acquire_io_gate_with::<()>(2, Duration::ZERO, || true, || {
            anyhow::bail!("lighting writer is busy")
        });
        assert!(exhausted.unwrap_err().to_string().contains("busy"));
    }

    #[test]
    fn driver_mode_respects_pause_verifies_and_is_idempotent() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-mode");
        let board = Arc::new(Board::new(PID, Behaviour::extended(&[0x1F, 0x3F], 1, 1)));
        let device = Device::with_transport(definition(), PID, firmware::control(&board));
        let _pause = PauseGuard::set(true);
        let paused_result = recover_mode(&device);
        let paused_log = board.log();
        neuron::writes::set_writes_paused(false);
        let restored = recover_mode(&device);
        let repeated = recover_mode(&device);

        assert!(!paused_result.unwrap());
        assert!(paused_log.is_empty());
        assert!(restored.unwrap());
        assert!(!repeated.unwrap());
        assert_eq!(board.device_mode(), DRIVER_MODE);
        assert_eq!(
            board.log().iter().map(|seen| (seen.class, seen.id)).collect::<Vec<_>>(),
            [(0, 0x84), (0, 0x04), (0, 0x84), (0, 0x84)]
        );
    }

    #[test]
    fn acknowledgment_without_driver_mode_is_a_failure() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-readback");
        let mut behaviour = Behaviour::extended(&[0x3F], 1, 1);
        behaviour.scope = Scope::All;
        let board = Arc::new(Board::new(PID, behaviour));
        let device = Device::with_transport(definition(), PID, firmware::control(&board));
        let _pause = PauseGuard::set(false);
        let result = recover_mode(&device);

        assert!(result.unwrap_err().to_string().contains("read-back mismatch"));
        assert_eq!(board.device_mode(), 0);
        assert!(board.applied().is_empty());
    }

    #[test]
    fn unavailable_mode_read_skips_the_write() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-no-mode");
        let mut behaviour = Behaviour::extended(&[0x1F], 1, 1);
        behaviour.scope = Scope::All;
        let board = Arc::new(Board::new(PID, behaviour));
        let device = Device::with_transport(definition(), PID, firmware::control(&board));
        let _pause = PauseGuard::set(false);
        let result = recover_mode(&device);

        assert!(result.is_err());
        assert!(board.log().iter().all(|seen| seen.id == 0x84));
        assert!(!board.log().is_empty());
    }

    #[test]
    fn already_driver_mode_after_wake_still_requests_reconcile() {
        let _cwd = crate::testsupport::cwd_guard("basilisk-already-driver");
        let board = Arc::new(Board::new(PID, Behaviour::extended(&[0x1F, 0x3F], 1, 1)));
        let device = Device::with_transport(definition(), PID, firmware::control(&board));
        let _pause = PauseGuard::set(false);
        assert_eq!(recover_mode_with(&device, || true).unwrap(), ModeRecovery::Restored);
        assert_eq!(recover_mode_with(&device, || true).unwrap(), ModeRecovery::AlreadyDriver);
        assert!(ModeRecovery::Restored.should_reconcile());
        assert!(ModeRecovery::AlreadyDriver.should_reconcile());
        assert!(!ModeRecovery::PausedOrDisarmed.should_reconcile());

        // In-flight guard deduplicates concurrent wake recoveries per container.
        let g = InFlightGuard::acquire("unit-dedup").expect("first claim succeeds");
        assert!(InFlightGuard::acquire("unit-dedup").is_none(), "concurrent claim must deduplicate");
        drop(g);
        assert!(InFlightGuard::acquire("unit-dedup").is_some());
    }
}
