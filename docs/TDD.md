> **kind:** app-level technical design — how neuron is built. The living architecture
> doc, and the map most worth reading first. What it *does* is [`GDD.md`](GDD.md).
>
> **provenance:** drafted with LLM assistance during implementation. Sections may
> predate the current code; verify details against the tree.

# Neuron Technical Design Document

Where to look for what: the runtime model is §3-4, the dispatch pipeline §4-5.3, the write
gate §5.5, device identity and input decode §5.8, safety contracts §6, persistence §7,
tests §8, known risks §9. Update this file when a new worker, config file or dispatch
source is added (see [`AGENTS.md`](../AGENTS.md#keeping-the-docs-true)).

## 1. Purpose

Neuron is a Windows-first, tray-resident replacement/control layer for Razer Synapse. Its day-to-day job is to keep device control, profile switching, remaps, macros, spellweaving, audio controls, and utility overlays available in one long-lived user process without a vendor daemon, account, cloud, or kernel driver.

The product invariant is:

```text
Trigger -> Action
```

Every dispatchable input source becomes a `Trigger`; every dispatchable effect becomes an `Action` or typed daemon/app `Intent`. The app must not grow separate dispatch pipelines for buttons, glyphs, radial wedges, app focus, or hardware controls. Macro beacon prompts are handled as explicit sidecar question/answer events, not as dispatch actions.

## 2. Workspace Shape

The workspace has six crates:

- `crates/neuron-core`: hardware protocol, profiles, bindings, trigger/action engine, shared dispatch executor, device session resolver, import, macros, gesture/rhythm/twin logic, and process-wide safety gates.
- `crates/neuron-app`: Slint desktop app, tray resident runtime, live dispatch worker, UI glue, spellweaving/beacon service, overlays, audio UI, window instruments, diagnostics, and reliability surfaces.
- `crates/neuron-cli`: command-line device control and daemon-style run path. It is still an important reference implementation for the GUI live dispatcher.
- `crates/neuron-host`: the protocol-host kernel (ownership arbiter, signal bus, declaration journal, restart governor, host shell) plus the OpenRGB and Chroma protocol adapters other apps drive Neuron through.
- `crates/engram`: [trajectory codec](https://github.com/worflor/engram) used by the newer rhythm/twin systems.
- `crates/neuron-testkit`: shared test scaffolding (mock transport, fault injection) for the other crates.

Important non-code state:

- `profiles/*.toml`: saved profile bundles.
- `profiles/*.rules.toml`: flat trigger/action rule sidecars, including imported or GUI-authored HyperShift layer rules.
- `cast.toml`: spellweaving trigger, activation phrase, radial sector actions, HyperShift radial options, glyph bindings, and instrument rhythm slots.
- `feel.toml`: HyperShift stance and hold/tap timing behavior used by the live controls runtime.
- `apps.toml`: foreground-app profile switching rules.
- `gestures.json`: glyph vault.
- `app.toml`: GUI preferences such as launch mode, accents, typeface, weave material, and Phoenix restart preference.
- `backups/*.json`: read-only snapshots of device getter state.
- `runtime/`: runtime assets and generated state for overlays/twin/knockback.

## 3. App Runtime Model

`crates/neuron-app/src/main.rs` owns process lifetime.

Startup flow:

1. On Windows, when stdout or stderr is a pipe, route it through a pipe neuron drains itself, so a launcher that closes its end cannot panic a print. Set the disarmed startup stance, then resolve the run root from `NEURON_RUN_DIR`, a portable package marked by `portable.flag`, or per-user data for an installed/build-tree binary. Config paths do not depend on the process current directory. A legacy v0.1.1 installer/build-tree migration holds a cross-process lock through marker creation, every no-clobber copy, and marker removal; an incomplete migration stops startup before config is read.
2. Handle special one-shot paths: `--weave-proof`, `--purge-synapse` and `--scan-synapse` (the Synapse purge on Windows, the openrazer scan/purge on Linux).
3. Trim `neuron-crash.log` past its cap, then install panic logging and native-fault breadcrumbs into it.
4. On Windows, register application restart when Phoenix is enabled and raise an inherited Below Normal or Idle process priority to Normal. Autostart registers at Task Scheduler priority 4. An enabled, limited task for the running executable can have its priority upgraded in place. On Linux, install the phoenix handler instead (SIGSEGV/SIGBUS/SIGABRT re-exec the same binary with `--tray --respawned`).
5. On Windows, stamp `SetCurrentProcessExplicitAppUserModelID("WofloLabs.Neuron")` so the live process, toast notifications, and Start Menu shortcuts share one identity, then initialize COM as STA for winit/Slint/tray compatibility.
6. Build the Slint window eagerly but hidden, install `glue`, and retain the window plus app runtime in `Resident`.
7. Seed the tray from that real resident runtime, avoiding a second throwaway config/runtime load.
8. Start live dispatch with `dispatch::LiveRuntime::start`. Its worker first verifies every button-capable device's stock baseline, with both input gates shut, and arms only if that passes, so a wireless mouse asleep behind its receiver never holds up the window. The launch arms input only when the platform reports live input actually available (`controls::live_input_available()`: the evdev source plus a writable uinput); otherwise the UI says so plainly instead of pretending a backend exists.
9. Leave the Python Macro Host sidecars cold at startup; they warm only on a manual GUI arm, a macro invocation, or a macro editor action.
10. Start the beacon/spellweaving service.
11. Show the window unless launch preferences request tray startup. `--tray` only starts hidden when `app.toml` says start-minimized; autostart can be configured for tray or visible-window launch.
12. Run `slint::run_event_loop_until_quit`.

The app is a single process, but not a single thread. Slint is the owner of UI state; worker threads post plain data back through `slint::invoke_from_event_loop`.

The default Slint UI renderer is FemtoVG/OpenGL; software is compiled in and can be selected with `NEURON_RENDERER=software` for a machine with weak graphics support. A build with `wgpu-renderer` accepts `NEURON_RENDERER=wgpu` for an experimental WGPU UI path. WGPU can target Vulkan or Direct3D 12 on Windows and Metal on macOS, depending on the adapter and driver, but this does not establish neuron runtime support on those platforms. The layered Windows overlays and material composition remain CPU code. Backend selection precedes graphics-device initialization when the window opens, so a successful selection is not a fallback guarantee for a later driver failure. On the development machine WGPU increased idle CPU and memory, so it remains opt-in.

Core long-lived workers:

- UI event loop and tray/hotkey event wake in `main.rs`; a 500 ms timer handles status aging, safety projection, tray menu sync, and reliability refresh.
- The lighting metadata worker reads the launch inbox, share files and clipboard shares, decodes them, and prepares the received strip before posting the result to Slint. The inbox takes the newest valid entry and reports the newest readable error if none decode. File and clipboard carriers are bounded. The clipboard watch keeps one read pending and checks the OS change counter before applying it.
- Live dispatch worker in `dispatch.rs` on both platforms (`StatusChannel` coalesces burst UI status posts to at most one in-flight closure); on Linux it is fed by the evdev/uinput listener in `controls`, and the launch arms input only when live input is actually available.
- A bounded device I/O queue in `runtime.rs` serializes interactive settings writes, single-unit backups, and profile captures off the Slint thread. Selected operations address the physical unit and protocol captured at submission. A higher-ranked link can stand in only when OS topology groups both links into the same physical device. Settings writes require an acknowledgement from hosted lighting writers before using their pipe. Shutdown closes input and hotplug write admission, cancels waiting device jobs, and waits within bounded deadlines for active jobs, dispatch, hotplug writers, and local and hosted lighting writers. Stock-button restoration starts after those workers stop. Final device custody restoration follows a successful stock check. Both restoration steps have bounded joins.
- Beacon router and weave presenter in `beacon.rs`.
- Python Macro Host sidecar and event reader in `neuron-core/src/macros`.
- Optional lighting animation worker in `runtime.rs`.
- On-demand overlay and window instrument workers: `SpellOverlay` (and `notifs`) allocate their layered surface and pixel buffers lazily and release them after idle timeouts; `glance` blocks on its command channel when no tiles or possession are active; teleport scry, whiteboard, and knockback spawn on demand.
- Demand-driven audio cache worker (`neuron-audio-cache`) in `beacon::audio_cache`, parked on a `Condvar` when `Idle`, sampling capture mute in `MicOnly` while mic-tap rules or the main window are active, and activating full render+capture topology for 15 s on weave/control use so Core Audio reads do not block hot input paths.

Cross-platform state today is explicit. Linux has hidraw transport, evdev/uinput live input, a GTK/Cairo overlay, and PulseAudio-compatible audio, all integrated on the same seams Windows uses. Windows remains the daily-driver runtime with real Razer device verification; the Linux device-write paths were exercised on real hardware during parity development (see §9) and are re-verified on this branch as devices are attached.

## 4. Core Runtime Loop And Logical Flow

This section is the current runtime map. The central idea is one resident process with clear ownership boundaries:

- Slint/UI state is owned by the main thread.
- Live input dispatch is owned by the live dispatch worker.
- Device intent execution is shared in core and receives a `DeviceSession` from the caller.
- Safety gates are process-global and read by both UI and live paths.
- Persisted config is the reload boundary between UI edits and the live engine.

### 4.1 Runtime Ownership Map

```mermaid
classDiagram
    direction LR

    class Main {
      main.rs
      owns process lifetime
      starts workers
      runs Slint loop
    }
    class Resident {
      AppWindow
      Runtime
      Tray
      LiveRuntime
    }
    class State {
      Slint global
      UI models
      callbacks
    }
    class Runtime {
      registry snapshot
      profile/app prefs
      typed UI device ops
      writes_paused()
    }
    class Tray {
      menu snapshot
      invokes State callbacks
    }
    class LiveRuntime {
      stop flag
      join handle
      LiveCommand sender
    }
    class LiveWorker {
      Raw Input loop
      command drain
      hook reconcile
      app focus polling
    }
    class ControlsRuntime {
      typed Engine
      typed rules from config
      rules from config
    }
    class DispatchExecutor {
      resolves rules
      captures macro context lazily
      remembers Echo target
      returns turbo starts
    }
    class DeviceSession {
      command handle cache
      driver-mode memo
      stale handle retry
    }
    class Safety {
      input_armed
      writes_paused
      arm stance
    }
    class MacroHost {
      Python sidecar
      beacon events
      worker-thread checks
    }
    class Beacon {
      spellweaving owner
      prompt overlay
      injects triggers
    }

    Main --> Resident
    Resident --> State
    Resident --> Runtime
    Resident --> Tray
    Resident --> LiveRuntime
    LiveRuntime --> LiveWorker
    LiveWorker --> ControlsRuntime
    LiveWorker --> DispatchExecutor
    LiveWorker --> DeviceSession
    DispatchExecutor --> Safety
    Runtime --> Safety
    MacroHost --> Beacon
    Beacon --> LiveRuntime
```

### 4.2 Process Startup Sequence

Startup intentionally avoids duplicate runtime/config loads. The hidden Slint window and its real `AppRuntime` are built before tray seeding, so the tray reflects the same resident state the UI will use.

```mermaid
sequenceDiagram
    autonumber
    participant Main as "main.rs"
    participant App as "AppWindow/State"
    participant Glue as "glue::install"
    participant Runtime as "AppRuntime::load"
    participant Tray as "Tray"
    participant Live as "LiveRuntime"
    participant Macro as "MacroHost"
    participant Beacon as "Beacon"

    Main->>Main: parse flags, install crash hooks (config resolves via run_root(), not cwd)
    Main->>Main: claim the session's instance slot, or raise the running copy and exit
    Main->>Main: initialize COM and restart policy on Windows
    Main->>App: create hidden window eagerly
    Main->>Glue: install callbacks and resident state
    Glue->>Runtime: load registry, prefs, profiles, rules
    Main->>Tray: seed menu from resident Runtime
    Main->>Live: start(weak AppWindow, armed)
    Main->>Macro: mirror live arm state; leave sidecar cold
    Main->>Beacon: start spellweaving/prompt service
    Main->>App: show window unless launch prefs request tray
    Main->>App: run Slint event loop
```

### 4.3 UI Mutation And Reload Loop

UI callbacks are intentionally boring: mutate typed state, persist if needed, refresh invalidated UI models, then notify live dispatch when the engine input set changed. Tray paths should reuse the same `State` callbacks unless they are deliberately live-only controls such as software HyperShift latch.

```mermaid
flowchart TD
    A["User gesture in Slint or tray"] --> B["State callback in glue.rs"]
    B --> C{"What changed?"}
    C -->|"device value only"| D["AppRuntime typed device op"]
    C -->|"profile/app/cast/rule config"| E["AppRuntime/editor saves TOML or JSON"]
    C -->|"safety stance"| F["Update core Safety gate and UI projection"]
    D --> G{"AppRuntime::writes_paused() reads core gate"}
    G -->|"yes"| H["Return writes-paused status"]
    G -->|"no"| I["Open short-lived Device or start worker"]
    E --> J["Refresh affected Slint models"]
    J --> K["dispatch::request_reload() if live engine config changed"]
    F --> L["Mirror stance to UI and sidecar as needed"]
    I --> M["Status line and model refresh"]
    K --> N["LiveCommand::Reload"]
```

Logical constraints:

- UI state is the presentation surface, not the dispatch engine.
- Files are the stable boundary for profile/rule/cast/app changes.
- `request_reload` is mandatory after edits that affect `controls::build_runtime`.
- Device operations from UI are explicit user actions; repeated hot-loop device work belongs in the live worker or a cache.

### 4.4 Live Worker Loop

The live worker is the core day-to-day loop. It owns the platform input pump (Raw Input on Windows, the evdev listener on Linux), live command draining, active held layers, held turbo cadence, cached command-capable device handles, and low-level gaming hook reconciliation.

```mermaid
flowchart TD
    A["LiveRuntime::start"] --> B["Spawn neuron-live-dispatch"]
    B --> C["Build controls::Runtime"]
    C --> D["Create DispatchExecutor + DeviceSession + live maps"]
    D --> E["Install/reconcile gaming hook"]
    E --> F["controls::listen_until"]

    F --> G{"Event source"}
    G -->|"input down"| H["HoldEdges: compute down edge"]
    G -->|"input up"| I["Release input-owned layer/turbo/mic hold"]
    G -->|"Tick"| J["Drain LiveCommand queue"]

    H --> K["Hold HyperShift layer if configured"]
    K --> L["DispatchExecutor::fire"]
    L --> M["Engine::resolve matches held layers then base rules"]
    M --> N{"Action result"}
    N -->|"typed Intent"| O["dispatch::run_intent"]
    N -->|"TurboStart"| P["store held turbo"]
    J --> R{"Command"}
    R -->|"Reload"| S["Rebuild controls::Runtime, clear engine-owned live state"]
    R -->|"Inject(trigger)"| T["Dispatch injected trigger through same executor"]
    R -->|"ToggleHyperShift"| U["Set software latch"]
    R -->|"ReconcileGamingHook"| V["Mark hook policy dirty"]
    R -->|"ApplyProfile"| AA["Apply profile through live DeviceSession and reply"]

    J --> W["Run due held turbos"]
    J --> X["Poll cached mic tap"]
    J --> Y["Poll foreground app on throttled cadence"]
    V --> Z["Reconcile hook only when dirty"]
```

Logical constraints:

- Hardware, mic tap, app-focus, and beacon/weave-injected radial or glyph triggers converge through `DispatchExecutor` and the same `Engine`; Macro Host beacon prompts remain explicit sidecar Q/A events.
- `LiveCommand::Reload` is the invalidation boundary. It rebuilds `controls::Runtime`, clears executor echo history, cached `DeviceSession` handles, held turbos, momentary mic holds, and the live action description; software HyperShift latch and non-engine samplers remain live-local.
- `LiveCommand::ApplyProfile` is the manual GUI profile-apply path. The UI starts a short helper thread that waits for the live worker's reply and posts the result back through `slint::invoke_from_event_loop`; hardware writes stay on the live `DeviceSession`.
- Gaming policy writes a process-global policy cell first, then sends `LiveCommand::ReconcileGamingHook`; the worker owns hook reconciliation on the message-pumping thread.
- `LiveCommand::UndoLatest` runs `session_undo::undo_latest` on the worker against its own device sessions (the footer's undo), then posts the outcome and refreshes the footer's undo state on the UI thread; it is refused while input is disarmed.
- Foreground-app switching uses `neuron-core/src/app_focus.rs` for shared cadence/edge detection in both GUI and CLI. The active-app sample is still polling, and remains the platform-event-hook candidate.

### 4.5 Intent And Device Write Flow

Typed actions become `Intent`s when they need resident app services or device/profile writes. App/window/instrument intents are handled by `neuron-app`; shared device/profile intents run in `neuron-core/src/intent.rs`.

```mermaid
sequenceDiagram
    autonumber
    participant Engine as "Engine"
    participant Exec as "DispatchExecutor"
    participant App as "neuron-app dispatch"
    participant Core as "neuron-core intent"
    participant Session as "DeviceSession"
    participant Device as "Device"
    participant Profile as "Profile"
    participant Safety as "Safety/write gate"

    Engine->>Exec: matched Action
    Exec->>App: IntentRunner::run(intent)
    App->>App: handle app/window/instrument intents first
    App->>Core: run_shared_intent(session, cursor, intent)
    Core->>Safety: check writes_paused()
    alt writes paused
        Core-->>App: "[writes paused]"
    else device intent
        Core->>Session: with_writable(command)
        Session->>Device: open_with_command once if uncached
        Session->>Device: ensure driver mode once per physical device
        Device-->>Core: write result
    else profile intent
        Core->>Profile: load profile
        Profile->>Session: apply_with_session
        Session->>Device: cached command writes
        Profile->>Device: lighting opens captured lit-device paths
        Profile-->>Core: ApplyReport
        Core->>Core: update active profile cursor
    end
    Core-->>App: status string
```

Important device lifetimes:

- `Device::open_path` is the lowest-cost path when enumeration already produced a control interface path.
- `Device::open_with_command` is the one-shot resolver for short CLI/UI operations.
- `DeviceSession::with_writable` is for proven command-capable writes that should enter driver mode and retry a stale cached handle once.
- `DeviceSession::with_command` is for higher-level write helpers that own their own gate/handshake preflight.
- `Profile::apply` creates a short `DeviceSession` for direct CLI/core callers; GUI/manual and live profile applies use the live worker session.
- Profile lighting may span devices, so it enumerates lit devices once and opens those captured paths directly.

Custody and reply rules on the Razer wire:

- **Custody.** `DeviceDef::custody()` is the def's stated mode, else by kind: a Razer mouse (one with a DPI getter) is kept in normal mode, except the Basilisk V3 X HyperSpeed, the one mouse openrazer drives in driver mode; everything else in driver mode. `writes::refuses_mode_writes` lists devices that never get a device-mode write: the Tartarus Pro (it resets on one) and every keyboard the atlas names a laptop. They are painted in whatever mode they are in. At teardown `release_custody` reads `00/84` and writes normal mode only from driver mode, so a device neuron never switched gets nothing.
- **ACK'd commands** (`Dialect::exec`) poll up to about 600 ms, re-sending on a long Busy. A receiver that answers Timeout (4) for its peripheral twice, with one re-send between, ends the exchange as `dialect::Unreachable` in about 20 ms; `is_no_reply` is true for it, so callers that stop at the first silent command still stop.
- **Streamed writes** (`Dialect::exec_fast`, lighting rows and the latch) return `Sent`: `Taken` on Success or Busy, `Unconfirmed` when the reply never lands after four re-reads 1 ms apart, `Lost` on Fail, Unsupported, Timeout or an I/O error. A lost row stops the frame unlatched; an unconfirmed row still latches, and the next frame is sent whole. openrazer sends no reply read after rows on the BlackWidow V4 family and treats Busy as success; OpenRGB polls past New/Busy and moves on.

### 4.6 Safety State Machine

The user-facing stance is a projection of two process-global gates: device writes and input synthesis. Slint and tray keep view state for presentation, but write checks use `AppRuntime::writes_paused()`, which reads the core write gate.

```mermaid
stateDiagram-v2
    [*] --> Observe
    Observe: writes paused
    Observe: input disarmed
    Device: writes enabled
    Device: input disarmed
    Input: writes paused
    Input: input armed
    Live: writes enabled
    Live: input armed

    Observe --> Device: enable device writes
    Device --> Observe: pause device writes
    Observe --> Input: arm input only
    Input --> Observe: disarm input
    Device --> Live: arm input
    Live --> Device: disarm input
    Input --> Live: enable device writes
    Live --> Input: pause device writes
```

Safety invariants:

- Tests must not arm real input.
- A normal GUI launch arms input when live dispatch starts (when the platform reports live input available), after the process has initialized disarmed. Windows crash recovery restores the same live stance; Linux crash recovery goes through the phoenix respawn with the same stance.
- `neuron-app --safe` sets Observe mode before host or window startup, disarming input and pausing device writes.
- `neuron-cli run --safe` disarms input and pauses writes.
- App/window intents are routed before the device write gate; device/profile intents are routed after it.

### 4.7 Accepted Runtime Tradeoffs

The current code is cleaner than the original shape, but these are still deliberate boundaries:

- Tray and hotkey actions wake the UI event loop directly. A 500 ms timer handles aging status and background recovery.
- Foreground app switching still polls the active app on the live worker. A platform event hook would be more elegant on Windows, with polling as fallback for cross-platform backends.
- Macro Host sidecars stay cold at normal startup even though live dispatch arms input. The source index loads without starting Python. A bounded service queue retains the first macro and its context while the correct lane warms; each item pins its source generation, authority domain, and arm generation, so an edit or SAFE transition invalidates delayed effects rather than retargeting them.
- Typing Heat samples OS key state after Raw Input transitions, with a 500 ms reconciliation scan when a transient capture redirects the listener. The lighting stream still renders at its selected frame rate while active.
- `DeviceSession` caches by command, not by physical-device object. That is simple and avoids most repeated enumeration/handshake cost, but a per-physical-device cache would be tighter if multiple hot commands pound the same device.

## 5. Core Event Flow

### 5.1 UI And Tray Flow

The Slint view exposes a single global `State` object. `glue::install` binds callbacks to typed `AppRuntime` methods, live-worker commands, and refresh helpers.

The key rule for UI mutations:

```text
write state -> save if needed -> refresh invalidated models -> request live reload if engine config changed
```

Examples:

- Binds authored on the INPUT page go to the active profile's `<name>.rules.toml`, or to `profiles/gui.rules.toml` (live on every profile) when no profile is active or the author picks "every profile" (`authoring::BindStore`). Each edit refreshes the rule views and calls `dispatch::request_reload`. Imported `<name>.rules.toml` binds join the engine only while that profile is active; `bindings.toml` is lifted into typed `Trigger::Input -> Action` rules by the live builder.
- Cast/radial/glyph edits save `cast.toml` or `gestures.json`, refresh their panels, and call `dispatch::request_reload`.
- App rules save `apps.toml`, refresh rule views, and call `dispatch::request_reload`.
- Profile apply writes live device/profile state, updates gaming-mode policy for the low-level hook, and mirrors the active profile into the process-global profile cursor used by live profile cycling.

Tray actions are intentionally routed through the same `State` callbacks where possible. That keeps tray and GUI behavior aligned and avoids a second implementation of profile/effect/write toggles. A few tray paths are deliberately more direct: HyperShift toggles the live dispatch latch, and brightness/DPI nudges seed UI values before invoking the normal callbacks.

### 5.2 Live Dispatch Flow

`dispatch::LiveRuntime::start` starts `neuron-live-dispatch`. It owns a stop flag, join handle, and a private command channel. Public calls such as `request_reload`, `inject_trigger`, manual profile apply, gaming-policy changes, and the tray HyperShift latch send `LiveCommand`s into that worker so hook reconciliation, profile device writes, and live dispatch state stay on the input-pump thread. The gaming policy itself is a process-global cell updated before notifying the worker. On Linux the worker's input pump is the evdev listener (`controls::linux`), which also owns the per-device grabs the intercept claims need; on Windows it is the Raw Input pump.

The worker:

1. Arms input if launched outside `--safe`.
2. Builds `neuron::controls::Runtime` with `controls::build_runtime`.
3. Creates one `DispatchExecutor`, one `DeviceSession`, a held-turbo map, and momentary mic state for the lifetime of the live loop.
4. Installs/reconciles the gaming-mode low-level keyboard hook on the same thread that pumps input.
5. Enters `controls::listen_until`.
6. Converts input reports (Raw Input on Windows, evdev edges on Linux) into per-control down/up edges with `HoldEdges`.
7. On down:
   - hold any HyperShift layer activated by that trigger,
   - resolve and fire matching actions through `DispatchExecutor` and the unified `Engine`,
   - start held turbo repeats returned by the executor,
   - start momentary mic handling if configured.
8. On up:
   - release layers owned by that input,
   - stop any held turbo owned by that input,
   - restore momentary mic state.
9. On tick:
   - drain `LiveCommand`s for reloads, injected triggers, manual profile apply, gaming-policy changes, and software HyperShift latch changes,
   - pulse the flight recorder,
   - rebuild the engine when a reload was requested, clearing executor history, stale device handles, held turbos, and momentary mic holds,
   - fire injected spellweaving triggers through the same executor path as hardware,
   - reconcile software HyperShift latch,
   - reconcile the gaming-mode hook only after a pushed policy change,
   - run due held turbo repeats without re-resolving rules,
   - poll cached mic tap state,
   - poll foreground app changes and fire `Trigger::AppFocus`.

Mic tap intentionally fires both the semantic `Trigger::MicTap` form and the synthetic input form used by `bindings.toml`, so flat bindings and typed sidecar rules both converge through the same engine.

The worker is deliberately resilient: `listen_until` is wrapped in `catch_unwind`, ESC does not stop it, and unexpected listener exits are logged and reopened until an explicit stop flag is set.

Held turbo repeat timing is shared in `neuron-core/src/executor.rs` as `TurboRuntime`; the GUI and CLI still own their distinct event pumps, but repeat cadence, release, and reload clearing semantics now live in one core helper.

The CLI daemon path in `crates/neuron-cli/src/main.rs` uses the same `DispatchExecutor`, `TurboRuntime`, `DeviceSession`, hold-edge model, and `neuron-core/src/intent.rs` device/profile intent runner for the shared spine path. App/window/instrument intents are GUI-resident only. CLI remains a useful parity check, but it still polls Core Audio directly for mic taps instead of using the GUI audio cache.

### 5.3 Engine Assembly

`neuron-core/src/controls.rs` is the canonical builder for live rules.

The engine folds:

- `bindings.toml` into typed `Trigger::Input` rules.
- `cast.toml` radial sectors into `Trigger::RadialSector` rules.
- `cast.toml` glyph bindings into `Trigger::Gesture` rules.
- HyperShift radial sectors into layer-tagged rules when enabled.
- `profiles/gui.rules.toml` and the active profile's `<name>.rules.toml` sidecar, preserving `Rule.layer`.
- `apps.toml` into `Trigger::AppFocus -> Action::ProfileSwitch` rules.

The GUI rule table uses the same `build_runtime_from(...).engine.to_rules()` assembly for read-only rows, excluding the two authored stores (`controls::load_provenance_sidecars`). Their rows follow as the editable tail, the active profile's first and then every profile's, and `glue::bind_target` maps a tail index back to its store.

Profile delete, rename, save, and imported-rules writes share an on-disk lifecycle lock. A rules loader also takes that lock and repairs an interrupted delete before reading: it restores a staged sidecar when its profile still exists and finishes deleting the stage when the profile is gone. Conflicting canonical and staged sidecars are preserved and reported. Profile listing and rules loading stop on a recovery failure.

The matcher itself is `neuron-core/src/engine.rs`. It supports exact trigger matching, PID-optional input matching, substring app-focus matching, held-layer resolution, and deterministic ordering: held layers first, base layer last.

Live dispatch uses `neuron-core/src/executor.rs` as the shared execution algorithm. `DispatchExecutor` resolves rules, captures macro context only when at least one matched action needs it, remembers the last non-echo action for `Action::Echo`, routes typed intents through an embedding `IntentRunner`, and returns held-turbo start requests to the caller.

The shared device/profile subset of intents lives in `neuron-core/src/intent.rs`. GUI and CLI provide different active-profile cursors, while DPI/profile/write-gate behavior stays in one implementation. GUI-only app/window/instrument intents stay in `neuron-app`.

Held-layer rules do not automatically suppress base-layer rules; an override must be represented by rule/action design, not assumed from the layer ordering.

### 5.4 Spellweaving And Beacon Flow

`beacon.rs` is the single owner of the cast trigger while idle.

It has two faces:

- Live spellweaving: wait for the configured activation phrase, stream motion to the overlay, resolve the path as a radial wedge or glyph, then inject the resulting `Trigger` into live dispatch.
- Beacon answering: when a Python macro asks a question, present a non-modal overlay and resolve a deliberate flick into yes/no/pass. This does not synthesize input and is safe in observe mode.

The important architecture point: spellweaving does not execute actions directly. It calls `dispatch::inject_trigger`, which sends `LiveCommand::Inject(trigger)` to the live worker. The worker fires that trigger through `DispatchExecutor` and the same engine as hardware inputs.

Macro beacon prompts are the exception to the `Trigger -> Action` rule: they arrive as MacroHost `BeaconEvent`s and are answered through the sidecar channel. They do not synthesize input and do not execute engine actions.

Instrument requests, such as teleport, whiteboard, dial, control center, and knockback, are app-level intents. They are routed through `dispatch::run_intent` to `beacon::request_instrument` or the relevant instrument module, not through device writes. App/window intents are handled before the device write gate; device/profile intents are checked after app-level routing.

### 5.5 Device And Profile Flow

`neuron-app/src/runtime.rs` is the GUI-facing runtime. It owns config snapshots, holds the process-wide device registry (`neuron::registry::shared`, one snapshot that reloads when definition files change or a writer calls `registry::invalidate`), and performs short, typed device operations on demand.

`neuron-core/src/device.rs` exposes two device lifetimes:

- `Device::open_path`: open an already-enumerated control interface without another HID enumeration.
- `Device::open_with_command`: one-shot capability resolution. It enumerates connected HID interfaces once, opens the matching control path directly, and returns a fresh transport.
- `DeviceSession`: live-loop/daemon caching for direct live intents such as DPI and resident profile applies/switches. It keeps command-capable handles for a worker lifetime, memoizes the Razer driver-mode handshake per physical device, and `with_writable` reopens and re-handshakes once if a cached handle fails after sleep, unplug, or wireless wake. `Profile::apply` creates a short one-shot session for CLI/direct callers; GUI manual apply and live `ProfileSwitch`/`ProfileCycle` reuse the resident live session.

Device writes follow these constraints:

- GUI writes check `AppRuntime::writes_paused()`, which reads the process-global core write gate.
- Live daemon/device intents check the process-global `neuron::writes::writes_paused`.
- Riskier writes remain feature/env gated in `neuron-core/src/writes.rs`.
- Device reads are best-effort; they may return an unavailable or asleep state.
- Profile apply is idempotent and writes only populated profile fields.

**The write gate itself** (`writes.rs`) is three steps, and its whole point is that a write is only "done" once it round-trips on real hardware: (1) flip Razer driver mode `0x03` so host control is accepted (`ensure_driver`); (2) write volatile / `NOSTORE` first so nothing flashes to onboard until it's proven correct; (3) re-read the matching getter and confirm the bytes we set landed (`verify_getter`) — if the device doesn't echo what we wrote, the call **errors** instead of lying that it worked. A control with *no* getter can't be verify-gated at all, which is why a few writes stay behind per-feature `NEURON_*_WRITE` env flags until a live capture confirms their byte layout; the honesty table in the README tracks which are proven / gated / absent.

The GUI and live dispatcher keep write pause state synchronized by not owning duplicate write authority. `glue` updates `neuron-core/src/safety.rs`, while Slint and tray mirror that state as presentation. `safety.rs` is the in-process source of truth for input-armed and writes-paused state; `action.rs` and `writes.rs` are compatibility fronts over that state.

### 5.6 Macro Flow

Python macros run through the Macro Host, never inside the app process. It owns two independently supervised warm bundled-CPython domains: BOUND (default) and RAW (`# neuron: raw`). Macro check/save/test paths use worker threads; registered dispatch remains non-blocking and performs only in-memory routing plus framed IPC on the live path.

Safety model:

- BOUND and RAW never share an interpreter; each has its own warm session, breaker, queues and crash recovery.
- BOUND receives curated imports/builtins and the public `neuron` capability proxy. Input, clipboard, focus, device/audio/OBS effects and persistent macro state are brokered through Rust.
- Rust re-checks arm/mock state before effectful broker work. Python's helper-side check is ergonomic feedback, not the authority boundary.
- Each fire carries the arm generation accepted at dispatch. Python helpers require that token to match the latest control generation, and Rust re-checks it for brokered effects. One bounded writer owns each sidecar pipe; data and arm changes share one coalesced readiness signal, the idle writer blocks indefinitely, and an arm change is written before the next fire with a bounded Python acknowledgement. The writer's 1,024-item data queue matches Python's process-wide fire budget, while Python retains a separate 256-item queue per macro. Queue saturation drops the newest fire without retiring a healthy sidecar; a disconnected pipe or missed control acknowledgement still terminates it. SAFE only updates the packed Rust gate and wakes that service, so the UI never waits on sidecar I/O.
- Cold-start registration is control-plane work: each source is acknowledged before the lane is published. It cannot consume the bounded live-fire queue or silently omit the tail of a large catalog.
- Source tests own at most four disposable sidecars. Each job uses the same framed helper and arm controls as its warm execution domain. Rust terminates and reaps the source process at completion, pipe failure, or deadline before releasing the slot.
- BOUND is policy containment, not a hostile-code security sandbox. RAW remains unrestricted CPython by design and may bypass Neuron's arm gate through ambient APIs.
- `# neuron: raw` is source-owned policy; the GUI edits that exact directive. Existing pre-policy files are migrated to RAW once so upgrades preserve authority.
- Cross-domain invocation is monotonic: BOUND → RAW is refused; RAW → BOUND executes the target in the BOUND process.
- The Macro Host uses the bundled runtime by default; `NEURON_PYTHON` is the explicit operator interpreter override. It does not discover Python from `PATH`.
- Macro beacon prompts route through `beacon.rs`; prompt ids are domain-distinct and a dead sidecar retires only its own prompts.

### 5.7 Lighting preview ownership

The editor's preview pipeline lives in `neuron-app/src/light_render.rs`. Slint publishes one canonical desired stack and compact half-open viewport ranges. A named worker schedules the hero, visible tiles and directional prewarming; catalog producer construction is lazy; a catalog job above 15 ms promotes the hero to a separate serial lane, retaining its session and input hub; dormant tiles do not evaluate patterns or rasterize. Requests coalesce under one mutex; identical desired states do not wake the worker. Completions are complete RGB frames in per-surface latest-value slots, with one pending event-loop wake. Publication validates the physical unit, PID, target epoch, content revision and layout generation. Paint drafts reject hero completions. Slint owns visual-floor conversion and in-place model diffs; tile metadata and RGB image models are separate, preserving pairing chips. Preview requests read cached UI geometry rather than enumerating HID; the resident tray refresh reads the same effect model the GUI uses. Numeric edits retain layer and preset chooser models.

Verified session-capable patterns use the existing `LightingSession`, with a 60 Hz simulation deadline independent of presentation cadence. Other patterns retain the compositor fallback. Qualification is explicit and fail-closed. Core owns simulation, palette evaluation and composition; the app owns demand and scheduling. Stable layer identities are installed on the editor definitions and allow reconciliation to preserve dynamics through edits and reorder. Pure palette/blend changes do not rebuild a pattern.

One preview input hub reads the process observation history. Stateful producers have independent generation cursors. Legacy jobs receive the captured matrix input through a scoped context, and commit their cursor after rendering; dropping a completion does not discard already committed simulation input. Saved reactive thumbnails receive sequenced synthetic key pulses. The representative Comet tile prerolls its existing session for one second before the first snapshot. Representative thumbnails suppress keyboard polling and cannot start or renew audio, desktop or system-stat capture. Provider authority and input suppression restore prior thread-local state on nested exit or panic.

Saved thumbnail producers and UI image references have separate 128-entry / 8 MiB LRU budgets; demanded rows are protected, so active demand can exceed those limits. UI image eviction also invalidates the producer so re-entry prewarming cannot reuse an absent image. Eviction clears a dormant image reference once; dormant tiles receive no recurring render or upload work.

`light_metadata.rs` caches immutable prepared catalog snapshots and serializes saved-effect discovery, import and mutations, plus debounced editor persistence. Disk mutation completes before the UI acknowledges success. `app.toml` read-modify-write setters share a transaction lock so asynchronous lighting saves preserve sibling preferences. Shutdown flushes pending editor saves, stops rendering, drains accepted metadata work and joins its worker. Action/Undo persistence retains its existing path. Live scene publication is immediate and independent of the editor persistence debounce; selection-only projection does not publish a scene change.

**Sharing** (`share.rs`) is four layers: carrier (paste code, `.neuronshare` JSON file, or the older saved-effect TOML) → bounded frame → codec → strict JSON → typed, validated creation → plan → keep. A code is `neuron-share:v1:` and unpadded base64url of a 64-byte header (magic `NSHR`, version, representation, codec, flags, decoded and body lengths as u32 LE, SHA-256 of the decoded JSON, and 16 bytes of SHA-256 over the first 48 header bytes and the body) plus the body, plain or deflate, whichever is smaller. Lengths and the frame digest are checked before inflating; inflation stops at the declared length and refuses trailing data; a code is accepted only in its one canonical base64url spelling. JSON is read with duplicate keys refused and nesting capped at 32; the envelope denies unknown fields, and the payload is read into its type and written back, so a field this build would drop fails as "needs a newer neuron" instead. Caps: 1 MiB decoded, 256 KiB compressed, 128 layers, 128-character name and credit, 512-character note. A layer's local instance id never travels. `content_id` hashes behaviour only (layers or spectrum), so a renamed copy is still the same look. `keep` never replaces: identical content is reported as already saved, a taken name gets the next free variant, and the slot is claimed by hard-linking a staged file (an exclusive create where links aren't supported), retrying on a lost race. Decoding and planning read the shelf and touch nothing else: no device, runtime or reload. The GUI holds a received share in memory only, until it's kept or dismissed. Macros are not a share kind: receiving one inertly needs the Python bridge's loading path changed first (docs/briefs/SHARING.md §8). A kept effect is marked imported locally; neither `origin` nor `credit` is ever written into a share, and a decoded share has both cleared, so provenance is always the receiver's record. Names, credits and notes refuse control, bidi-override and zero-width characters (`share::hidden_char`); only a note may break lines. A kept effect's file slug is `user_effects::slug_for(name)`: the slugified name, or `look-<hash of the name>` when it has no ASCII letters or digits, with Windows' reserved names suffixed, so any name keeps as written.

A **link** is `share::LINK_BASE` (`https://woflo.dev/neuron/share/#`) plus the code. The page there is `packaging/web/share/index.html`, one self-contained file with no external requests: it checks the frame, both digests and the bounded inflate in the browser, draws the first frame of the top layer's spectrum, and offers `neuron://share#<code>`. The fragment never reaches the server, which is also why a chat's preview can't show the look. `decode` finds the prefix anywhere in its input and undoes `%XX` escapes when the prefix only appears escaped, so a link, a `neuron://` URL and a code inside chat text all read the same.

**Arrival.** The Windows installer registers `neuron://` and `.neuronshare` per user to run `neuron-app.exe "%1"`. A launch whose first argument starts with `neuron:` reads no flags; its URL, or a `.neuronshare` path on an ordinary launch, is posted to `<run root>/inbox/` (`share::post_to_inbox`: whole-file atomic entries, size-bounded, a code accepted even when damaged so the app can say why) before the instance claim, so the claim raises the running copy and its resident tick takes the inbox (`take_inbox`: oldest first, repeats collapsed, entries over two minutes old dropped). The tick also watches the clipboard while the window is shown: `pocket::clipboard_sequence` is read every tick without opening the clipboard, the text is read only after it changes, and only text carrying the share prefix is decoded; the content id of the last share shown or copied here is remembered so the same one never re-opens. The receiving strip's three beats are Slint animations keyed on `share-received-wake`, which the glue clears and sets on the next frame; durations and delays collapse to zero while it is clear, so a second share replays from the top.

**The palette library** (`palettes.rs`) is one `palettes.toml` of named spectra in display order, each `mine` or `imported` (with the sender's credit). Using a palette copies its spectrum into a layer (PALETTES.md decision 1: copy, not a token), so editing or deleting it changes no saved look. Names are unique ignoring case; a rename never takes another's name, `add` reports the same spectrum already kept rather than doubling it, and a taken name gets the next free variant. Every change is a whole-file atomic write under one process lock, read through `salvage::read_preserving` and salvaged entry by entry, so one bad entry costs only itself and the file is kept beside itself first. The built-in ramps stay in code (`spectrum::GRADIENT_PRESETS`) and are shown before the library; one can be saved as a copy to edit. A received spectrum share keeps as an imported palette. In the app (`glue/library.rs`) the shelf's hairline is the provenance (built-in neutral, yours accent, imported listen), right-click is a themed `ContextMenu` whose destructive entries take a second click, and a received effect can be tried as an ordinary journaled lighting edit (with the engine's `Switch` dissolve) that `put back` restores only over an unchanged stack; keeping it while trying settles the try. Menu actions on a palette re-check that the row still shows the palette the menu opened on, and an edit refuses a `palettes.toml` that isn't TOML at all instead of writing the new palette over the rest.

Catalog cards expose an add capsule while hovered. Its two choices insert the hovered look above or below the selected stack layer, assign fresh layer identities, and select the inserted layer. Saved looks insert their whole ordered stack. Picking the card itself retains the existing replacement action.

The palette inspector separates colour mix from layer blending: Direct maps to RGB, Via hue to HSV, and Balanced to Oklab. Colour motion uses one picker; animated modes expose a reverse action backed by the existing signed motion rate. The speed control displays magnitude and retains direction at zero speed. Timeline actions remain beside the frame track, with compact timing, curve and playback controls. Effect enum properties use inline pickers; four-way direction controls also expose an opposite-direction shortcut. Simulation parameters remain separate from palette motion. These controls preserve the selected layer. Palette and frame timing edits target its active spectrum frame; effect parameters remain layer-wide.

The Stack inspector lists topmost layers first in a bounded Slint ListView. Selection reveals a blend picker (Normal, Screen, Add, Multiply, Cutout) and opacity; ducking has no control of its own: it arrives as a fix or with a placed layer, and the row's `ducks` token turns it off. Visibility, removal, duplication and up/down ordering retain authored identities as appropriate. Opacity is normalized to 0–1, defaults to 1 for older files, and scales coverage of the established blend result in byte RGB; it does not redefine spectrum interpolation or the linear-light authoring dissolve. A ducking layer (`LayerDef::duck`, omitted from TOML when off) first scales what is beneath each cell it covers by `1 - 0.8 × weight × opacity`, where the weight is full once the layer's brightest channel passes 30% and is half its brightest neighbour's otherwise (`effects::duck_weights`). The compositor, legacy renderer and session presentation share both operations, and both are presentation-only: edits preserve running generators.

Stack sense (`neuron::stacksense`, projected by `glue/stacksense.rs`) judges the stack the way it is seen.

**Takes.** Each layer is recorded alone at full strength over 3 s (`light_render::record_layer`: the representative provider policy and the catalog's stand-in key presses; nothing is read from hardware). Any arrangement is then re-composited from those takes with the compositor's own `duck_px` and `blend_px_opacity`. A take is keyed by the layer minus its blend, opacity, ducking, enabled flag and id, so a presentation edit re-composites without recording again. Layers lit by audio, the screen or a live readout composite but are not judged, nor is a layer switched off or at zero opacity; a layer whose take is empty for the board (a painted frame of another size) stands aside unlit.

**Measures.** Per layer: presence (mean OKLab distance from black), visibility (the OKLab change the layer makes to the final frame on the cells it lights, over its presence, on a square-root scale), and the share of its lit cells an Add or Screen pushes to white that weren't white without it.

**Troubles.** `Stack::sense_from` senses every layer against one shared composite. A layer is blacked out through a sparse Normal layer's gaps, covered, washing out with a layer beneath (the one whose removal takes the most white with it), lost in the one beneath, or a Multiply over nothing. A layer buried twice over, where removing either cover alone frees nothing, is blamed on the topmost layer that buries it on its own. Troubles become (troubled, culprit) pairs grouped by cause and kind, so every layer one layer buries is one trouble. Tiers: a wash-out is a note, or a warning once more than half its lit keys go white; anything else is a warning, or an error under 0.12 visibility.

**Fixes.** The search covers blend, opacity and order for both layers in a pair, plus ducking for a layer lost in or washing out the one beneath. A fix that changes no key is dropped, and so is one that would undo a blend, opacity or ducking set by hand this session (remembered per profile and board). That veto runs before ranking, so the next best fix takes its place. Up to `OFFERS` (three) are kept, one per kind and layer, each easing its trouble and raising the whole-stack score by more than it costs.

**The strip and the board.** The strip above the rows (`light-sense-trouble`, its short form, `light-sense-tier`, `light-sense-offers`) shows the worst trouble the selected layer is part of, or else the worst overall. Slint measures the full sentence and shows the short form when it doesn't fit; the fixes sit on one line, each eliding, and the strip's height animates in and out. Each row carries a per-cell focus mask (`LightingStackRow.focus`), drawn by `DeviceRender` while the row is pointed at and matched by layer id: reach and lost from `Stack::reach`, trouble from `Stack::harm` on the layer causing it. The lost ring is dropped past 60% of the cells the layer lights, and the trouble ring past 60% of the board, where the row's `wide` frames the board instead. `Stack::owners` gives each cell the layer whose removal changes it most, so pointing at a key lights that layer's row. Each reading also scores the opacity of every layer at 51 steps (the rail's temperature) and composites the stack under each blend (the picker's previews), so selecting another row needs no new reading.

**Preview.** A preview never touches the stack. It composites the fixed arrangement from the cached takes and plays it into the board's grid model, blending between the 150 ms frames, while the live and preview hero writers stand aside. Stopping restores the grid and drops the hero's last-frame cache so the next frame repaints. Leaving the strip or the page, keeping a fix, a new reading landing, or any change to the stack, the board or its size stops it. A kept fix is journaled through `undo::record_lighting`.

**The worker.** Readings run on the `neuron-stack-sense` thread: the latest request wins after a 60 ms settle, and a reading lands only if the stack is unchanged. The queue is locked before the in-flight slot, so an ask equal to the one being read clears anything queued since. A look added from the catalog takes the blend, opacity and ducking `Stack::place` scores best, starting from its own default blend, which is always in the running; ducking needs to win by a margin. Placement runs under the click, so it reads every fourth recorded frame.

**What the tests hold.** Property tests in `stacksense.rs` and `glue/stacksense.rs` run random stacks (boards, frames, blends, opacities, ducking, regions, and real catalog looks) and check that:

- stack sense composites exactly like the compositor and the lighting session;
- every offer's reading is the stack's with it applied, and eases its trouble;
- refusing a kind of fix leaves every other offer standing;
- a fixed arrangement reads exactly like the stack it leaves, and the layers written for a kept fix composite like the preview;
- keeping the best fix over and over always raises the score and runs out of fixes;
- under any interleaving, the reading queue goes quiet on the reading for the stack as it is;
- every reading is well formed: one trouble per cause and kind, harm marked only on a blamed layer.

`apptest::stack_sense_survives_random_sequences` drives the real window through 250 seeded steps of previews, keeps, edits, moves, adds, removals and page changes, with readings landing a step late as the worker's do. After every step a preview has changed no layer and left the board as it found it, nothing plays over a changed stack, every fix on show plays, and every map handed to the board fits it.

The core compositor reconciles stable identities and pattern types, preserving surviving instances through reorder and replacing a changed type even when the layer count is unchanged. The host base keeps one shared `CompositorContent` per physical surface and coalesces desired definitions; reconciliation runs at the next render boundary. Band changes and host rebirth retain the fresh-claim fallback. Poisoned compositor state establishes a fresh owner generation from the latest validated canonical desired stack; rejected revisions do not become recovery definitions. Adding a legacy layer to a session preview moves the surviving pattern instances and committed input cursor into the compositor fallback, anchoring their compatibility clocks at the first presentation without replaying simulation. That fallback stays in use for the cache entry after the last legacy layer is removed; newly created all-qualified surfaces still start as sessions.

Local and hosted base lighting use the same I/O-free `LiveComposite`. Checked reconciliation validates the entire scene and prepares required replacement generators before committing. Stable IDs preserve surviving generator objects through insertion, removal and reorder; canonical pattern keys recognize case and supported aliases. Palette, blend and enabled edits bypass simulation configuration. Rain mode and Meter source changes rebuild only their affected layer; compatible tuning keeps state.

A finite linear-light crossfade surrounds the resolved user base, before host arbitration and local row comparison. Continuous edits use 120 ms linear progress; effect picks and structural/rebuilding edits use a 350 ms smoothstep dissolve. Each paced cycle evaluates the installed scene once, advances its current transition, publishes the complete boundary frame, then installs the latest accepted scene and rebases from that emitted picture. Repeated edits therefore advance before rebasing. One frozen source, floating continuation and one live destination bound memory; settled output passes through exact destination bytes. Animation and telemetry alone never start a transition.

Healthy local threads, handles, stop tokens, row caches and hosted claims survive ordinary edits. Routing is per physical unit: a host-owned failure cannot start a local writer, while an unbridged local device remains reusable when another device is hosted. Ownership changes wait for local workers to exit their device scopes before starting a new owner; timeout prevents the handoff. FPS-only changes preserve row comparisons, without changing transport cadence, reports or healing. Pause, native commands, profile I/O exclusion, unplug and shutdown remain lifecycle boundaries.

The active hero samples complete `BaseFrame` snapshots at up to the existing 30 FPS ceiling, applying model differences in place. Preview visibility and selection never advance the live simulation. Offline browsing retains the separate demand worker. Paint drafts reject both worker and live snapshot publication. Base snapshots exclude game overlays and do not claim to read physical LEDs.

An explicitly authored empty stack remains a managed black base, including `Some(black)` host cells. The backwards-compatible `scene_set` marker persists this intent; absent/false empty records remain unmanaged, while old nonempty records remain managed. Core device-stack saves and GUI persistence share this meaning. Empty profile lighting still leaves the current scene alone. Startup checks every configured physical board even if the selected board is unconfigured.

Palette sampling resolves boundaries after motion. Bounded measurements clamp by default; cyclic coordinates and moving palettes wrap when their endpoint colours match, and reflect when they differ. Cyclic open palettes complete their outward and return journeys within one coordinate lap. Explicit Clamp, Wrap and PingPong policies retain their mapping; SmoothMirror is an opt-in cosine reflection. The monotonic process clock no longer resets at 4,096 seconds. Spectra, host presentation, Axis, Radial and Aurora retain Duration/f64 timing; other legacy patterns retain their f32 compatibility entry point, reached through the Duration-based compositor. Aurora independently wraps each oscillator at its own valid period. Fire seeds once and repeated timestamps do not advance its stochastic simulation. Breathing retains its asymmetric envelope while matching velocity at the cycle join. These math corrections do not add temporal interpolation to Comet/Rain.

Spectrum labels derive from palette content, independently of the selected effect or motion. Exact picker gradients and stock effect ramps retain their names; close ordered colour variants, changed spacing or interpolation, and a dark foot on a picker gradient receive an explicit `· edited` suffix. Every stop must remain within the colour-match bound; unrelated palettes remain `custom`. Repeated identical stops are named as a solid colour. Recognition does not alter or persist the palette.

`NEURON_LIGHT_BENCH=1` runs deterministic render/thumbnail timing before runtime initialization, without starting input dispatch or capture providers. `NEURON_PROF=1` records bounded worker and publication timings. It reports catalog job p99 (including preparation and scheduling), publication callback p95 and first accepted completion latency for each new desired request on the worker. `UI_PROF` separately reports callback time, total lighting publication time accumulated between draws, draw submission time and a 16 ms event-loop probe's lateness; the draw notifier excludes buffer presentation, and the probe does not force redraws. Window move/resize loops can delay the probe independently of application callbacks. These are observations, not guarantees about input acknowledgment or hardware latency. Reusable compositor buffers and prepared spectrum timelines preserve reference RGB output; simulation fields and transferred frames still allocate.

Release measurements at `a8b3b5c` on Windows, Intel i5-11400F, 2026-10-11: the deterministic Fire fixture sampled 1,099 post-warmup cycles per mode at injected 30 FPS. Baseline/settled/dissolve p95 CPU render times were 44.9/46.6/66.6 µs at 6×22 and 80.8/91.2/111.7 µs at 12×30. Corresponding p99 observations were 51.9/54.4/80.4 µs and 93.0/175.8/121.3 µs; the settled tail illustrates run noise rather than a claimed bound. Dissolve mode alternated palette edits every ten cycles, including reconciliation. Catalog aggregate p99 was 72 µs at 6×22 and 189 µs at 12×30. These fixtures do not measure HID traffic, physical LED appearance or UI latency. The final Windows `validate.ps1 -Mode full -Locked` pass included the restore/handoff and fresh-process GUI regressions; physical transition verification remains outstanding.

### 5.8 Device Identity, Discovery, And Input Decode

Everything in §5.5 assumes a device is already *modeled*. This is how one gets modeled, and how its live button/event reports are read. The seam is the `Dialect` trait (`neuron-core/src/dialect.rs`): bytes live below it, `Capability` semantics above it, and per-device wiring (opcodes, geometry, quirks) lives in TOML neither layer hardcodes.

**Claiming is pipe-shape, never PID alone.** `claimed_by(info)` walks `DIALECTS = [razer, razer-audio, hidpp, via, lamparray]` and returns the first whose `claims()` matches the HID pipe's signature — razer by `vid==0x1532 && feature_len==91`, razer-audio by the 64-byte Consumer-Control envelope, hidpp by a Logitech pipe (not a webcam) qualified by descriptor report IDs (`0x11` output and `0x10`/`0x11`/`0x12` input up to 256 bytes, falling back to `output_len == 20` and `input_len` in `7 | 20 | 64` when the report map is absent; Windows `WriteFile` zero-pads short output buffers to `OutputReportByteLength` with strict byte-count checks), a receiver included, via by QMK's raw HID collection (page 0xFF60, usage 0x61, 32-byte reports) on any vendor, lamparray by a HID LampArray application collection (page 0x59, usage 0x01) with feature reports, on any vendor. A LampArray on a pid another family also covers is that unit's second lighting path, one row either way: at load (`registry::pair_lamp_arrays`) it hands its lighting block to the other family's def when that def has none or its settle record says no lighting write landed (`lit_by_lamparray`, never written to the def's file; the row says "lit through LampArray"), and keeps none itself, so it grows no row. `Device::lighting_transport` then opens the unit's LampArray collection (same `unit_key`) for the family paint path, and settling skips the def. SHORT-only output pipes remain unclaimed until request framing exists. A receiver is adopted through the first pairing slot (1..6) whose device answers the 2.0 ping; the def carries that slot in `transaction_id` (0 = direct) and takes the device's own name from DeviceName (0x0005). HID++ replies are matched by device index (the slot, or 0xFF, or 0x00 from a Bluetooth-direct device), feature index and function|swId 0x0C, and errors by the same echo, so another client's traffic on the device is skipped; the wait is a 2 s deadline that only silence shortens. VIA adoption asks only a raw HID collection whose unit also enumerates a boot keyboard: a board that answers the protocol version is adopted (with `vial_keyboard_id` skipping foreign short frames up to `MAX_FOREIGN_FRAMES` and checking protocol range/zeroed tail), with a brightness getter from the first QMK lighting channel that answers and the unsaved custom set on the same channel. `via::set_brightness` compensates `CHANNEL_RGB_MATRIX` `scale8` rounding via `brightness_wire`, reads back after every write, rejects unchanged or tiny-drift read-backs, and accepts the board's nearest step (a backlight may have three); it never sends the 0x09 save. HID++ adoption reads battery in order `0x1004` (including single-bit coarse fallback and status bounds) → `0x1000` (with status check) → `0x1001` (Solaar 13-point Li-ion voltage curve fallback), and DPI from `0x2202` (per axis) → `0x2201`. A new *wire shape* lands on the unclaimed ledger (`synth.rs unclaimed_from`, surfaced as the device-page "N razer vendor pipes · no shared protocol" footer) until a dialect is written for it. The razer-audio dialect (Seiren) is the worked example of adding another family: one `DIALECTS` entry, nothing above the seam changes.

**Colour on the other families (`family.rs`).** A lighting block's `protocol` is `legacy`/`matrix` (Razer), `via`, `vialrgb`, `hidpp` or `lamparray`. The families carry no command specs: `rows`/`cols` shape the frame and `leds = [[id, row, col], ...]` maps each device LED (Vial LED index, HID++ key or zone id, LampArray lamp id) to a cell; row 255 means no cell, and that LED shows the frame's mean. `Lights` keeps one API and routes a family device to `family::paint`, so the compositor, stream pacing, `StreamHealth` and scenes are the same pipeline; razer-only paths (settling, first-light heal, row dedup) never see a family block. A unit's hold is kept in `family` until `Device::release_custody`, which puts back what was taken. HID++ (`hidpp.rs`): adoption reads 0x8081's key bitmap (key id = HID usage − 3, mapped onto the ANSI grid) when 0x8071 is also present, else 0x8070's zones and each zone's fixed-effect index, skipping monochrome devices; take asks every feature first, then leaves 0x8100's onboard mode only when it is onboard (read back), then takes software control, and puts the mode back if the claim is refused; per-key sends changed keys four to a report, commits with frameEnd (Busy is retried) and sends the first frame after a claim twice; a zone gets its fixed colour with persist byte 0, read back until it matches, and at release each zone's effect read at take is written back where the read named it without doubt. A unit's take, paints and release run under one per-unit lock, and a painter left over from a release stops. 0x8071's effect write and 0x8080 (64-byte reports) are not used. VIA (`via.rs`): protocol ≥ 0x000C is channelled, ≤ 0x000A flat (0x000B is asked); every lighting read carries two different filler bytes so an echoed request is not an answer. One colour per board sets the solid effect, then `[h, s]` and brightness on RGB light or matrix; VialRGB (Vial keyboard id, info version 1, ≤ 256 LEDs, each LED placed by its matrix row/col or, off the matrix, its x/y) switches to direct mode and sends nine LEDs a report, changed ones only, v scaled to the board's cap. RGB is turned into the `[h, s, v]` whose rendering through QMK's integer `hsv_to_rgb` is closest (`rgb_to_qmk_hsv`), within 3 per channel (pure yellow, cyan and magenta top out at 252), and an RGB matrix reaches brightness 254 at most through VIA. While neuron holds a whole-board colour, the brightness slider sets a level that scales each frame's value. Release writes back the effect, colour and brightness read at take (brightness nudged until it reads back), or VialRGB's exact mode; a board whose effect doesn't read is not taken, and a refused VialRGB direct mode is put back at once. `SYNTH_VERSION` 5 relearns VIA and HID++ files written before colour. LampArray (`lamparray.rs`): the device declares its report ids and field positions, read through `Transport::feature_layout`. On Windows each feature value is written through `HidP_SetData` (or `HidP_SetUsageValueArray` for an array) as zeros and as ones, and the bits that differ are the field; on Linux `hid_descriptor::feature_fields` reads the sysfs descriptor. No struct layout is assumed. Adoption reads the attributes report, then each lamp by id (a request, then a response that must name the lamp asked), and keeps only programmable lamps. A keyboard's lamps go on the 6×22 grid by the key each sits under (`InputBinding`), else by position in the bounding box; any other device's lamps run left to right in one row. Take refuses while Windows Dynamic Lighting is on, re-reads the attributes and the def's lamps (a lamp gone or turned fixed-colour since adoption refuses it), then sets AutonomousMode 0, reads it back where the control report reads, and waits MinUpdateInterval before the first update. Paint sends the changed lamps in LampMultiUpdate reports, slots from the descriptor, each channel scaled to that lamp's level count (a device drops a whole report with a channel past it), with LampUpdateComplete on the last; a whole-board colour over a contiguous id range whose lamps share level counts goes as one LampRangeUpdate. Frames keep MinUpdateInterval (at most a 250 ms wait). Release sets AutonomousMode 1. There is no colour getter: a write counts when its feature transfer completes.

**Synthesis mints evidence-typed beliefs.** `discover.rs`/`synth.rs` probe the getter space read-only against a universal command catalog, keep only commands the device answers SUCCESS for, and emit a paired setter only when its getter answered ("writes are not probes"). `Proven<T>` has no public constructor outside the probe, so code above the seam cannot forge evidence; `Heuristic<T>` marks era-inference (tx cohort, and the rows×cols geometry — a mouse its atlas size else `(1,2)`, a keyboard the atlas's size, else `(6,22)`). The result is written to `devices/auto/<dialect>-<pid>.toml` (VIA, which claims any vendor, `via-<vid>-<pid>.toml`); a curated `devices/*.toml` shadows it. Getters do not ignore the transaction id on every board (the Naga's receiver answers 0x1F and 0x3F and refuses 0x9F/0xFF; openrazer reads the BlackWidow V3 cohort at 0x3F), so a pipe qualifies at the first cohort that answers and a keyboard's backlight read `0F/84 [00, led]` is retried at each cohort and candidate LED; the answering tx becomes the def's tx, where its getters run. Writes still cannot prove a tx (a wrong-tx write ACKs then no-ops); settling (below) proves them. A sweep is trusted only if the device still answers its firmware getter at the end: a wireless device that dozed off partway is refused as not answering yet, so the next adoption pass probes it whole rather than a file missing what it never got asked awake.

**The keyboard atlas is synthesis's prior.** `protocol/razer-keyboards.toml` records what openrazer, OpenRGB and SignalRGB each send a Razer keyboard PID (class, tx, LED, matrix size, USB interface, collections, reply wait), pinned to a commit and regenerated by `cargo run -p neuron-testkit --bin razer-atlas`. `atlas.rs` ranks each field by independent lineages: OpenRGB derives from openrazer (`derived_from` in `[sources]`), so their agreement counts once; a tie goes to OpenRGB, then SignalRGB, then openrazer. Synthesis tries the atlas's txs and collections first, takes its matrix size and LED, and probes where sources disagree. `protocol/razer-mice.toml` (`--mice`, 130 mice, one lineage) gives a learned mouse its matrix size and tx candidates; effects/frames target the atlas's whole-device LED (`0x00` with `spectrum = 0x03 / wave = 0x04` when `rows*cols > 2` or `0F/84 [0,4]` is unanswered, keeping proven `0x04` brightness), else logo `0x04` (`wave = 0x03 / spectrum = 0x04`). Write pacing is the larger of the measured link and the PID's known reply wait (4.9 ms wireless keyboards, 31 ms most mouse receivers, 59.9 ms Viper receivers; 31 ms for any battery device), capped at 250 ms. Learned keyboards get openrazer's extended framing (`framing = "fixed"`); mice keep the Naga's compact framing. Adoption groups a unit's collections by `transport::unit_key` (Windows Container ID, Linux USB ancestor; `HidDeviceInfo::instance` can't, since each Windows collection has its own instance), isolates ungrouped units only when duplicate `(usage_page, usage, interface)` shapes appear, probes every claimed 91-byte collection, atlas's first, keeps the first with lighting, and pins `control_interface.interface` when the shape repeats or the atlas specifies the interface. The keyboard path runs only for an atlas keyboard or a unit with a boot-keyboard collection (0x01/0x06), so mats, docks and stands keep the logo block. Stale unedited auto defs stay loaded while offline/asleep and are backed up (`.toml.v<N>.bak`) and atomically swapped (`SYNTH_VERSION` 8) only after a live probe succeeds; files whose `# synth-digest:` no longer matches (edited by hand) are never rewritten.

**A learned keyboard's lighting is settled by write and read-back.** A board can answer a read and drop a write. `calibrate::settle` runs the first time a generated Razer def with lighting streams in a run (the selected board's first light, and `reapply_all_boards` for the rest), once per firmware version and file. Calibration nudges brightness one step (NOSTORE) at each collection, tx and candidate LED that answers a lighting read, reads it back, and restores it (a board at level 0 is not nudged). The first-light heal sends `off` then the custom-frame display at each tx and lands only when `lighting_state` reports the custom frame. Both take custody at the candidate tx and stop when writes are paused. Getters, the brightness setter and the effect/frame commands keep separate txs, so proving one never moves another. A moved def is rewritten once with the verified provenance added; a hand-edited file is left alone and the correction recorded as a proposal. The verdict, firmware and file digest go to `devices/auto/<dialect>-<pid>.settle.toml`, and `calibrate::lighting_trust` turns them into the row's lamp: live (checked), provisional (a fix waits on a hand-edited file), consequence (no write landed), none before settling. Frame rows are not read back. A learned keyboard keeps a `lightprobe` summary beside its file (`razer-<pid>.lighting.txt`); the device report carries it, a summary of the learned file and settle record, and the Dynamic Lighting switch (`dynlight.rs`, `HKCU\Software\Microsoft\Lighting`) in the issue form's optional fields, within the link budget. LampArray report IDs come from the OS HID parser, with no device I/O.

**The device check (`devcheck.rs`)** puts the read-only probe to one row's device, on a worker: razer runs `lightprobe::sweep` for that pid (each exchange under the pipe's wire lock, so it can't cross a live stream's replies), HID++ runs `hidpp::probe_report`, VIA reads the protocol version and lighting channel. Each collection folds to one state per tx: answered beats refused, firmware and mode reads aren't lighting, a receiver's status 04 is silence, cross-talk and I/O errors are unclear. It returns the lines, notes, the full text scrubbed of home, user and machine names, and a summary that becomes the report's evidence and, when something answered cleanly, replaces a learned device's `.lighting.txt`. HID++ and VIA checks open the row's own unit, so a same-pid twin isn't asked in its place. A newer check supersedes one in flight.

**Hotplug, refusals and stream health.** On a HID topology change `hidwatch`'s `WM_DEVICECHANGE` notifier asks for a background scan (`glue::request_device_scan`), which adopts what is new; nothing scans on a timer. `synth::adopt_keys` returns a `Refusal` per key it couldn't adopt; a definite one shows on a placeholder row at once and waits for a replug, a silent one shows after `UNRESPONSIVE_STRIKES` and retries backing off from one minute to 30. `lighting::StreamHealth` calls a stream refused when lost row sends are over half of its last 30 (after 8), reports only changes, and `glue::set_light_refused` patches the device's rows in place until the stream recovers or ends.

**Compatibility is tested against modelled firmware, and measured on real boards with a read-only probe.** `transport/firmware.rs` is a stateful Razer board (state, read-back, displayed LEDs) whose unknowns are explicit knobs: read and write tx cohorts and their scope, refusal style, LED set and lenient LED reads, size strictness, driver-mode requirement, decoy collections. It enumerates Windows-shaped paths (an instance per interface and collection, one Container ID per unit) and keeps the last reply in a collection's buffer when a request goes unanswered. `neuron-testkit/tests/keyboard_conformance.rs` drives every distinct atlas wire shape through adoption, settling, static colour, brightness read-back and a custom frame under both strict readings of its sources, and three anchor boards (V3, V4 X, BlackWidow Chroma) under all nine assumptions; `--ignored` runs every atlas keyboard under every assumption. Each case also checks that no write reached a decoy collection, no matrix write carried VARSTORE, brightness was restored and a second settle does nothing. Passing it is not hardware evidence. `lightprobe.rs` (`neuron compat lighting`) asks every claimed collection the lighting getters at every cohort and reports each answer, refusal, rejected reply and another program's cross-talk; a buffer unchanged since before the request is silence.

**Razer replies are complete frames.** The 91-byte dialect and discovery path require a full transfer, report id 0, matching transaction/class/id, valid XOR CRC, a bounded data size and zero reserved tail before consuming status or args. The wire CRC excludes status and transaction bytes; the transaction echo rejects stale replies but cannot checksum those bytes. The 64-byte audio family has its own envelope and still uses the shared class/id echo filter. Fast lighting writes drain one reply; a failed or malformed drain invalidates the stream's frame cache so the next tick resends. These receive checks have deterministic mock coverage and still need a fresh live hardware run.

**Input decode (`hidwatch.rs decode`)** reads device-pushed reports on the readable sibling pipes in priority order: a def's own `[events]` table, then the dialect's family vocabulary (`default_event_for`, e.g. razer-audio's `05 11` tap-mute), then the hardcoded 04/05 families:

- `04 <code>` — Razer driver-mode deferred buttons. The firmware, once neuron takes driver-mode custody, hands neuron its onboard macro/DPI/scroll buttons as bare per-press events. Deferred DPI and scroll actions keep the emitting collection's unit through control-pipe resolution and read-back. Codes verified live on the BlackWidow include `0x01` for FN, `0x20..0x24` for M1–M5, and `0x00` for release.

  Keyboard readers follow the shared reloadable registry on the 20-second hotplug pass: Razer definitions with device-mode support, no DPI capability and driver custody are eligible; DPI-device aliases are excluded. This is a family eligibility rule, not proof of a new keyboard's report format. Collection-held keys merge by canonical device identity, and disconnect or revocation releases only that collection. The lighting mask spans readers. Adoption extends event identities while preserving existing owners for the session; changing an established identity requires a restart. Driver-mode writes respect the writes-pause gate and verify the mode getter. Hardware coverage remains the BlackWidow Chroma V2; the V4 X report is unresolved.
- `05 02 <X_be><Y_be>` — DPI change, value carried big-endian per axis (verified live on the Naga: `05 02 03 20 03 20`=800, `05 02 75 30 75 30`=30000). Drives the wake-reconcile that heals a stale volatile plane.
- `05 3a <stage> <?>` — scroll/sensitivity stage. Byte[2] is the stage (read); byte[3] (`0x82`/`0x85` observed) is unread. The same two bytes trail the `15/87` getter (`[store, active, count, 82, 85]`), so they are likely per-stage codes; not yet decoded.

The scroll stage is also pullable: `15/80 [store]` → `[store, stage]` and `15/81 [store]` → `[store, enabled count]` (Naga V2 Pro, live 2026-09-29; a `15/00` select past the count FAILs). `ScrollStageCycle` steps from those two reads and verifies the select against `15/80`, so the firmware moving the stage by itself in normal mode can never leave neuron cycling from a stale position.
- `05 0c` — power/charge poke (also fires on wake); settles charge + reasserts config.
- `05 0e <strap>` — side-plate strap code (push-only, no getter — this report *is* the detection), resolved to a label via `[side_plates]`.
- `05 09 03` & host-resume — Basilisk V3 X HyperSpeed wake recovery (`1532:00b9`): Windows via `WM_POWERBROADCAST`, Linux via logind `PrepareForSleep`. Events coalesce for five seconds per physical unit (Windows Container ID / Linux USB ancestor, matching `PBT_APMRESUMEAUTOMATIC` / modern standby resume onto active Basilisk units). The serialized device I/O worker matches that ID to the registry's control pipe, parks the host writer, and checks for armed input and enabled writes. It restores Driver Mode only from a confirmed normal-mode read, verifies with the getter, and reasserts saved LOD only if read-back disagrees. The active profile and held binds stay in place.

**Live-verified boundaries (negative knowledge).** A read-only report-shape ledger (open every non-keyboard/non-mouse Razer pipe, log deduped report shapes) confirmed the vocabulary above against real hardware and earned facts that cost a poke to learn: the headset volume knob emits nothing on any readable pipe (analog/OS-swallowed); of the Naga's four undefined-usage vendor pipes only one is the live event channel; the mouse thumb-grid buttons ride the primary mouse/keyboard HID (correctly unopened), not a vendor pipe; and the BlackWidow's consumer pipe stays silent for FN+F-row media while neuron holds driver-mode custody — the custody-complementarity of §9's input-model risk, observed.

## 6. Safety And Reliability Contracts

### 6.1 Arm Gates

There are two independent live gates, both owned in-process by `neuron-core/src/safety.rs`:

- Input arm gate: `neuron::action::arm_input`.
- Device write gate: `neuron::writes::set_writes_paused`.

The GUI combines them into four stances:

- Observe: writes paused, input disarmed.
- Device: writes enabled, input disarmed.
- Input: writes paused, input armed.
- Live: writes enabled, input armed.

Tests must never arm real input. The live dispatch worker starts only from `main`, not from UI tests.

`neuron-app --safe` and `neuron-cli run --safe` both start in Observe: input disarmed and device writes paused. The app selects that stance before opening device or macro services.

### 6.2 Hot Path Blocking

The hot path should not perform slow COM or device enumeration except where explicitly accepted:

- Mic tap detection uses `beacon::audio_cache` instead of querying Core Audio inline.
- Dispatch only captures macro context if a matched action needs context.
- Command-capable live writes use `DeviceSession` to avoid repeated HID enumeration and recover once from stale cached handles.
- `ProfileSwitch` and `ProfileCycle` call `Profile::apply_with_session` so device/profile intents stay on the live `DeviceSession`; named/per-LED lighting enumerates lit devices once and opens the captured HID paths directly because the lighting canvas may span multiple physical devices.
- Foreground app switching still queries the active app from the live worker on a throttled cadence; this is accepted polling for now and should move behind a platform event hook if app-focus switching becomes latency- or power-sensitive.
- Device handles are opened, used, and dropped for UI operations rather than stored in shared GUI state.
- Long-running lighting animations use their own stop flag and worker.

### 6.3 Crash And Stall Visibility

The app uses a flight recorder and crash log to turn silent failures into visible state:

- Rust panics log message, location, backtrace, and flight trace.
- Native faults log SEH code/address and flight trace.
- Windows application restart can relaunch the app after crash/hang.
- The UI heartbeat watches organ heartbeats and surfaces stalled dispatch/weave workers on a slower cadence than the tray/hotkey pump.
- Worker loops that own core interaction are panic-walled and continue where possible.

### 6.3.1 Self-Update

`neuron::update` (core) holds the logic; `neuron-app/src/updater.rs` is one `neuron-updater` worker that sleeps on a condvar (naps of at most 15 min, so a deadline passed during system sleep is seen soon after resume) and posts finished views to the UI with `invoke_from_event_loop`.

- **Trust.** A release carries `neuron-update.json` and `neuron-update.json.sig`: Ed25519 over `neuron-update-manifest-v1\n` plus the file's exact bytes, verified with the key in `update/release-key.pub` before the JSON is parsed. The manifest names the version, the release-notes section (markdown, so the notes are signed), notes media (path, size, SHA-256) and per-platform assets (`windows-x86_64-setup`, `windows-x86_64-portable`, `linux-x86_64`). Downgrades, the same version and a version that rolled back are never offered. Asset URLs must sit under the repository's release download prefix and match the listing's size. Notes media are WebP, PNG, GIF or JPEG. The off-thread decoder caps image dimensions, animation frame counts and cumulative decoded pixels. A visible animation retains encoded data and posts at most one pending frame to Slint.
- **Transport.** `GET /repos/worflor/neuron/releases/latest` with `If-None-Match`; a 304 re-verifies the cached manifest in `update/manifest/`. 403/429 with an exhausted limit records `retry_at`. Failures back off from 15 min, doubling to 12 h. Downloads go to `<name>.part`, resume with `Range`, restart on a 200, and are renamed only after size and hash match; a mismatch deletes the partial file.
- **Who may update.** `policy::availability`: off for Steam (the `steam` feature, `steam_appid.txt`, `SteamAppId`), source builds (a cargo `target` ancestor), builds without `NEURON_RELEASE_BUILD` (set by the packaging scripts), `NEURON_NO_UPDATE`, and copies that are neither Setup-managed (`unins000.exe`) nor marked portable. An elevated process refuses to install.
- **Install.** A detached wrapper holds a per-attempt lock under `update/handoff/`. Launch recovery waits for the wrapper to release the lock after failure. Setup can relaunch once it publishes a successful outcome. The handoff and probation records identify the install directory so another copy sharing the run root cannot consume them. Setup copies run the verified setup with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=`. Setup signals the tray's shutdown event, provisions the broker, and writes the updater outcome before restarting the tray. Portable copies quit once the wrapper takes ownership. The wrapper then runs the release's verified `neuron-update` script, records the exit code, and relaunches the installed app. The pending record survives a nonzero exit so the next launch can report the failure and place a target whose files landed on probation. The app, CLI, launch guard, and rollback wrapper serialize changes to `update/state.json` with one cross-process lock. Checks update their cache and schedule fields only if another check has left those fields unchanged.
- **Never brick.** The updater stages program files under `update/previous/<version>/`. Portable payload paths and hashes come from the verified archive. Setup backs up its program directory and uses the signed payload list from the companion Windows ZIP to track introduced files. The list excludes the portable marker. Older Setup manifests supply no introduced-file list. The incoming version's probation is part of its pending handoff until that version launches. A chained install records the running files' digests separately from the older rollback copy. A failed attempt with unchanged files preserves the running version's probation. A partial install retains the attempt and restores the proven version before ordinary startup. `guard::on_launch` counts probationary launches before touching devices. A clean quit uncounts one, and 60 s after dispatch and tray start proves the build on the UI thread and deletes the kept copy. SIGTERM, SIGINT and SIGHUP on Linux, and a Windows session end, count as clean quits (`update::signals`). A third unproven launch delegates restoration to a detached wrapper. It removes only regular payload files absent before installation whose content still matches the package, restores the executable last, commits the rollback notice and skip record, then relaunches. A failed restore leaves the rollback pending for the next launch and blocks ordinary startup. The rollback keeps the failed build's crash log when available. The previous version shows a notice and report link.
- **Releases.** After packaging, the release workflow's Windows job runs `neuron-release manifest` (built with the CLI) with the `NEURON_UPDATE_SIGNING_KEY` secret of the `release` environment (which only `v*` tags may enter, so pull requests, forks and branch runs never see it; a manual test build runs outside it, unsigned), verifies the result, and the publish job attaches both files. `neuron-release` refuses a key whose public half is not the compiled-in one; a tag push without the secret fails. Key generation is `neuron-release keygen`, which writes to `%USERPROFILE%\.neuron\release-signing\` and refuses to replace an existing key. The app writes each updater view to `update/live.json`; `neuron update` reads it and sends `livesync::Command::Update` (check, install, preview, end preview), which the app hands to the updater as the pill's own requests. A preview runs on its own thread with this build's notes and takes the pill's requests while it lasts, so it works in builds whose updater never starts. Opening the window asks for a check when the last one is over an hour old. The same job runs `neuron-release notes`, which takes the release title (`neuron vX.Y.Z — <tagline>`, the headline up to its first full stop or colon) and body from the version's `CHANGELOG.md` section, set inside `packaging/release-notes.md`. A tag without a section fails, so the changelog is the only source of a release's words, and the GitHub page shows what the in-app preview shows.
- **Notes that act.** A changelog item may carry `<!-- show: <target> -->` and `<!-- control: typeface -->` (`notes::directives`). Only the bundled copy keeps them: the manifest's notes and the GitHub body go through `notes::strip_directives`, so a build without the feature, reading them as an offer, never shows a dead button or the comment's text. `tour.rs` maps a target to a page and SYSTEM anchor, and the element there wraps itself in a `TourMark` with the same id; `tour::tests` fails on a directive the app cannot honour or a target with no mark. A landed version's notes open once: the worker's view carries `greet` until `update/state.json` records `greeted` for that version, and the window opens the drawer when `greet` and `window-shown` first hold together.

### 6.4 Ownership Rules

One `neuron-app` owns the devices per Windows session: `shutdown::Instance` holds the named mutex `Local\WofloLabs.Neuron.Instance`. A later launch signals the owner's show event and exits, unless the owner exits within the wait (3 s, or 30 s for a crash respawn). One-shot harness and Synapse-purge launches return before the claim.

Only one subsystem may own a physical trigger at a time:

- Press-to-bind sets `capture::CAPTURE_ACTIVE`; live dispatch tracks edges but fires nothing while capture is active.
- `EditorWeave` blocks beacon/live weave capture while the gesture/radial editor owns the cast trigger.
- Whiteboard and knockback publish active trigger ownership so live weave slots on the same key stand down.
- Beacon prompts preempt live weave but do not steal focus or synthesize input.

## 7. Persistence Model

Unless noted otherwise, files resolve under the **run root**:

| Data | File | Writer |
|---|---|---|
| GUI prefs & live lighting stack (incl. `dpi_flash_*` and `host_openrgb_client*`) | `app.toml` | `prefs.rs`, `glue.rs`, `manage.rs` |
| Device profiles (`dpi`, `dpi_stages`, `polling`, `brightness`, `lod`, binds, lighting) | `profiles/<name>.toml` | `profile.rs`, `runtime.rs` |
| Device-control bindings | `bindings.toml` | `bindings.rs`, CLI/manual paths |
| Imported/GUI rules | `profiles/<name>.rules.toml` per profile; `profiles/gui.rules.toml` for binds live on every profile | importer/editor paths |
| App focus rules | `apps.toml` | `profile.rs`, `runtime.rs`, `glue.rs` |
| Cast/radial/glyph action config | `cast.toml` | `editor.rs`, `glue.rs`; core `cast.rs` owns path/load/save |
| Feel/HyperShift timing | `feel.toml` | `feel.rs`, `glue.rs`; `controls.rs` reads it during `build_runtime` |
| Durable device feel intent (active DPI, stage table, `lod`) | `feel-intent.toml` | `feel_intent.rs`, `intent.rs`, `runtime.rs` |
| Device badges & emblem words | `badges.toml`; optional read-only `emblems.toml` | `badge.rs`, `setup.rs`, `glue.rs` |
| Device & controller definitions | `devices/*.toml`, `devices/auto/<dialect>-<pid>.toml` (`via-<vid>-<pid>.toml`), `layouts/*.toml` | `synth.rs`, `registry.rs`, `layout.rs` |
| Learned-keyboard lighting probe (report evidence, rewritten on adoption and on each check that got a clean answer) | `devices/auto/razer-<pid>.lighting.txt` | `lightprobe.rs`, `report.rs` |
| Learned-keyboard settle record (verdict, firmware, file digest, notes) | `devices/auto/<dialect>-<pid>.settle.toml` | `calibrate.rs` |
| Saved lighting effects (kept shares land here too, marked `origin = "imported"` with the sender's `credit`) | `effects/*.toml` | `user_effects.rs`, `share.rs`, `light_metadata.rs` |
| Palette library (named spectra in display order, each `mine` or `imported`) | `palettes.toml` | `palettes.rs`, `glue/library.rs` |
| Shares waiting for the app (from `neuron://` or a double-clicked file; taken once, stale after two minutes) | `inbox/*.share` | `share.rs`, `neuron-app/src/main.rs` |
| Gesture vault | `gestures.json` | `gesture.rs`, `glue.rs` |
| Macro scripts, options & state | `macros/scripts/*.py`, `macros/options/*.json`; per-macro store in user local data `macro_state/<id>.json` (`NEURON_MACRO_STATE`) | `macro_host.rs`, macro editor |
| Colour model overrides & pick journal | optional `models/colour-model.lumacore`, `models/colour-taste.lumataste`; `models/picker-sessions.jsonl` | `learned.rs`, `glue/colorsense.rs` |
| Chroma lab per-game state & captures | `chroma/<exe>.toml`, `chroma/captures/` | `chroma_lab.rs` |
| Overlay & instrument state | `board.toml`, `glance.toml`, `runtime/twin.knbk` | `whiteboard.rs`, `glance.rs`, `knockback.rs` |
| Durable pockets & screenshots | `runtime/pockets/`, `screenshots/` | `pocket.rs`, `screenshot.rs` |
| Device backups | `backups/*.json` | `runtime.rs`, `backup.rs` |
| Reliability log (appended by crash paths; past 8 MiB, cut back at startup to its newest 4 MiB of whole stories) | `neuron-crash.log` | `flight.rs`, panic/native hooks |
| Updater record, downloads & kept copy | `update/state.json`, `update/manifest/`, `update/downloads/`, `update/media/`, `update/previous/<version>/`, `update/handoff/` | `neuron::update`, `updater.rs` |

Runtime state that can be recomputed should not be persisted as truth. The UI should seed from device/config truth at install and after invalidating operations.

## 8. Current Test Surface

The gate is `.\validate.ps1` (`-Mode full` adds clippy, the feature matrix and a release build);
CI runs the same script. Under `cfg(test)` the transport is deny-by-default, so no test reaches
real hardware, and no test arms real input. Anything the suite cannot see (hardware, GUI
behavior, audio) is verified by running the app; see AGENTS.md.

Primary commands:

```powershell
cargo test --workspace
cargo test -p neuron
cargo test -p neuron-app
cargo test -p neuron-cli
cargo test -p engram
```

Useful focused checks:

```powershell
cargo test -p neuron-app runtime_loads_headless
cargo test -p neuron-app apptest
cargo test -p neuron-app diagnostics_yield_verdicts_without_hardware
cargo test -p neuron build_runtime_folds_every_source_into_one_engine
cargo test -p neuron-cli tests_never_arm_input
```

Coverage that already exists:

- Engine resolution, held layers, app-focus matching, rule serialization, and arm-gated actions.
- Shared `DispatchExecutor` behavior, including echo replay through the same turbo-aware path.
- Shared device/profile intent routing in `neuron-core/src/intent.rs`.
- Controls runtime assembly from bindings/cast/app rules/sidecars.
- Profile parsing/apply helpers and cycle index behavior.
- Device write payload builders and gated unsupported writes.
- Slint callback smoke and state-drive tests in `crates/neuron-app/src/apptest.rs`, including a render smoke that draws the lighting page with the software renderer, hovers a pairing chip and fails on a Slint binding loop (which only fires when the element is drawn in the state that reads it).
- Runtime diagnostics behavior without hardware.
- Macro Host protocol/e2e tests, including opt-in system-Python fallback for tests.
- Gesture/radial/rhythm/twin/scene/overlay helper tests.
- Engram integration tests.

Invariants pinned by a named test (start here when changing the matching code):

- A config edit plus `LiveCommand::Reload` plus one `live_tick` changes what the live engine resolves: `dispatch::tests::reload_consumes_a_config_edit`. The worker's logic is `live_edge` / `live_tick` over a `LiveCtx` (`LiveCtx::for_tests`); inject, reload-clear, latch reconcile and a disconnected command channel are pinned by `inject_fires_through_the_same_engine`, `reload_clears_held_state`, `hypershift_latch_reconciles`, `tick_survives_command_channel_disconnect`.
- The four safety stances, their gate pairs and gate independence: `safety.rs` tests (no real input is armed; globals are restored by an RAII guard).
- `DeviceSession::with_writable` retries a stale handle once and re-handshakes: `device.rs` tests, e.g. `with_writable_retries_once_recovers_from_a_stale_handle_and_rehandshakes`.
- Beacon trigger ownership: predicates in `beacon.rs` tests. Persistence paths and a save sample: `testsupport.rs`. Startup ordering is `debug_assert` contracts in `main.rs` (`glue::ui_installed` before `hidwatch::start`, `host::start_attempted` before `build_window`).
- A killed macro sidecar leaves dispatch non-blocking and recovers: `tests/macro_host_respawn.rs`.
- Two handles never cross-read replies on one pipe: `dialect::tests::two_handles_never_cross_read_replies_on_one_pipe`. The host writer's pause gate parks the stream: `writer.rs::pauser_actually_parks_the_stream_not_just_documents_it`. No bare poison `unwrap` in production code: `testsupport.rs` `conventions::no_bare_poison_unwraps_in_production_code`.
- Layout bleed and unbounded text in `.slint`: `uilint.rs`; layout children outside their layout in drawn test frames: `uifit.rs`.
- Every opcode has a ledger entry with evidence its grade can carry: `neuron-core/tests/protocol_ledger.rs`.

Still open:

- A deterministic no-hardware transport fixture proving device-bound diagnostics skip rather than silently pass (diagnostics already report skip in practice; the fixture that PINS it is unwritten).

## 9. Architecture Risks

### Risk: Multiple Sources Of Runtime Truth

There are intentionally two runtime views: UI `AppRuntime` and live dispatch `controls::Runtime`. They synchronize through file saves plus `dispatch::request_reload`, explicit `LiveCommand`s for live-owned operations, and process-global gates for active profile/write/input state. `safety.rs` reduced the input/write gate split, but UI state, live state, active profile, and status projections can still drift. This remains the main place regressions will appear.

Mitigation:

- Every config write that affects dispatch must call `request_reload`.
- Tests should cover representative save/reload paths, not only pure parsers.
- UI active-profile and live active-profile updates must continue using `glue::note_live_profile` and `neuron::profile::set_active`.

### Risk: UI Thread I/O

Most UI callbacks call short HID/Core Audio operations directly through `AppRuntime` or `mic.rs`; manual profile apply is the important exception and now uses `LiveCommand::ApplyProfile`. Direct explicit operations keep the code simple and match the CLI style, but bad endpoints and sleeping wireless devices can stall user-visible Slint work. The live dispatch path already avoids the worst version of this by using cached audio state and `DeviceSession`.

Mitigation:

- Keep direct UI-thread I/O limited to explicit button/slider actions.
- Move any repeated polling or fragile endpoint reads into a cache/worker before using them in hot UI refreshes.
- Status lines should say when a device is asleep or unavailable instead of retrying indefinitely.

### Risk: Hidden Worker Death

The design now has good stall visibility, but long-lived workers remain the operational core. A dead weave presenter or dispatch worker makes the app look alive while the core loop is gone.

Mitigation:

- Keep flight heartbeats on every blocking wait/capture path.
- Keep worker loops panic-walled.
- Prefer status surfacing over silent retry loops.
- `LiveRuntime` has explicit stop/join semantics; beacon, audio-cache, and overlay helpers are process-lifetime workers and should remain simple, panic-walled, and heartbeat-visible.

### Risk: Blocking APIs In Input Paths

Core Audio, device enumeration, DWM, and shell APIs can hang. The GUI live dispatch path has moved mic reads into a cache, uses `DeviceSession` for command-capable live device writes, and treats overlay/window paths as instrument-specific. The CLI daemon still polls Core Audio directly, and UI callbacks still perform explicit HID/Core Audio operations on the Slint thread.

Mitigation:

- Do not add COM/device enumeration to dispatch event handlers.
- Keep GUI dispatch on cached audio and `DeviceSession`; move CLI mic tap detection to the same cache/worker model if the CLI remains a daily-driver path.
- Snapshot expensive state at instrument activation, not every frame.
- Keep hot path timeout/cancel predicates cheap.

### Risk: Unsafe/App-Level Power

Neuron deliberately keeps a full-power RAW Python tier and can synthesize input. BOUND reduces ambient authority by routing ordinary macros through explicit capabilities, but it is not a hostile-code sandbox. The protection model is source-visible authority, process separation, host-side gates, and fail-closed broker semantics.

Mitigation:

- Maintain disarmed default for tests and non-live paths.
- Keep host-side effect gating covered independently of Python helper checks.
- Keep BOUND and RAW in separate interpreters and preserve the BOUND → RAW invocation prohibition.
- Treat `# neuron: raw` and raw shell strings as explicit trusted escape hatches.
- Prefer structured broker capabilities for new effects instead of expanding BOUND ambient authority.
- UI should derive authority from source and make BOUND/RAW plus observe/device/input/live stance obvious.

### Risk: Cross-Platform Runtime Boundary

The core HID path identity is backend-owned. Linux has hidraw, evdev/uinput input capture and synthesis, a GTK/Cairo overlay, and PulseAudio-compatible control and capture. The hidraw path was verified on real Razer hardware during parity development (Fedora 44 / GNOME 50: enumeration, `info`, `battery`, DPI, polling and brightness each read back the value written — see `docs/STATUS.md`); it has not yet been re-verified on the merged tree (no device attached at merge QA, 2026-12-06). The evdev/uinput path is verified on real input hardware and against a live compositor, but not against a Razer device specifically, and overlay placement depends on the compositor. The app must report unavailable live input when device access is missing rather than claiming it is armed.

Mitigation:

- Keep platform capability reporting explicit in the UI and CLI.
- Keep opaque backend-owned device identity when adding another HID transport.
- Keep platform-specific hooks, Raw Input, purge/admin helpers, and COM audio behind clear modules/features.

**Cross-platform readiness on `main`:**

| Subsystem | Current state | Remaining check |
|---|---|---|
| Engine and trigger resolution | Portable core | Keep platform effects behind existing seams. |
| HID transport | Windows verified; Linux hidraw exercised on real Razer hardware pre-merge (read-backs on Fedora 44), re-verification pending a device | Re-run after any transport change; the evdev/uinput path is not Razer-specific. |
| Main GUI and tray | Windows daily-driven; Linux Slint window and GTK tray exercised live on Fedora 44 / GNOME 50.5 | Keep exercising Linux desktop behavior per release. |
| OS audio control | Windows implemented; Linux pactl/parec backend integrated and desktop-exercised | Keep both honest read-backs on change. |
| Live input and dispatch | Windows implemented | Linux evdev/uinput verified on real input hardware and a live compositor; test with a Razer device specifically. |
| Overlays and window instruments | Windows implemented; Linux GTK/Cairo renderer mirrors the shared card/weave spec (Windows material pipeline absent; weave instruments refuse honestly off-Windows until a Linux cast capture lands) | Compositor placement testing per desktop (layer-shell where available, X11 popup otherwise). |
| macOS | No backend | Transport, input, audio, surfaces and window management. |

### Risk: Docs Drift

Feature-level design notes are implementation plans, not the source of truth for the app architecture. The README is product narrative plus user-facing architecture, but it is too broad to serve as implementation TDD.

Mitigation:

- Use this file as an architecture map and verify implementation details against the code.
- Keep feature-specific briefs under `docs/briefs/` but link their status to actual code.
- Update this TDD when new workers, config files, or dispatch sources are added.

### Risk: Device Input Model Is Partial

`DeviceDef` models lighting geometry richly (rows/cols/effects/key-cell map). Its input side is narrower: `[[buttons]]` lists only the firmware-assignable buttons (on-device id and stock usage), `custody` says whether neuron keeps the device in driver or normal mode, and `fn_binds`, `side_plates` and `side_plate_binds` carry the Fn row and plate maps. There is no table of every button or key a device exposes. `EventKind`, the registry's vocabulary for device-pushed events, has exactly one variant (`MuteState`); the other pushed events (04-family macro/DPI/scroll buttons, `05` DPI/scroll/power/plate) are a hardcoded vocabulary in `hidwatch.rs`, not evidence-typed registry data. Two consequences follow. (1) **New non-standard hardware needs hand-work** the discovery path can't cover: a novel keyboard geometry mis-places vitals/reactive lighting (the `razer_key_cell` map in `lighting.rs` is one family-standard ANSI 6×22 convention, not per-device data), and a new event class has nowhere to be named. (2) **What custody removes is not enumerated**: to read the macro keys neuron must take Razer driver-mode custody, which is the same act that stops the firmware handling FN combos, so the onboard fn-row/media layer goes dark unless neuron re-provides it (the BlackWidow consumer pipe emits nothing under driver custody; `fn_binds` is the re-provision for the Chroma V2). The def records which mode neuron holds, not the decisions inherited by opening a pipe.

Mitigation:

- Treat the hardcoded 04/05 decode in `hidwatch.rs` as a staging area, not the final home; the module header already flags this.
- A passive **report-shape ledger** is the tractable next artifact (not built): read-only-open the secondary/unclaimed pipes, dedupe seen report shapes per unit, mark decoded (matches a `Proven` vocab) vs unknown, and surface the unknowns for promotion. It is zero wire-risk (reads only).
- A per-device `[input]` block plus an expanded `EventKind` (evidence-typed like commands) is the larger move; design it as a *custody ledger* (what taking a pipe's custody removes from firmware), not just a button list.
- Until then, keep binding storage `(page, usage, pid)`-keyed and honest that it is disjoint from the device model.

### Risk: Silent Preference Fallback

`app.toml` intentionally defaults on missing or unparseable prefs so the app always boots. That is good for resilience, but it can hide corrupted preferences and make launch-mode/accent/Phoenix behavior look inexplicable.

Mitigation:

- Keep fallback behavior for boot.
- Surface parse fallback in diagnostics or reliability output if prefs become a frequent support issue.
- Preserve load-modify-save discipline so editing one preference does not clobber siblings.

## 10. Definition Of Daily-Driver Ready

Neuron is ready to replace Synapse for daily use when these checks are true on the target desk:

- App boots to tray and opens without flashing or losing config path.
- Connected devices enumerate and diagnostics report pass/skip/fail.
- DPI, polling, brightness, and chosen lighting effect apply and read back as expected.
- Writes-paused prevents all device writes from GUI and bound live actions.
- Input arm/disarm changes behavior immediately and mirrors to the macro sidecar.
- A new binding becomes live without app restart.
- A radial/glyph cast dispatches through the same live engine as a hardware control.
- Profile apply and app-focus profile switching update the active profile cursor.
- Macro save/check/test works, and beacon asks do not freeze the UI.
- Whiteboard/knockback/instrument sessions do not consume each other's trigger.
- Crash/stall logging is reachable from SYSTEM → HEALTH.

## 11. Related Docs

- [`../AGENTS.md`](../AGENTS.md): the orientation doc — the tree, the gates, the three
  hard invariants, and what "verified" has to mean before you claim it. Start there.
- [`GDD.md`](GDD.md): feature design. Every subsystem in depth, and why each is shaped
  the way it is. The counterpart to this document.
- [`PROTOCOL-HOST.md`](reference/PROTOCOL-HOST.md): the design record for `crates/neuron-host` —
  the ownership arbiter, the signal bus, the supervision model, and the wire formats
  each adapter speaks.
- [`STATUS.md`](STATUS.md): what actually works today, graded solid to barely-started.
  The honest counterweight to this document's "how it is designed to work".
- [`../README.md`](../README.md): the product front door, plus the proven / gated /
  absent device-write ledger.
- [`archive/`](archive/): dated snapshots. Not current, not authoritative.
