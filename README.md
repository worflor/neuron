# neuron

**Your hardware. Beyond its software.**  
One control layer for your entire desk.

neuron is a free, open-source Windows app and CLI for DPI, polling, remapping, macros, and lighting across your desk. no account, no cloud, no telemetry, no kernel driver, no vendor SDK.

it started as my Razer Synapse replacement (i don't run Synapse anymore; neuron handles my Naga V2 Pro and BlackWidow Chroma V2 every day). it also speaks Chroma SDK and OpenRGB (server and client), learns Logitech HID++, QMK/VIA/VialRGB, and Windows Dynamic Lighting (LampArray), and uses ordinary Windows input on any brand. [proven vs experimental →](docs/STATUS.md)

beyond settings: layered lighting, an offline palette AI ([Luma-T](#luma-t-autocomplete-for-the-colour-picker)), [spellweaving](crates/neuron-core/src/spellweaving.rs) gestures, radial menus, Python macros, app-aware profiles, and a click-through whiteboard. everything runs through one `Trigger → Action` engine.

**[download for Windows](https://github.com/worflor/neuron/releases/latest)** · [FAQ & manual help](docs/FAQ.md) · [device support & status](docs/STATUS.md) · [help test yours](#help-neuron-on-your-hardware)

<p align="center"><img src="docs/media/hero-desktop.webp" alt="The neuron window on a desktop, with a spellweaving stroke mid-cast and three change confirmations in the corner" width="100%"></p>

| | |
|---|---|
| **status** | Windows beta, daily-driven on the Naga V2 Pro and BlackWidow Chroma V2. this README tracks `main`; latest download is [v0.3.0](https://github.com/worflor/neuron/releases/latest). [device status →](docs/STATUS.md) |
| **platforms** | Windows 10/11 download. Linux builds from source and hasn't run on real hardware yet. no macOS backend |
| **under the hood** | single `trigger → action` spine; cross-brand HID dialects + protocol hub, offline ML ([Luma-T](#luma-t-autocomplete-for-the-colour-picker)), [spellweaving](crates/neuron-core/src/spellweaving.rs) eigenmotion gestures built on [engram](https://github.com/worflor/engram) oscillator math ([integration brief](https://github.com/worflor/engram/blob/main/docs/AGENT-INTEGRATION.md)); [evidence ledger](crates/neuron-core/protocol/ledger.toml) |
| **docs** | [features (GDD)](docs/GDD.md) · [architecture (TDD)](docs/TDD.md) · [project status](docs/STATUS.md) · [Luma-T model card](https://huggingface.co/woflo/Luma-T) |
| **license** | mostly GPL-3.0-or-later with an exception; some research components have separate community-source terms. [details](LICENSE.md) |

---

## why this exists

i've been through Synapse 1, 2, 3... and then 4 showed up and wanted to tell me when to update my mouse software. i said nuh uh. i like my Razer hardware. i just got tired of what came with controlling it.

i wanted the basic stuff to work without an account, background clutter or having to fight a settings app. then i wanted better lighting. then i wanted to cast spells with my mouse, and somehow ended up training [Luma-T](#luma-t-autocomplete-for-the-colour-picker), a small neural network to help pick palette colours. you can probably see where this went :P


## the idea: `trigger → action`

everything in neuron is **one primitive**. *something happened* (a `Trigger`) so *do this* (an `Action`). that's the magic. a button press, a drawn glyph, a radial flick, the foreground app changing, a tap on your mic, a held hypershift layer are all `Trigger`s; a keystroke, a macro, a dpi cycle, a profile switch, a python script, "teleport to the other monitor" are all `Action`s.

because a drawn glyph and a button press are *the same kind of event*, anything you can bind to one you can bind to the other, and a new input source doesn't need a new pipeline to hang off. there is exactly one dispatch engine in here.

**press-to-bind anything and everything**: don't like my setup? make it yours.

<p align="center"><img src="docs/media/binds-direct.webp" alt="The input page: six binds, each a control on the left wired to an action on the right" width="100%"></p>

<p align="center"><img src="docs/media/controllers-badges.webp" alt="Pad, mouse, keyboard and headset binds side by side, with the device badge drawer open on a gamepad" width="100%"></p>

<table>
<tr>
<td width="50%"><img src="docs/media/radial-wheel.webp" alt="The radial wheel over the desktop, flicked toward the teleport wedge"></td>
<td width="50%"><img src="docs/media/weave-glyph-loop.webp" alt="A loop glyph being drawn while the predicted action, teleport, locks in"></td>
</tr>
</table>

[the full trigger and action tables →](docs/GDD.md#the-idea-trigger--action)

## coming from another tool or brand?

one lightweight app instead of a pile of vendor daemons. this table separates hardware-tested support from source-derived or bridged paths.

| if you're using / bringing | what neuron does today | evidence |
|---|---|---|
| **Razer Synapse** | DPI, stage cycles, polling (125–1000 Hz; hi-res up to 8 kHz gated), brightness, LOD, idle timer, scroll stages, Naga side plates, firmware thumb-grid binds, reactive lighting, plaintext Synapse import & service cleanup (where supported by the device) | **proven** on Naga V2 Pro & BlackWidow Chroma V2 (each for its own controls); Basilisk V3 X HS wake contributor-tested (follow-ups mock-tested); other Razer PIDs auto-adopted |
| **Logitech G HUB** (HID++ 2.0) | direct or receiver: name, battery, DPI reads, plus RAM-only per-key and zone RGB writes | **experimental** (source-derived; not yet run on hardware) |
| **QMK / VIA / VialRGB** | brightness reads and RAM-only per-key lighting | **experimental** (source-derived; not yet run on hardware) |
| **Windows Dynamic Lighting** (HID LampArray) | OS-standard RGB collection fallback (including keyboards whose vendor lighting is off or dark) | **experimental** (field placement checked on Windows; not yet run on hardware) |
| **OpenRGB-supported brands** (Redragon, Corsair, SteelSeries, ASUS, HyperX, etc.) | outbound **OpenRGB SDK client** (`v0`–`v5`, hotplug, 3-layer loop avoidance) pulls OpenRGB lighting devices in as `openrgb-remote:*` surfaces (lighting only, no device settings); also exposes an **OpenRGB server** | **experimental** (mock-tested; not yet run against a live OpenRGB server) |
| **Razer Chroma SDK games** | loopback REST (`54235`) and native Windows shared memory (protected broker) route game lighting into neuron's arbiter alongside your profile, on any surface neuron drives, plus a Chroma lab for alerts, recolouring, and hiding | **live-tested** on Overwatch (tuned on one game so far) |
| **any keyboard, mouse, or gamepad** | binds, HyperShift layers, app-aware profiles, radial wheel, spellweaving, audio/mic controls, screenshots, clipboard pockets, and rumble (Xbox/GameInput, Raw Input HID, Switch Pro layout). ordinary OS input only; not proprietary buttons, firmware settings, or lighting | **ordinary Windows input** (PowerA pad verified for input + rumble) |
| **OBS Studio** (`obs-websocket` v5) | `onair` reactive layer plus scene-switch, stream, and record actions | **implemented** |

don't see native support for your brand yet? plug it in anyway for binds, profiles, and gestures. if your gear already runs under OpenRGB (or you're coming from a lighting-only tool like SignalRGB), point neuron's OpenRGB client at a local OpenRGB server for cross-brand lighting (no SignalRGB integration). full matrix and limits live in [docs/STATUS.md](docs/STATUS.md).

## what it does

the short tour. each line links into [the feature doc](docs/GDD.md), which has the real depth.

| | |
|---|---|
| **[device control](docs/GDD.md#talks-to-your-gear)** | DPI and stage cycles, polling, brightness, scroll stages, lift-off, battery and idle settings, plus pushed hardware events (like Naga magnetic side-plate swaps) on supported hardware. |
| **[lighting](docs/GDD.md#lighting)** | layer effects (fire, shallow-water ripples, typing heat, an audio meter that moves to your music), gradients, blends, and typing reactions. build palettes with [Luma-T](#luma-t-autocomplete-for-the-colour-picker), paint per-key lighting, use live system data, and fade smoothly between looks. share a look or palette as a link a friend can open in a browser or in neuron. |
| **[buttons & profiles](docs/GDD.md#the-spine)** | remap supported controls, use four-stance HyperShift and Naga side-plate layers, and switch profiles automatically for different apps. |
| **[spellweaving & radial](docs/GDD.md#spellweaving)** | draw a glyph or flick a wheel to trigger the same actions as a button. teleport windows, summon tools, or draw on your screen with the click-through whiteboard. |
| **[macros & beacons](docs/GDD.md#macros--beacons)** | Python macros, a visual block editor, persistent state and on-screen questions from your scripts. BOUND by default, RAW when you want full Python. |
| **[audio & other actions](docs/reference/CLI.md#triggers-and-actions)** | bind mic mute/gain, output switching, clipboard cleanup, screenshots, undo and window actions to your controls. |
| **[Chroma & OpenRGB hub](docs/reference/PROTOCOL-HOST.md)** | opt-in Chroma SDK (REST + native shared memory) and OpenRGB server *and* outbound client connect games, external RGB servers, and non-Razer gear into one arbiter alongside your own lighting, plus a Chroma lab for game effects. |
| **[life after Synapse](docs/GDD.md#life-after-synapse)** | import supported Synapse exports, clean up its Windows services, and run read-only diagnostics on unfamiliar devices. |
| **[gamepads](docs/GDD.md#controllers-and-anything-else-with-buttons)** | buttons, sticks and triggers become binds. aim the radial with a stick and use rumble where verified on Windows. |
| **[app & CLI](docs/reference/CLI.md)** | use the app to set things up, or the CLI to drive the same engine by hand. configs stay on disk as plain TOML. |

### Luma-T: autocomplete for the colour picker

yes, the app built to escape a 2GB mouse driver now has an AI in the colour picker.

**[Luma-T](https://huggingface.co/woflo/Luma-T)** is a 663k-parameter generative colour palette model i trained for neuron, built right into its picker to collaborate with you while you edit and play with your lighting. it doesn't even need a GPU or an internet connection. two small models work side by side in real time: a **592k set transformer palette core** that imagines where your palette could go next, and a **70k taste model** that decides what's actually worth showing you. both fit in under 3 MB.

- **see what it's thinking.** colours that feel out of place get an amber squiggle, like a spellchecker's. behind the colour square, faint contour rings trace where stronger fits live, and hills along the hue bar point toward matching hues.
- **preview in an instant.** auto-predict suggestions for the colour you're editing land right inside the square as dots; full-palette adjustments appear as pills underneath. hover to try them live across your palette and gear, click to keep (or from the keyboard: `Tab` to preview, `Tab` or `Enter` to keep), `Esc` to let go, or `hold` any colour to lock it down.
- **only speaks when it beats yours.** the taste model measures every idea against leaving your palette untouched. if yours already wins, it stays quiet. hit `ask` (`more` for another round) whenever you want second opinions, or `roll` (`R`) to generate a cohesive palette around the colours you held or your own presets.
- **adapts to your taste.** every suggestion you keep or pass over shapes its taste right on your machine. turn it off anytime in preferences, or drop in your own model.

<p align="center"><img src="docs/media/lighting-aurora-loop.webp" alt="The lighting page: an aurora effect running on the keyboard render while every catalog tile plays its own preview" width="100%"></p>

<table>
<tr>
<td width="50%"><img src="docs/media/effect-fire-aurora.webp" alt="Fire running through the aurora gradient on a keyboard"><br><sub><b>fire</b> in aurora</sub></td>
<td width="50%"><img src="docs/media/effect-typing-heat-rainbow.webp" alt="Typing Heat in rainbow, a sentence spreading heat across the keys"><br><sub><b>typing heat</b> in rainbow, a sentence being typed</sub></td>
</tr>
<tr>
<td width="50%"><img src="docs/media/effect-ripple-bubble.webp" alt="Ripple in the bubble gradient, rings spreading from each keystroke"><br><sub><b>ripple</b> in bubble</sub></td>
<td width="50%"><img src="docs/media/effect-cascade-bubble.webp" alt="Cascade in matrix mode with the bubble gradient"><br><sub><b>cascade</b> in matrix mode, in bubble</sub></td>
</tr>
</table>

<p align="center"><sub>each is one chip on its tile. these are neuron's own pattern-engine frames on a generic keyboard model rendered in Blender, not a photo; the optics are an estimate.</sub></p>

<p align="center"><img src="docs/media/device-feel.webp" alt="The device page: dpi with its stage table on the fader, the side plate readout, and the verify-gated shelf for unconfirmed writes" width="100%"></p>

<table>
<tr>
<td width="58%"><img src="docs/media/macro-blocks.webp" alt="The macro workshop in blocks view: press, ask, then a yes branch and a no branch"></td>
<td width="42%"><img src="docs/media/profiles-sheet.webp" alt="The profiles sheet: saved profiles with their dpi, polling, brightness and lighting, and auto-switch by app"></td>
</tr>
</table>

## won't surprise you

neuron can change hardware settings, send input and run Python. the boring safety stuff matters.

<table>
<tr>
<td width="42%"><img src="docs/media/safety-gates.webp" alt="The safety gates in a disarmed state: device writes on, input and macros off until armed"></td>
<td width="58%"><img src="docs/media/toasts.webp" alt="Three confirmation cards in the corner of the desktop: profile, polling and dpi"></td>
</tr>
</table>

- **[input has a switch](docs/GDD.md#the-arm-gate).** a normal Windows launch arms live binds when the input engine starts. `--safe` keeps input disarmed and device writes paused. disarming is instant; turning input back on manually asks first.
- **[hardware changes get checked](docs/GDD.md#writes-that-verify-themselves).** settings like DPI and polling check back with your device to confirm what landed. anything neuron isn't sure your hardware supports stays locked unless you explicitly opt in.
- **[notifications are yours](docs/GDD.md#confirmations).** on-screen cards tell you when supported changes land. move them, quiet them, or turn them off entirely.
- **[stays out of your games](docs/FAQ.md#does-it-work-with-anti-cheat).** no kernel driver, nothing injected into games, no game memory read. neuron listens to your input and talks to your devices the same way Synapse does.

and if you turn on RAW Python macros, they run with your Windows account's full permissions, not inside a sandbox. [here's the actual security model](SECURITY.md).

## get it

**Windows 10/11 (x86_64): [download the latest release](https://github.com/worflor/neuron/releases/latest).** grab the installer for a normal setup, or the portable ZIP to run it from a folder. both have the app and CLI. after that, neuron updates itself: a small pill in the header says when a new release is out, and one click installs it.

the builds aren't code-signed, so SmartScreen may ask before the first run: **More info → Run anyway**. every release carries `SHA256SUMS.txt` and a provenance attestation if you want to check what you got. [install and build details](#build).

> **steam at 50 stars.** if this repo hits 50 stars, i'll put neuron on Steam too. it'll still be free and on GitHub; Steam would just be another way to get it :P

### just use it

open neuron from Start, or run `neuron-app.exe` from the portable folder. DEVICE handles hardware settings, LIGHTING builds your effects, and INPUT is for buttons and gestures. profiles are in the header; SYSTEM has diagnostics and the safety switches. no terminal needed.

the [FAQ](docs/FAQ.md) covers installing, updating, profiles, macros and troubleshooting. want to do more by hand? the [CLI reference](docs/reference/CLI.md) covers the same engine, including backups and compatibility tools.

<details>
<summary><b>optional: using a coding agent</b></summary>

if you already use OpenCode, Claude Code or something similar, neuron includes [setup and update](skills/neuron-lazy-update/SKILL.md), [CLI configuration](skills/neuron-cli/SKILL.md), [macros](skills/neuron-macros/SKILL.md) and [device bug & support reports](skills/neuron-device-report/SKILL.md) skills. they're a shortcut for workflows you can also do yourself. check any device changes and review evidence before sharing it.

</details>

### build

```
cargo build --release      # -> target/release/neuron.exe (CLI) + neuron-app.exe (GUI)
.\validate.ps1             # the gates: the suite, disarmed. the same ones CI runs.
```

on a VM, remote desktop, or older GPU driver, pass `NEURON_RENDERER=software` to use Slint's software UI renderer without affecting device control or overlays. Linux builds from source (`cargo build --release`), with packaging deferred.

<details>
<summary><b>release verification, Chroma broker & build profiles</b></summary>

- **release verification:** GitHub-built Windows archives include `SHA256SUMS.txt`, `SOURCE.txt`, and provenance attestations (`gh attestation verify neuron-<version>-windows-x86_64.zip --repo worflor/neuron`).
- **Chroma broker:** Windows packages provision the native Chroma broker after one UAC prompt so the tray and macros stay at limited privilege; Chroma REST and OpenRGB work without elevation.
- **cargo profiles:** `--profile release-size` builds small, `--profile release-fast` builds quick, and `RUSTFLAGS="-C target-cpu=native"` enables native codegen outside the repo. `Cargo.toml` keeps `unwind` (not `abort`) so cleanup runs and panics get logged instead of leaving your gear mid-state.

</details>

### where your config lives

both binaries resolve every runtime path against one **run root**, so the tray app (autostarted from `System32`) and a CLI you type from anywhere read the same config. it is never the working directory. the same three rules decide it on both platforms:

- **the binary's own folder** when the release archive carries `portable.flag`. copy the folder, keep your setup.
- **the per-user data dir** for installer and source builds: `%LOCALAPPDATA%\neuron` on windows, `$XDG_DATA_HOME/neuron` (usually `~/.local/share/neuron`) on linux. config survives installer upgrades and `cargo clean`.
- **`NEURON_RUN_DIR`** whenever you set it, which wins over both.

a symlink on your `PATH` doesn't change any of this: the binary resolves its real location, so a marked portable copy stays portable and `~/.local/bin/neuron` is safe. upgrading from an older beside-the-executable layout copies config forward on first launch and leaves the old folder as a backup.

### the CLI

two binaries: `neuron` (the CLI) and `neuron-app` (the GUI). the stuff you'll actually type:

```
neuron list                          recognized devices
neuron feel dpi 1600                 set DPI (read-back verified)
neuron feel stages 800 1600 3200     set the DPI cycle (the whole table)
neuron lighting effect fire          dry-run the exact bytes per device
neuron lighting mirror               paint one device's vitals onto another's LEDs
neuron backup                        snapshot every device's full state
neuron import prof.synapse3 --apply  eat a synapse export
neuron run                           the remap daemon (esc to stop; --safe = observe only)
neuron macro add lift my.py          register a python macro
neuron macro prelude                 the `neuron` module reference (ctx + helpers + ask/notify)
```

<details>
<summary><b>the full command tree</b> (every subcommand takes <code>--help</code>)</summary>

`neuron <noun> <verb>`, with `--json` on everything. the full reference is **[docs/reference/CLI.md](docs/reference/CLI.md)**; an agent driving it reads **[skills/neuron-cli](skills/neuron-cli/SKILL.md)**.

```
devices   list · info · battery · adopt · storage · mode · backup · verify · badge · button · compat
feel      feel (show · timing · sniper · dpi · polling · stages · scroll · lod · brightness ·
          game-mode · idle)
input     bind · control · action · trigger · cast · gesture · radial · macro · pocket ·
          run [--safe] · watch · pads · rumble · audio · twin
lighting  lighting (catalog · stack · fps · apply · effect · …) · palette · share
setup     profile · config · dump · apply · reload · status · catalog · import · report · update
gui       neuron-app  [--safe · --tray · --purge-synapse · --scan-synapse]
```

</details>

clipboard tools live on the same `Trigger → Action` path: ordered bounded text transforms, full-format pockets, in-session displaced-state history, and screen/window/region screenshots. `neuron pocket --help` lists pocket management and history commands; `neuron action list` shows the typed action forms.

## help neuron on your hardware

i can't own every mouse, keyboard, and pad: Razer, Logitech HID++, QMK/VIA/VialRGB, LampArray, or OpenRGB-bridged gear (Redragon, Corsair, SteelSeries, ASUS, HyperX, etc.). plug yours in, press **check** on its row, then **report**: a device report opens with the device, your system and the check filled in. add what worked and what didn't. a partial result is still useful. no row for it? [file a device report](https://github.com/worflor/neuron/issues/new?template=device_report.yml) by hand.

want to dig deeper? [Compatibility Lab](docs/reference/COMPATIBILITY-LAB.md#try-it-yourself) walks you through read-only steps that inspect your device and export a report you can read before you share it. nothing uploads on its own. the optional [`neuron-device-report` skill](skills/neuron-device-report/SKILL.md) can guide the same steps.

## contributing

want to write code or design an effect instead? there's plenty to pick up without learning the whole tree. [CONTRIBUTING.md](CONTRIBUTING.md) has the device work, lighting patterns, presets, protocol adapters and larger ports, with the groundwork for each spelled out. [neuron · orbit](https://github.com/users/worflor/projects/1) is the issue board; anything in *Up for grabs* is ready to claim.

new to the tree? [AGENTS.md](AGENTS.md) is the orientation for people and coding agents alike: the tree, where each kind of change goes, the gates, and which doc owns which topic. two rules hold everywhere: tests can't arm input, and unknown hardware commands stay gated until there's evidence for them.

### the legal bit

most changes land under GPL-3.0-or-later with the Neuron-Woflo exception. [Engram](https://github.com/worflor/engram) and three reusable codec/eigenmotion modules keep their Woflo Labs community-source terms because they're research components rather than neuron-specific application code. [the license file](LICENSE.md) shows the exact four paths and how the combined build works.

what you write stays yours. the checkbox on a pull request gives Woflo Labs enough permission to ship, maintain, relicense, and commercially license an accepted contribution, with a promise that work accepted into the public project stays available in source form under a public project license. the full agreement is [here](LICENSES/CONTRIBUTOR-AGREEMENT-1.0.md); if an employer or client might own your work, please clear it with them before sending it.

## honesty: proven, gated, absent

[the full status page](docs/STATUS.md) tracks feature maturity and hardware testing; the [protocol ledger](crates/neuron-core/protocol/ledger.toml) holds the byte-level evidence.

on linux, [OpenRazer](https://github.com/openrazer/openrazer) is the mature option, and [OpenRGB](https://openrgb.org) covers broader RGB hardware.

| capability | status |
|---|---|
| reads: dpi, battery, polling, brightness, storage, lighting state | **proven** on hardware |
| dpi · polling · lighting settings | **proven** on named hardware; setters read back and live lighting checks protocol replies |
| brightness write | **proven**: matrix and legacy setters round-trip checked on the Naga V2 Pro and BlackWidow Chroma V2 |
| dpi-stage table · scroll-stage select | **wire-confirmed** off synapse (USBPcap) + round-tripped |
| symmetric & asymmetric lift-off distance | **proven** on Focus Pro sensors (Naga V2 Pro `0x0B/0x85` read-back); other sensors run automatically after pre-flight `[0x00, 0x04]` selector confirmation and read-back verification |
| idle/sleep timer | **proven**: set/read round-trip on the Naga (automatic under `safety::gate_write` + `0x07/0x83` read-back) |
| Basilisk V3 X HyperSpeed wake recovery (`05 09 03` → driver mode) | **contributor-tested** on Windows 11 over the USB receiver ([#38](https://github.com/worflor/neuron/issues/38#issuecomment-7628113494)): mode restored and read back across wakes; neuron's wake handler is mock-tested and still needs a live run |
| thumb-grid binds in firmware (`02/0C`) | **proven** on the Naga V2 Pro: volatile, **normal mode only**, read back via `02/8C` and re-applied on connect/wake |
| in-game hi-res polling · snap-tap (SOCD) | **experimental, automatic**: tier-clamped / bounds-validated, workplace-policy gated, and read-back verified (`0x00/0xC0`, `0x02/0xA7`); no env opt-in needed |
| scroll *stage* table (`0x0B/0x02`) | **unsupported**: superseded by wire-confirmed active scroll-stage selection (`0x15/0x00`); per-stage curves are host-side |
| Razer Laptop Cooling Pad (`1532:0F43`) | **experimental** (mock-tested, source-derived): native effects + brightness on LED `0x00`, `0x0D/0x01` + `0x0D/0x10` fan control gated behind `NEURON_COOLING_PAD_FAN_WRITE=1` (no tachometer); not yet run on real hardware |
| colour on Logitech (HID++ per-key and zones), QMK (VIA, VialRGB) and HID LampArray devices | **experimental** (source-derived): RAM-only writes the open-source projects agree on, read back where the protocol can; ready to test on real devices |
| OEM laptop, monitor, and chassis RGB (`oem_rgb.rs`) | **experimental** (mock-tested, source-derived): volatile RAM-only backends wired into `neuron-host`'s lighting bridge (`OemSink`) and `neuron universal light`, running automatically under `writes_paused()` and workplace policy (no env opt-in); `AsusAura` sends 64B feature reports |
| outbound OpenRGB SDK client (`openrgb-remote:*` surfaces) | **experimental** (mock-tested): v0–v5 client, hotplug, and 3-layer loop avoidance pass unit and mock-server tests; try it against a live OpenRGB server and report back |
| debounce | **no known opcode**: bails with a "needs RE" note, never a blind write |
| saving binds into an onboard slot | **known, unused**: `02/0C` slots 1–5 persist across power cycles, but neuron keeps binds volatile |

things it doesn't do, so you know before you install:

- **can't read synapse's encrypted cloud profiles.** import uses the plaintext *export* Synapse makes for you.
- **doesn't sandbox RAW macros.** BOUND macros run in a restricted Python mode; RAW ones can do anything your Windows account can, so only run RAW code you trust.
- **no telemetry, account, or cloud.** Luma-T runs completely offline too. the one thing neuron asks the internet is whether a newer release is out, and `NEURON_NO_UPDATE` turns that off.

## philosophy / non-goals

- do what's asked, change nothing else; if neuron doesn't know something about your hardware, it says so and doesn't guess.
- **more, never bloat.** every background cost has to earn itself, and extra features only ship on the shared spine, deliberate and low-level.
- novelty done well (spellweaving, radial, the open effects engine, Luma-T) is the fun. reheated gimmicks are not.
- started on my desk. i'm building the tools to make it work on more of yours, one verified device at a time.
- **where it's heading:** on `main`, the shared hardware layer now ships experimental discovery and lighting tools (`neuron universal`, `forensics`, `light`), OEM RAM-only RGB surfaces wired into `neuron-host`'s lighting bridge, native WYVRN event handling (with the Kraken V4 Pro Sensa sink registered behind `NEURON_SENSA_WRITE=1`), and a wider catalogue of experimental peripheral codecs waiting for real-hardware runs ([status →](docs/STATUS.md)). full Linux runtime parity, macOS, and wider physical testing are next.

built from first principles because the alternative is a 2GB login screen for a mouse.
