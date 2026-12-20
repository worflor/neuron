# neuron: state of the project

## the quick version

- **Windows beta:** this is the release you can download today. i use it on my Naga V2 Pro and BlackWidow Chroma V2 and don't run Synapse.
- **Other Razer devices:** neuron learns most of them on its own. the tables below say what's been checked on real hardware.
- **Beyond Razer:** gamepads, spellweaving, the radial, app profiles, clipboard tools and window actions run on ordinary Windows input, not device commands, so they don't depend on your gear's brand. a PowerA gamepad has been tested for input and rumble on Windows. Logitech mice and keyboards, QMK keyboards with VIA, and Windows Dynamic Lighting (LampArray) devices are learned too; what each one reads is under device adoption below.
- **Linux:** the app and CLI build from source with the full runtime (hidraw, evdev/uinput live input, GTK overlays, pactl audio); device writes were exercised on Razer hardware during parity development and are being re-verified on this branch. **macOS:** no backend.
- **Got different hardware?** press **check** on its row, then **report**, or [collect evidence yourself](reference/COMPATIBILITY-LAB.md#try-it-yourself).

The current downloadable release is [v0.2.4](https://github.com/worflor/neuron/releases/tag/v0.2.4), published 2026-12-18 (Windows and Linux CI passed, and both packages passed checksum, signed-manifest and provenance checks). This page tracks v0.2.4 alongside current `main` ([`CHANGELOG.md`](../CHANGELOG.md)).

The Compatibility Lab inventories a machine's HID collections into a report you can read before sharing; it was checked against 30 collections across six Windows device groups. [How the Lab works](reference/COMPATIBILITY-LAB.md).

The table below grades what actually works. [The README](../README.md#honesty-proven-gated-absent) has the device-write ledger.

| grade | meaning |
|---|---|
| 🟢 solid | Daily-driven or directly tested on the named hardware. |
| 🟡 works, polishing | Usable, with recent changes or rough edges still being exercised. |
| 🟠 under-tested or partial | Implemented in part or not yet exercised enough to rely on broadly. |
| ⚪ planned | No working implementation yet. |

A row's grade changes only with evidence: name the hardware, the platform and the date, and
say what is still unverified. Mock and software-renderer results are recorded as such and never
raise a grade on their own. What changed in each release is in [`CHANGELOG.md`](../CHANGELOG.md).

## Your devices

reports from people trying neuron on hardware i don't have. each one is how a device gets supported, so thank you.

| device | reported by | what they saw | since then |
|---|---|---|---|
| BlackWidow V4 X (wired) | [@shinobun33t](https://github.com/worflor/neuron/issues/23), 2026-10-15 | detected; lighting and M keys didn't work | v0.1.7 fixes the M keys on a keyboard picked up after launch and the lighting region its generated file used. in v0.1.9, lighting goes to the backlight LED in openrazer's packet layout and adoption finds the control collection that answers lighting. not yet retried on a V4 X |
| BlackWidow V3 (wired) | [@kurakanai](https://github.com/worflor/neuron/issues/33), 2026-11-01 | hardware game mode worked; lighting and macros didn't; on 0.1.7 and 0.1.8 neuron said no device supports brightness | macros work on 0.1.8. in v0.1.9, adoption asks for the board's lighting at each transaction id (openrazer reads this board at 0x3F, neuron asked only at 0x1F) and on each control collection, and rebuilds the old generated file. not yet retried on a V3; its row's **check** shows what it answers |
| Basilisk V3 X HyperSpeed (USB receiver, Windows 11) | [@bettmitkasten-cell](https://github.com/worflor/neuron/issues/38#issuecomment-7628113494), 2026-12-11 | binds stopped after idle; putting driver mode back from 0 to 3 brought binds and HyperShift back across three sleeps | v0.2.3 wake recovery (`05 09 03`) was confirmed by @bettmitkasten-cell on #38 (2026-12-14). v0.2.4 follow-ups add Raw Input capture fan-out, HyperShift-only Left Click, bindable `0x52`/`0x50`/`0x57`, `0x0B/0x8B` LOD fallback + wake persistence, profile auto-refresh, and DPI flash colour cues (unit/mock/GUI-harness verified; new changes unverified on hardware) |
| Basilisk V3 (wired) | [@KaaaooS](https://github.com/worflor/neuron/issues/40), 2026-12-16 | Razer Basilisk V3 (`0x0099`) device report | Mouse-atlas-backed auto-synthesis produces `1x11` underglow on `if3` (`000C/0001`), whole-device `0x00` effects/frames (`spectrum = 0x03`, `wave = 0x04`), and `0x04` brightness (`mock-tested`; unverified on real Basilisk V3 hardware) |

got one of these, or something else? press **check** on its row for a read-only look at what it answers, then **report** to open a [device report](https://github.com/worflor/neuron/issues/new?template=device_report.yml) with the device and the check filled in.

## Feature status

| area | grade | evidence and limits |
|---|---|---|
| Device control | 🟡 works, polishing | DPI, polling, brightness, battery, scroll-stage selection and other reads are used on a Naga V2 Pro and BlackWidow Chroma V2. DPI, polling, brightness and scroll-stage setters require matching read-back; the scroll-stage cycle reads the device's own stage and enabled count (`15/80`, `15/81`, verified live 2026-09-29). The legacy BlackWidow brightness getter and write/read round-trip were checked on the attached board. Receive-frame validation passed mocks and read-only BlackWidow and awake Naga getters. |
| Naga side plates | 🟢 solid | The mouse reports plate swaps; Neuron debounces them and scopes binds to the seated plate. Detaching clears that layer. |
| Trigger → action dispatch | 🟢 solid | Binds, HyperShift layers and app-focus rules use one tested engine. |
| Keyboard Fn layer | 🟡 works, polishing | Driver mode hands Fn to the host, so Neuron re-creates it. On the BlackWidow Chroma V2, Fn+F2/F3 were verified live on 2026-11-08. Its row comes from the definition, and Fn+F10 toggles the firmware game mode. Media-key reports from V3/V4-class boards map to media keys, unverified on hardware. Synthesized keyboards get no Fn F-row; F9, F11 and F12 keep their plain key. |
| Clipboard transforms, pockets, history and screenshots | 🟠 under-tested | Text transforms (including one arm-gated Python macro), regex previews, named pockets, history and screen/window/region captures are implemented ([GDD](GDD.md#spellweaving)). On Windows, text transforms, four-format Pocket/history restore, image Pocket restore, window PNG/clipboard capture and region cancellation were exercised on 2026-10-01. Unverified: macro-backed transforms, region drag captures and broader app formats. Region selection needs the GUI; pockets cap at 128 MiB, history at 20 items / 16 MiB, transforms at 1 MiB, and CLI inspection at 16 MiB. |
| Lighting-layer, dial scroll, Undo | 🟠 under-tested | Inline layer edits, dial scroll (pointer or anchored) and the 20-entry Undo journal are implemented; headless runs have no compositor target, and auto switches or first empty-cursor applies aren't undoable. Layer edits and output-gain Undo were exercised on Windows on 2026-10-01; physical layer output, anchored window scrolling and mic-gain Undo remain unverified. |
| Controllers and any HID device | 🟠 under-tested | Windows and Linux sources ([how it works](GDD.md#controllers-and-anything-else-with-buttons)). GameInput covers Xbox-class pads, Raw Input covers other descriptors, a layout file from SDL's zlib driver covers Switch Pro, and the kernel evdev source covers Linux pads (positional face buttons, per-axis ranges, `FF_RUMBLE` motors); contradictory descriptor streams are dropped. Verified 2026-09-30 on a PowerA pad: HID background reading, quiet at rest, binds, stick-aimed radial, knob feel, and all four rumble motors (`neuron rumble --tour`). Other pads' motors stay behind `NEURON_HAPTICS_WRITE`; GameInput rumble refuses two identical VID:PID pads; Switch Pro start-up sits behind `NEURON_PAD_INIT`. Unverified: unplug release, Bluetooth pads, two identical pads, Switch Pro stream, and macOS (no source yet). Linux pads were exercised on a PowerA pad during parity development (sticks, buttons, rumble). |
| Firmware-performed binds | 🟠 under-tested | On a device with firmware button functions (Naga V2 Pro thumb grid), a key bind is written into the mouse and other binds ride a private F-key the hook swallows, handed out from F24 down and never shared between devices; a software-injected F-key (a hotkey tool) is never taken as one, but a physical macro pad sending the same F-key while it is assigned would be. The Naga is kept in normal mode, where those functions run. Verified live 2026-09-30 on the 12-button plate over the cable (a firmware `g`, a host scroll-stage cycle, factory restore on exit). A button two plates bind differently is planned for the seated plate, re-planned when the plate changes (unit-tested; not yet verified live). Not yet exercised: the dongle link, sleep/wake re-apply, the 6-button plate, press-to-bind capture of a bound key. |
| Host-side device binds | 🟡 works, polishing | For a key a device's firmware cannot perform, the keyboard hook decides which device sent it: a key only one connected device can send (a definition's buttons limit a mouse to its own keys) is exact, and a key several keyboards share goes to the one typed on last. Verified live 2026-11-08 (BlackWidow F8 bound to `g`). The first press after switching between two full keyboards can be misattributed. |
| Arm gate | 🟢 solid | The process starts disarmed, then a normal Windows GUI launch arms input when live dispatch starts so tray remaps work after logon and Windows crash recovery. `--safe` stays disarmed. Tests cannot arm input; device writes and synthesized input have separate controls. If a device's button functions cannot be verified (a sleeping wireless mouse), an armed stance shows "arming", retries every 5 s and arms once every device verifies stock. Checked 2026-12-03 on main with a Naga V2 Pro (wireless receiver): asleep at launch, the window showed at 4.3 s with input held; awake, the check passed at launch and side-plate binds fired. |
| Audio control | 🟢 solid | Mute, gain and output switching use the OS mixer. Also tested with the BlackShark V2 and its included USB sound card, and the Seiren V3 Mini; these have no extra device-specific Neuron controls. |
| Synapse import, purge and discover | 🟢 solid | Plaintext export import, Windows purge and device discovery are implemented. Encrypted Synapse cloud profiles are not supported; a Synapse 3 layout is read instead from the mapping log its service writes, which holds only what the last Synapse session set (keys and mouse buttons; macros, modifier chords and DKM-addressed buttons are reported, not imported). |
| Notifications | 🟢 solid | Visual cards and optional audio confirm committed changes. |
| Sharing | 🟠 early | Paste codes, `.neuronshare` files, `neuron://` links and the palette shelf are implemented ([GDD](GDD.md#lighting)), covered by codec, CLI and software-renderer frame tests. [woflo.dev/neuron/share/](https://woflo.dev/neuron/share/) decoded real links in a local browser on 2026-12-02, and installed v0.2.0 opened `neuron://`, `.neuronshare` and pasted links with surrounding chat text, kept a palette, and streamed `try` to a BlackWidow Chroma V2 until `put back`. Unverified: a real chat client or sending between two people; macros, profiles and QR cards are not part of it yet. |
| Profiles | 🟡 works, polishing | Capture, apply, rename and app-based switching are implemented. A profile groups settings, lighting and binds; lifecycle edge cases are fixed and need continued use. |
| Device adoption | 🟡 works, polishing | Neuron learns unfamiliar `razer_report`, Logitech HID++ (direct or receiver, 20-byte `0x11` and descriptor-qualified `0x12` up to 256 bytes), QMK/VIA/VialRGB, and HID LampArray (Windows Dynamic Lighting) devices when plugged in. Naga V2 Pro and BlackWidow Chroma V2 are hardware-verified; Basilisk V3 (`0x0099`) uses mouse-atlas-backed auto-synthesis (`1x11` underglow, `if3` `000C/0001`, whole-device `0x00` effects/frames with `spectrum=0x03`/`wave=0x04`, `0x04` brightness); atlas keyboards/mice use openrazer/OpenRGB/SignalRGB geometry (128 keyboard PIDs checked in modelled firmware, 130 mouse PIDs checked only on Naga), stale unedited auto defs stay loaded offline and upgrade atomically only after a live probe succeeds, and learned keyboards settle lighting once by write/read-back (2026-11-18 checks: Chroma V2 answered all four txs, Naga's receiver reported asleep). Neither Logitech, VIA, LampArray, nor Basilisk V3 has run on real hardware (LampArray field placement checked 2026-12-03 against Windows Razer value-array collections and Microsoft's reference descriptor; also acts as fallback lighting for dark boards like #23 when Windows Dynamic Lighting is off). HID++ qualifies pipes by descriptor report IDs, reads battery via `0x1004` (including single-bit coarse fallback) → `0x1000` → `0x1001` 13-point Li-ion voltage curve, DPI via `0x2202` → `0x2201`, and Windows `WriteFile` zero-pads short output reports with byte-count validation; VIA brightness compensates `CHANNEL_RGB_MATRIX` `scale8` rounding, enforces convergence on read-back, and filters foreign frames in `vial_keyboard_id` (unit/mock-tested only). Limits: receivers expose only the first paired slot; HID++ indices aren't re-resolved on re-pairing; Logitech lighting switches mice to host mode (setting onboard DPI/profile aside until released); sleeping/replugged family devices wait for the next stream; non-Razer devices refuse Razer writes (VIA `0x0B` is a bootloader jump); Tartarus Pro and laptop keyboards refuse mode writes (source-derived). |
| Lighting | 🟡 works, polishing | Firmware effects, per-key frames, pattern × spectrum layers and live data layers are implemented ([GDD](GDD.md#lighting)). Scene fades checked on the owner's Windows setup; pairings and the OKLCh picker ran in the app and 400-step software-renderer tests (unverified on other hardware); Wildlife and Tidepool are not visually checked on real hardware. [Luma-T](https://huggingface.co/woflo/Luma-T) (v4.6 calibrated + taste head v7) ships offline and matched Luma's reference on 254/141 test requests and 47-request trained sets (2026-12-02), with ~10–60 ms CPU latency for 4–12 stops; spread calibration used simulated edits, and Luma studies found ~2-in-3 accuracy when speaking (weakest on companion edits). Built-in v4.6+head, off-thread UI answers, keyboard picker control, live pick-journal refit and strip squiggles/terrain helpfulness are not yet judged in everyday use. |
| Charging / battery colours | ⚪ planned | Battery telemetry and the Vitals lighting layer exist; charging-override control is not implemented. [OpenRazer's mouse override](https://github.com/openrazer/openrazer/blob/477f4d6d3ab7e9deb6310d5bd3742560c5cbe80d/driver/razermouse_driver.c#L1803) is a lead, not proof for any mouse or dock; no Razer dock has been tested, and firmware persistence is unknown. |
| Macros and beacons | 🟡 works, polishing | BOUND and RAW CPython workers start on demand and then stay warm. Ask/notify, persistent state, macro composition and a source-preserving block editor are implemented. [The API reference](reference/MACROS.md) covers every helper; long-run ergonomics need work. BOUND runs behind a runtime wall that refuses file, process, network and native access; RAW Python is unsandboxed. |
| Main GUI | 🟡 works, polishing | The Slint window defaults to FemtoVG/OpenGL. The software UI renderer is compiled in and can be forced with `NEURON_RENDERER=software`. The opt-in WGPU UI renderer builds, but measured idle CPU and memory were higher on the development machine; it does not accelerate overlays or material shading. Windows overlay instruments still compose pixels on the CPU. |
| Reliability and recovery | 🟡 works, polishing | Flight recorder, crash log and read-only diagnostics are wired. The bug report (SYSTEM and `neuron report bug`) writes a scrubbed folder and zip; the CLI path was run on Windows 2026-11-13, the app button's browser and clipboard hand-off is untested on Linux. Windows auto-relaunch is implemented but has not been exercised by a real crash or hang. |
| Onboard memory | 🟠 partial | Storage accounting and volatile writes work. Full onboard profile-slot persistence and scroll feel-curves are not complete. |
| Spellweaving at scale | 🟠 under-tested | Gesture recognition and radial dispatch work. Large glyph vaults and fully populated radial menus need sustained use. |
| Instruments | 🟠 uneven | Teleport, tether, whiteboard, glance, window actions, dial, knockback and control are present at different maturity levels. The whiteboard cannot save ink to disk yet. |
| CLI and headless daemon | 🟠 under-tested | The installed Windows CLI has driven real hardware and shares the GUI's core engine. Its broad command surface and daemon path have had less day-to-day use. |
| Protocol host | 🟠 early | Loopback Chroma REST, OpenRGB server + outbound OpenRGB SDK client (v0–v5, 3-layer loop avoidance, hotplug tracking), and the protected Windows Chroma shared-memory broker reach the arbiter ([architecture](reference/PROTOCOL-HOST.md)); a synthetic named-mapping test replays captured frames and the final installed build received live Chroma traffic from Overwatch, where the Chroma lab showed non-keyboard grids and saved scene names/alerts/actions across restarts (750-frame Overwatch regression suite, tuned on that game only). OpenRGB client mode and `HidSink`/`HealPolicy` fixes pass mock-server and unit tests. Unverified: live external OpenRGB servers/devices, scene alerts, bound actions, hiding, lens, `Game Light` layers and `.chroma` exports in a live match; non-keyboard layouts are checked only on static frames, parametric effects on synthetic records, and broader game support is planned. |
| Momentary mic | 🟠 under-tested | Press holds mute and release restores it. Config swaps, worker respawn and exit release held state; the path has had limited real-world use. |
| Install and update | 🟡 works, polishing | Clean install, running-tray update, portable updater and clean uninstall passed on the development machine (matching staging hashes, UAC broker install, Limited tray task, single-owner enforcement; not yet tested in a separate clean VM). Linux update logic has synthetic install/rollback/checksum tests, with no released package or native install run. |
| Linux | 🟠 partial | The source builds the CLI, daemon, GUI and host with the full runtime integrated: hidraw transport, evdev/uinput live input (grab/replay through the one dispatch pipeline), GTK/Cairo overlays mirroring the Windows cards, pactl/parec audio, the GNOME Desktop Bridge (`neuron seams` reports each seam honestly), and the packaging script. During parity development on Fedora 44 / GNOME 50 the hidraw path drove a real Naga V2 Pro and BlackWidow (enumeration, `info`, `battery`, DPI, polling and brightness each read back the value written; `neuron verify` found no drift) and a PowerA pad ran sticks/buttons/rumble; on the merged tree (2026-12-06, Fedora 44 / GNOME 50.5) the full validate gate passes and `neuron seams` answers live (bridge, focus/window verbs, screenshot path, audio, clipboard, pads), but no Razer device was attached that day, so device writes are re-verified pending a plugged-in device. The daemon stops cleanly on SIGTERM, a second launch hands over to the resident (show request), and `neuron status` sees the running app through the same shutdown-socket probe the app's own startup uses. The branch re-merged current `main` on 2026-12-18 (v0.2.3) and again on 2026-12-20 (v0.2.4: epoch-authorized ghost typing, wheel binds, LampArray, Basilisk wake restore, OpenRGB client mode); the full validate gate passes on Fedora 44, wheel binds were verified live through the kernel on synthetic evdev devices (coarse detents, hi-res accumulation, coarse ignored where hi-res is published), and Basilisk wake recovery keys by the Linux USB-ancestor grouping too. (The update-guard tests flake under full-suite parallel load on this box — reproduced on pristine `main` as well; they pass isolated and on re-run.) There's no released Linux download yet. |
| In-app updater | 🟠 under-tested | Conditional GitHub Releases checks, Ed25519-signed manifests, resumed SHA-256 downloads, rollback-on-failed-minute and `neuron update` are implemented ([GDD](GDD.md#updates)). Fake-server and scratch-dir Windows tests pass; published signatures/hashes/media checked on v0.1.8 (2026-11-14), v0.1.9 (2026-11-18) and v0.2.0 (2026-12-02), and v0.1.9 self-updated to v0.2.0 through Setup/UAC on Windows 11 on 2026-12-02. Unverified: live portable-tray handoff, Linux tarball update, and live Setup rollback. Pre-release tags are refused; off on source builds, Steam copies and `NEURON_NO_UPDATE`. |
| macOS | ⚪ planned | No backend or release build. |

For device-write evidence and feature gates, see the [README ledger](../README.md#honesty-proven-gated-absent). Something marked solid breaks? [file it](https://github.com/worflor/neuron/issues) with the device and the steps.

## Current engineering checks

v0.2.4 (2026-12-18): `./validate.ps1 -Mode full -Locked` passed locally, the Windows release workflow
passed `validate (full)`, and Windows and Linux CI passed on the tagged commit. Both the installer
and portable ZIP matched `SHA256SUMS.txt`, `neuron-release verify` accepted the signed manifest,
and `gh attestation verify` accepted both packages. Local `.\release.ps1` built 0.2.4 and relaunched
`neuron-app`, and `neuron --version` reported `0.2.4`. Unverified: OpenRGB client mode against a live
external OpenRGB server, the wired Basilisk V3 (#40) and Logitech HID++ / QMK/VIA (#2) on real hardware,
the #38 lift-off and capture fixes on a Basilisk V3 X HyperSpeed, and installing the published package
through Setup or the updater.

v0.2.3 (2026-12-13): `./validate.ps1 -Mode full -Locked` passed locally, the Windows release workflow
passed `validate (full)`, and Windows and Linux CI passed on the tagged commit. Both the installer
and portable ZIP matched `SHA256SUMS.txt`, `neuron-release verify` accepted the signed manifest,
and `gh attestation verify` accepted both packages. Local `.\release.ps1` built 0.2.3 and relaunched
`neuron-app`, and `neuron --version` reported `0.2.3`. Unverified: live wake recovery on a Basilisk
V3 X HyperSpeed (#38, #39) and installing the published package through Setup or the updater.

v0.2.2 (2026-12-09): `./validate.ps1 -Mode full -Locked` passed locally, and the Windows and Linux
CI jobs passed on the tagged commit. The release draft's installer matched `SHA256SUMS.txt` and
`gh attestation verify` accepted it. It was installed silently over v0.2.1; the installed app
relaunched, the CLI reported 0.2.2, found the attached Razer devices, listed the wheel controls and
offered `--pass-through`, and `neuron update check` saw v0.2.2 once published. Whole-notch wheel
binds, two-mouse scroll attribution and pass-through binds (#36) are unverified on hardware.

v0.2.1 (2026-12-09): `./validate.ps1 -Mode full -Locked` passed locally, and the Windows and Linux
CI jobs passed on the tagged commit. The release draft's installer matched `SHA256SUMS.txt` and
`gh attestation verify` accepted it. It was installed with its setup over an earlier 0.2.1 build;
the installed app and CLI reported 0.2.1, found both attached Razer devices, listed the wheel
controls, round-tripped a share code, and `neuron update check` saw v0.2.1 once published. The
wheel binds (#36) and the BlackWidow V4 X Dynamic Lighting path (#23) are unverified on hardware.

v0.2.0 (2026-12-02): `./validate.ps1 -Mode full -Locked` passed locally and in the release
workflow on Windows, and the Linux CI job passed on the tagged commit. From the published release,
`neuron-release verify` accepted the signed update manifest for both packages, both matched
`SHA256SUMS.txt`, `gh attestation verify` accepted the installer, and a Microsoft Defender scan of
the installer and the unpacked ZIP found nothing. It was installed through v0.1.9's updater.

v0.1.9 (2026-11-18): `./validate.ps1 -Mode full -Locked` passed locally and in the release
workflow on Windows, and the Linux CI job passed on the tagged commit. From the published release,
`neuron-release verify` accepted the signed update manifest for both packages, both matched
`SHA256SUMS.txt`, and `gh attestation verify` accepted the installer. Not yet checked for v0.1.9:
installing the published package, through Setup or the updater, and a Microsoft Defender scan of it.

v0.1.8 (2026-11-14): `./validate.ps1 -Mode full -Locked` passed locally and in the release
workflow on Windows, and the Linux CI job passed on the tagged commit. From the published release,
`neuron-release verify` accepted the signed update manifest for both packages, both matched
`SHA256SUMS.txt`, and `gh attestation verify` accepted the installer. Not yet checked for v0.1.8:
installing the published package on a Windows machine, and a Microsoft Defender scan of it.

v0.1.7 (2026-11-08): `./validate.ps1 -Mode full -Locked` passed in the release workflow on Windows,
and the Linux CI job passed on the tagged commit. The release was installed over v0.1.5 on the
owner's Windows 11 machine on 2026-11-08 through real UAC: the Chroma broker was replaced and
Microsoft Defender raised nothing. v0.1.7 also carries the unpublished v0.1.6, which stayed a
draft after Defender flagged its broker during installation testing.

Not yet verified: setup, update and uninstall in a clean Windows VM; native Chroma games after a
broker update; Linux device writes re-verified on the merged tree (exercised pre-merge, pending a plugged-in device); the BlackWidow V3 and V4 X keyboard lighting.
