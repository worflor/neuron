<!--
SPDX-FileCopyrightText: 2026 Woflo Labs
SPDX-License-Identifier: GPL-3.0-or-later
Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.
-->

# Neuron Testing & Verification Engineering Guide

This document defines **what Neuron guarantees**, **how each guarantee is verified automatically**, and **what remains outside automated verification**. It is written as a living engineering contract so future contributors can extend Neuron without weakening its hardware-safety, concurrency, or build-latency invariants.

---

## 1. Core Philosophy

Neuron controls physical USB/HID peripherals, synthesizes OS input, hosts external lighting protocols (OpenRGB, Razer Chroma REST/SHM, WYVRN), and runs user Python macros. Because mistakes can lock out input, misconfigure hardware, or corrupt user configuration, the verification strategy is organized around **observable contracts under hostile conditions** rather than fragile golden examples:

1. **Recorded reality & pure seams over hand-imagined mocks**: Protocol conformance rides recorded hardware/SHM tapes (`neuron-testkit`) and synchronous firmware doubles (`Transport::is_synchronous()`), eliminating real-time `thread::sleep` delays on in-memory test paths without altering real HID transport behavior.
2. **Metamorphic, algebraic, and model-based oracles**: Complex DSP (`audio_spectrum`), compositing (`arbiter`, `paint`), compression (`engram`), and stateful routing (`Engine`, `Interceptor`, `Arbiter`) are tested against mathematical invariants (commutativity, monotonicity, round-trip codecs, reference state machines, finite/bounded outputs on hostile inputs) rather than brittle internal snapshots.
3. **Executable architectural ratchets**: Structural rules (integration test binary counts, global mutable `static` budgets, CI least-privilege `permissions:`) are enforced by automated tests in `crates/neuron-testkit/tests/architecture_invariants.rs` so they cannot drift as the codebase grows.
4. **Zero silent skips**: Missing security tools, headless GUI skips without a display, or false-positive write confirmations are treated as defects.

---

## 2. Hardware Safety Contracts

Neuron's hardware-safety invariants are verified across **public entry points** (`crates/neuron-core/src/safety.rs`, `crates/neuron-core/src/device.rs`, `crates/neuron-core/src/writes.rs`, `crates/neuron-core/tests/headless_contracts.rs`):

| Guarantee | Enforcement Mechanism | Primary Verification |
|---|---|---|
| **Emergency pause blocks prohibited writes** | `safety::writes_paused()` closes write admission immediately without waiting on `OPERATIONS` and is enforced in `safety::gate_write` and `Device::on_wire_classed` (`id < 0x80` setters blocked; `id >= 0x80` getters permitted). | `buttonfw::tests::pause_closes_admission_immediately_and_blocks_stale_resume`, `safety::tests::gate_write_cartesian_policy_truth_table`, `device::tests::on_wire_classed_gates_setter_0x7f_and_allows_getter_0x80_when_paused`, `headless_contracts::executable_safety_contracts_across_public_entry_points`. |
| **Shutdown dominates input injection** | `prohibit_input_on_exit()` latches `INPUT_STOPPING`, overriding `INPUT_EPOCH`. | `safety::tests::input_armed_fails_closed_when_prohibit_input_on_exit_is_latched`. |
| **Every accepted key-down has a release path** | `Interceptor` records press-time decisions and releases them even if remaps change mid-hold or on `drain_transition()`. | `intercept::tests::interceptor_randomized_state_machine_proptest`, `headless_contracts::executable_safety_contracts_across_public_entry_points`. |
| **Unknown dialects & forbidden custody fail closed** | `Device::release_custody` / `release_unit_custody` validate `self.dialect()?` before mutating family custody state; forbidden devices (`refuses_mode_writes`) never receive mode writes. | `device::tests::unknown_dialect_fails_closed_and_puts_no_bytes_on_the_wire`, `dialect::tests::a_tartarus_pro_never_gets_a_mode_write`. |
| **Workplace policy cannot be bypassed by external input** | `WorkplacePolicy` (`allow_hardware_writes`, `allow_lighting`, `VidPolicy::AllowList`) is enforced uniformly at `gate_write`, independent of untrusted archives/protocols. | `safety::tests::gate_write_cartesian_policy_truth_table`, `headless_contracts::executable_safety_contracts_across_public_entry_points`. |
| **Experimental hardware writes default closed** | `NEURON_EXPERIMENTAL_HARDWARE_WRITE` rejects unset, `""`, `"0"`, `"false"`, `"FALSE"`. | `safety::tests::experimental_hardware_write_rejects_blank_and_false_spellings`. |

---

## 3. Concurrency & Soundness Verification

Ordinary property tests explore operation sequences on a single thread; they do not systematically cover rare thread interleavings. Neuron combines three layers:

1. **Deterministic Exhaustive Interleaving Explorer (`crates/neuron-testkit/src/interleave.rs`)**:
   - Zero-dependency, offline-safe DFS schedule explorer that exhaustively walks feasible sequentially consistent thread interleavings, checks safety invariants after every modeled step and liveness invariants at completion, and prints the exact minimal schedule trace on failure.
   - **Model boundary**: `interleave.rs` explores sequentially consistent operation schedules of modeled synchronization protocols; unlike Loom/CDSChecker, it does **not** simulate weak-memory reorderings permitted by Rust's C11 atomic memory orderings (`Relaxed`/`Acquire`/`Release`) on non-TSO architectures (e.g., ARM64).
   - **Verified production synchronization models**:
     - `audio_spectrum` lock-free seqlock (`PUBLISH_SEQ` + `Acquire`/`Release` fences) — proves zero torn multi-field snapshots (with a negative control proving the explorer catches unlocked tearing).
     - `macro_host` `mark_dead()` vs `try_insert_pending()` (`state -> pending` lock ordering) — proves zero orphaned reply waiters past sidecar death.
     - `prefs` generation/revision machine (`PREFS_GEN`, `desired_rev`, `persisted_rev`, `failed_rev`) — proves `flush_blocking` never lies on write failure, never hangs on error, and handles `PREFS_GEN` invalidation cleanly.
     - `writer` pause/stop handshake — proves paused writers terminate on stop without deadlocking or writing after stop.
2. **Miri Strict-Provenance & Soundness (Nightly CI)**:
   - `engram` (0 `unsafe` lines) and `neuron-host --no-default-features` (0 `unsafe` lines on Linux) run under `cargo +nightly miri test` with `-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check` in `.github/workflows/nightly.yml`.
   - `crates/neuron-app/src/flight.rs` uses `AtomicPtr<u8>` (preserving pointer provenance) and an RAII `BusyGuard` so a mid-trace panic never permanently leaks a ring slot.
3. **Failpoints (`crates/neuron-core/src/failpoint.rs`)**:
   - Zero-cost in release builds; injects deterministic race windows into `macro_host` death-race tests (`macro_host_death_race_*`).

---

## 4. Compositional Fault-Injection & Endurance

Individual subsystem tests do not prove compositional recovery when multiple failures overlap.

- **Reusable Fault Primitives (`crates/neuron-testkit/src/harness.rs`)**:
  - `HeadlessEnv` + `IsolatedRunRoot`: deny real hardware by default and pin `RunDirPin` to an isolated temporary directory.
  - `FaultyTransport`: wraps any `Transport` to inject mid-command `ENODEV` disconnects, truncated reads, and corrupt echo bytes deterministically with zero sleeps.
- **Compositional Multi-Fault Matrix**:
  - `compat_adoption::compositional_multi_fault_disconnect_obstruction_and_emergency_pause`: combines mid-command `ENODEV`, truncated reads, corrupt echo, obstructed disk persistence (directory at target path), and emergency write pause, verifying clean failure and clean recovery once cleared.
  - `prefs::tests::prefs_io_fault_injection_and_recovery`: obstructs `app.toml` with a directory, asserts prompt `flush_blocking() == false` + `last_persist_error().is_some()`, removes obstruction, and verifies full recovery.
- **Accelerated Lifecycle & Endurance Harnesses**:
  - `headless_contracts::accelerated_lifecycle_endurance_and_fault_recovery_500_cycles`: 500 rapid cycles of `Engine` layer holds/releases, `Interceptor` remap/press/release, and `salvage::atomic_write` + periodic filesystem obstruction — asserts zero leaked `.tmp` files, zero stuck keys, and intact persisted state.
  - `full_path::accelerated_host_lifecycle_endurance_1000_cycles`: 1,000 rapid cycles of `Arbiter` surface attach/detach, external session claims, TTL expiry, stale-handle rejection, and sweeps — asserts zero leaked leases (`next_expiry() == None`).

---

## 5. CI Architecture & Executable Ratchets

| Lane | Config | Purpose |
|---|---|---|
| **Local / Runner Policy** | `.config/nextest.toml`, `validate.ps1` | Process-per-test isolation (`[profile.ci]`: `slow-timeout = 10s`, hard kill `30s`, `leak-timeout = 500ms`, `retries = 0`), JUnit XML, `gui-display`/`py-sidecar` test groups. |
| **PR Gate** | `.github/workflows/ci.yml` | Least-privilege `permissions: contents: read`; path-based `gate` job; Windows + Linux `validate.ps1` (Linux runs under `xvfb-run -a` with `NEURON_REQUIRE_GUI=1` so the full dual-theme GUI suite executes); PR `clippy` (`-D warnings`) + `cargo-deny`. |
| **Nightly Deep Lane** | `.github/workflows/nightly.yml` | `PROPTEST_CASES=1000` across `engram`, `neuron-host --lib`, `neuron --lib`, and core contract suites; `cargo deny` + `cargo audit --deny warnings`; feature matrix checks; observational `nightly-miri` job. |
| **Release Gate** | `.github/workflows/release.yml` | Full validation, signed updates, provenance attestation, and observational `budget_lane` resource-footprint checks. |
| **Architectural Ratchets** | `crates/neuron-testkit/tests/architecture_invariants.rs` | Enforces `integration_test_binary_budget_ratchet`, `global_static_ratchet` (`neuron-host <= 9`, `neuron-core <= 260`, `neuron-app <= 305`), and `ci_workflows_declare_explicit_permissions`. |

---

## 6. Verification Boundaries & Known Unverified Surfaces

Honest accounting of what automated Linux/headless tests **do not** prove:

1. **Windows-only FFI & OS integration**: Win32 HID (`windows_hid.rs`), WASAPI audio (`audio.rs`), `ReplaceFileW` atomic replacement (`salvage::publish_replace_windows`), Chroma shared-memory Win32 sections/events (`adapters/chroma_shm.rs`), Win32 GDI/DWM/overlay/tray/autostart (`neuron-app`), and installer/broker lifecycle scripts (`packaging/windows/test-*.ps1`) require native Windows execution (`./validate.ps1 -Mode full`).
2. **Physical device firmware quirks**: Synchronous `FirmwareBackend` and `RecordedProtocol` tapes verify protocol framing, verification gates, and known device cohorts, but cannot substitute for live hardware soak testing when adding a brand-new USB PID or firmware revision.
3. **Full GUI rendering & HiDPI visual checks**: `apptest::gui_tests_in_fresh_processes` requires a live display server (`xvfb-run` on Linux or native Windows desktop) to exercise the parallel worker pool and min-width layout sweeps.
4. **Weak-memory atomics & full-workspace `cargo-mutants`**: Offline CI uses our built-in sequentially consistent interleaving explorer (`interleave.rs`) and targeted mutation killers. Exhaustive C11 weak-memory-ordering verification (Loom on ARM64-class reorderings) and periodic connected `cargo-mutants --in-diff` runs on `safety`/`writes`/`dialect`/`device`/`hidpp` remain outside the default offline CI lane.
