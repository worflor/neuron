# Neuron protocol host

> Written with LLM assistance. Verify behavior and wire details against the source.

The protocol host lets games and local tools drive lighting through Neuron while
Neuron's own profile lighting remains the base layer. It also connects to OBS
through obs-websocket. The implementation lives in
[`crates/neuron-host`](../../crates/neuron-host/src/lib.rs). The app starts it when
SYSTEM → CONNECTIONS is enabled; that switch is off by default. `NEURON_HOST`
overrides the preference for development.

This document describes the current design and its limits. For overall feature
maturity, see [STATUS.md](../STATUS.md). The code is the source of truth for wire
details and current behavior.

## What runs today

| Component | Role | Current limit |
|---|---|---|
| [Arbiter](../../crates/neuron-host/src/arbiter.rs) | Resolves competing lighting layers by surface, priority and lease. | Ownership and teardown have tests, but need more live use across games and devices. |
| [Signal bus](../../crates/neuron-host/src/bus.rs) | Carries named, retained values to prefix subscribers. | Only implemented producers and consumers have live behavior. A signal name alone does not imply a game integration. |
| [Host shell](../../crates/neuron-host/src/shell.rs) | Runs the kernel on one thread, sweeps expired leases and restarts it after a contained fault. | Owners must reassert live content after a restart. There is no durable replay of live layers. |
| [Device writer](../../crates/neuron-host/src/writer.rs) | Serializes resolved lighting frames per surface, with frame deduplication and refresh. | Real device behavior still depends on the connected hardware and its transport. |
| [Chroma REST](../../crates/neuron-host/src/adapters/chroma.rs) | Serves local Chroma SDK requests on port 54235. | Live sessions pass on the final Windows build; richer interpretation and game-by-game compatibility need further checks. |
| [Chroma shared memory](../../crates/neuron-host/src/adapters/chroma_shm.rs) | Accepts the native shared-memory path used by some games on Windows. | The packaged protected broker creates the fixed global sections; the limited tray adopts them. A live game passed on the final Windows build. The REST face remains available without the broker. |
| [OpenRGB server](../../crates/neuron-host/src/adapters/openrgb.rs) | Accepts OpenRGB SDK clients on port 6742 (`exportable_surfaces` excludes `openrgb-remote:*`). | Local loopback server; tested against unit and TCP client tests. |
| [OpenRGB client](../../crates/neuron-host/src/net.rs) | Connects out to an external OpenRGB SDK server (`v0`–`v5`, Direct/Custom switch, `DEVICE_LIST_UPDATED` hotplug), exposes non-echo devices as `openrgb-remote:*` surfaces, and enforces 3-layer loop avoidance. | Experimental: passes unit and mock-server integration tests; not yet run against a live external OpenRGB server or third-party hardware. |
| [OBS client](../../crates/neuron-host/src/adapters/obs.rs) | Connects to local obs-websocket v5, sends requests and publishes OBS events. | Requires OBS's websocket server and its configured credentials. |

The app exposes connection status on the SYSTEM page. The CONNECTIONS control
can change the host state at runtime unless `NEURON_HOST` overrides it.

Windows packages include the protected native Chroma broker. Install, repair, removal and stale
transaction recovery share one protected machine-wide transaction lock; the broker directory is
published with a same-volume no-replace rename. Before replacing app files,
the installer and update helper set it up automatically after one UAC prompt. A portable
copy requests the same prompt when Connections first needs the native global objects.
The task runs as SYSTEM at startup; the regular tray and macros remain at Limited privilege.
A standard Windows account can approve the prompt using a different administrator
account. Declining it cancels an installer run before the per-user payload changes. A
portable copy stays open and retains Chroma REST and OpenRGB without the native
shared-memory face. Matching repeat installs reuse the verified broker without another
prompt.

On a successful upgrade from the Connections card, the tray releases its legacy native
Chroma session so the new broker can create the WYVRN ring. The tray reconnects when the
sections are available. Chroma REST remains available during the handoff.

### WYVRN runtime and catalog

Shipping WYVRN games hardcode `System32\RzChromatic64.dll`, check PE file version
`>= 2.0.2.0`, verify Authenticode signer `"Razer USA Ltd."`, and resolve
`PluginCoreInitSDK`, `PluginCoreSetEventName`, and `PluginCoreUnInit` (see
`WyvrnOfficial/CSDK_WyvrnSDK_GameSample`, `UnicodeWyvrnAPI.cpp` and
`VerifyLibrarySignature.cpp`). Neuron cannot replace or redistribute Razer's signed
DLL, so it inspects `System32\RzChromatic64.dll` read-only (PE version, `PluginCore*`
exports, and `WinVerifyTrust` Authenticode signer `"Razer USA Ltd."`, without loading or
executing the DLL) and surfaces missing, outdated (such as Synapse 3's `1.0.0.30`),
unsigned, or incomplete runtimes honestly under `SYSTEM → CONNECTIONS`, with a
**get Razer runtime** button that opens Razer's Chroma page
(`https://www.razer.com/chroma`) and an inline setup guide showing the standalone
**Razer Chroma App** flow (`RAZER CHROMA APP` only — no Synapse 4, decline Cortex,
click the unaccented **Continue as Guest** option on sign-in, then **stop Razer** to
set Razer services to `Manual` while keeping `RzChromatic64.dll`, and restart any
already-open game). Note that Razer's installer removes Synapse 3.

On 2026-12-31, this zero-account flow was verified live on Windows 11 with **Marvel
Rivals** (`-EnableChroma`, PID `22856`): **Razer Chroma App `4.0.896`** installed
Razer-signed `System32\RzChromatic64.dll` **`2.3.5.0`** (`CN=Razer USA Ltd.`), all 8
Razer services were stopped and set to `Manual` with 0 Razer processes running, and
UTF-16LE records flowed into `Global\{280F4D44-6AC8-4B21-9F33-EFD0548D76B4}`
driving keyboard RGB, Wii U Pro ERM rumble, and Switch Pro HD Rumble. Per-device
visitor haptic toggles and gain sliders live under `LIGHTING → VISITORS`. Whether
Razer's uninstaller retains `System32\RzChromatic64.dll` after uninstalling Razer
Chroma App has not been tested yet.

For the per-game `WYVRN.config` / `.chroma` / `.haps` catalog, Neuron checks in order:

1. Local vendor `Interhaptics\HapticFolders` directories (if installed).
2. An opt-in cached download at `%LOCALAPPDATA%\neuron\wyvrn-catalog\<version>`,
   fetched or updated only when the user clicks **fetch catalog** / **update catalog**
   in `SYSTEM → CONNECTIONS` (HTTPS-only
   `https://apps.razer.com/hapticfolders/manifest.json`, SHA-256 verified before
   extraction, path-traversal/symlink/size-capped, stale-temp and superseded-version
   pruning, hot-reloading any active game without restarting it).
3. User overlays in `%APPDATA%\neuron\wyvrn`, which always take precedence.

Wideband controllers that register on both haptic surfaces (such as Switch Pro HD
Rumble) receive body-targeted wideband frames once instead of `Head` frames followed
by ERM rumble clobbering.

The broker and startup task are machine-wide. One Windows user owns their installation;
the installer, updater, and uninstaller refuse to replace or remove another user's copy.
Separate per-user Neuron installations on the same machine are not supported yet.

For source builds or manual recovery, the same protected setup can be run from a
64-bit administrator PowerShell after verifying the package:

```powershell
$package = 'C:\path\to\unpacked\neuron'
$binary = Join-Path $package 'neuron-chroma-broker.exe'
$hash = (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash
$owner = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
& (Join-Path $package 'install-chroma-broker.ps1') -BinaryPath $binary -ExpectedSha256 $hash -OwnerSid $owner
```

For a source build, run:

```powershell
cargo build --release -p neuron-host --features bridge --bin neuron-chroma-broker
```

Then use the install command above with the binary under `target/release` and the
script under `packaging/windows`. Setup verifies the binary hash, protects the Program
Files copy and the SYSTEM startup task from limited-user edits, and starts the broker.
The broker holds only the fixed section handles. The tray retries native attachment
when the broker starts after it.

Neuron’s tray and protocol processing run without administrator privileges. The Windows
broker only creates and holds the fixed native Chroma sections; frame parsing,
lighting arbitration, and device access remain in the regular runtime. The broker must
not load user configuration, execute macros, accept general commands, or become a shared
privileged backend for other features.

## Local Chroma lab

The `bridge` test suite uses captured native section bytes and synthetic local objects. It can
exercise the broker-to-reader mapping contract and frame decoder without starting a game or
claiming the live `Global\` Chroma names:

```powershell
cargo test -p neuron-host --features bridge synthetic_mapping_snapshot_decodes_frame -- --nocapture
cargo test -p neuron-host --features bridge
```

The first test seeds a uniquely named `Local\` mapping, writes a captured keyboard frame through
a second handle, and checks the raw snapshot, decoded colors, and public RGB API. The broader
suite covers REST sessions, leases, effects, shared-memory parsing, teardown, and resource limits.
With a live broker and tray present, these read-only checks confirm section access and native
server ownership; the snapshot reports current activity:

```powershell
cargo test -p neuron-host --features bridge chroma_broker_seeded_sections_present -- --ignored --nocapture
cargo test -p neuron-host --features bridge chroma_live_mask_worn -- --ignored --nocapture
cargo test -p neuron-host --features bridge chroma_peek -- --ignored --nocapture
```

These tests establish the local protocol boundaries. The final installed Windows build also
received native traffic from a live Chroma game; additional titles remain compatibility checks.

## Ownership and recovery

An adapter claims a lighting surface with an owner, priority, content and
lease. The arbiter resolves the visible frame. Neuron's profile lighting is
the base layer; a game or tool can paint above it without writing directly to
the device.

Chroma REST accepts native localhost clients. It rejects requests with browser origin or Fetch
Metadata headers, and registration requests that declare a media type must declare JSON.
Each partial request has a fixed completion deadline measured from its first bytes.
Native Chroma shared memory is a separate compatibility channel. The vendor client opens global
objects with full access, so local processes that can open those objects can alter their contents.
Chroma REST sessions use a 15-second lease. Effect writes and heartbeats
refresh it. When a session stops, the lease expires and its claim is released.
Native Chroma can retain the last frame in shared memory after a game exits.
A class can paint after its frame advances or its write timestamp matches
the current client registration. The first retained frame alone does not
establish activity. When native game paint
fades out, the configured base shows through. LEDs with no base finish the
fade to black so the device cannot retain the game's last colour.
OpenRGB has no protocol heartbeat, so its claims remain for the connection
and release on disconnect. The shell also sweeps expired leases independently
of frame rendering and publishes release events on the bus.

The kernel owns no sockets or device handles. Adapters and the writer communicate
through a channel-backed host handle. On a contained kernel fault, the shell
recreates declared surfaces. Each owner must then reassert its content. A
data journal cannot reconstruct the live rendering closures used by the app
and adapters. The [governor](../../crates/neuron-host/src/governor.rs) limits
restarts and escalates repeated faults. Host calls have bounded waits, so a
stalled render cannot block a caller indefinitely.

## Adapter boundary

Adapters decode protocol requests into host claims and signals. The socket
pumps are separate from the parsers, which lets protocol messages be tested
without a live network or device. The writer is the sole path for resolved
lighting frames to a surface. Device capability data determines which
surfaces and layouts the host can expose.

The current Chroma and OpenRGB listeners bind locally. The lighting protocols
do not expose Neuron's macro or process-spawn actions. Any future network
control surface for those actions needs authentication and scoped authority
before it can accept commands.

## Planned work

- Check Chroma REST and shared-memory behavior against more real games, including
  complex effects, disconnects and dynamic device changes.
- Exercise OpenRGB client mode (`OrgbClientConn`) against live external OpenRGB servers and real non-Razer hardware.
- Specify and version a Neuron control protocol before external clients rely
  on one. Authenticate commands that can synthesize input or launch programs.
- Evaluate telemetry and other adapters against a concrete use case, with
  state accuracy, latency and teardown tested before calling them supported.

Earlier protocol research included possible integrations with game telemetry,
MQTT, WLED, MIDI, OSC and other tools. Those are ideas, not shipped interfaces
or a release commitment.
