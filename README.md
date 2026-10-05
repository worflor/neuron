# neuron

a lean, mean, do-what-i-say control layer for razer gear, built by Woflo Labs
as an *anti-synapse*. (woflo labs is a publishing name, not a company - it's me,
one person, obsessed with research in my free time)

two small executables, one shared core. no account, no cloud, no telemetry. no "please update razer central." it talks to your mouse and keyboard directly: the same `razer_report` HID bytes synapse sends, worked out from wire captures (USBPcap), the open-source [openrazer](https://github.com/openrazer/openrazer) driver, and a lot of live probing. it does exactly what you tell it then fricks off. no kernel driver, no vendor SDK 😳

<p align="center"><img src="docs/media/hero-desktop.webp" alt="The neuron window on a desktop, with a spellweaving stroke mid-cast and three change confirmations in the corner" width="100%"></p>

| | |
|---|---|
| **what** | a tray-resident app and a CLI built to replace razer synapse |
| **platform** | windows app + CLI. linux app + CLI build from source and now drive real hardware on a fedora/gnome desktop, but the linux release is deferred and the overlay does not match the windows one yet; no mac |
| **hardware** | razer mice + keyboards over raw HID; daily-driven and hardware-verified on a Naga V2 Pro + BlackWidow Chroma V2. other `razer_report` devices need their own checks. experimental Logitech HID++ discovery is read-only and has no hardware verification |
| **install** | use the windows installer or unpack its portable zip anywhere writable, or build from source: `cargo build --release` |
| **footprint** | no vendor driver, account, or cloud; your config is plain TOML |
| **license** | most of Neuron is GPL-3.0-or-later with a linking exception; Engram and the eigenmotion research modules have separate Woflo Labs community-source terms. [the exact split](LICENSE.md) |

> **status: beta mk1.** windows-first, single dev, very much a personal project with too much ambition. mk1 is the same release language my other tools use, and it means exactly this: until now the only eyes and hands on this thing were mine. it works on my desk every day but *obviously* hasn't been tested on yours, and that gap is the whole definition. that goes for getting it onto your desk too: the windows install path has been run end to end here, and a linux box running neuron now drives a razer device over hidraw under gnome 50 on wayland — one desk, still mine, and a linux install run is not done. once it has survived desks that aren't mine, it graduates to mk2. where each feature actually stands, and what evidence is behind each one, is tracked in [state of the project](docs/STATUS.md).

---

## contents

- [why this exists](#why-this-exists)
- [the idea: `trigger → action`](#the-idea-trigger--action)
- [what it does](#what-it-does)
- [won't surprise you](#wont-surprise-you)
- [get it](#get-it)
- [contributing](#contributing)
- [honesty: proven, gated, absent](#honesty-proven-gated-absent)
- [philosophy / non-goals](#philosophy--non-goals)

the full feature depth — every subsystem, up close — lives in
**[the feature design doc](docs/GDD.md)**. how it's built is
**[the technical design doc](docs/TDD.md)**. what actually works today, graded
honestly, is **[state of the project](docs/STATUS.md)**.

---

## why this exists

i ran synapse 1. then 2... and hated it but survived with it. then 3 came out and i reluctantly downloaded it, but it's *still synapse*. i figured 3 was the ceiling. then **4**??? and one day the app told me i *had* to update!? i said nuh uh. neuron started roughly there. (the other half of the spark: i wanted to use my mouse's onboard storage like a little usb drive. and cast spells.)

to be clear, i love my razer hardware. this is anti-*synapse*: a multi-process, account-gated, cloud-synced ~2GB install that re-enables features you turned off, forgets settings, phones home, and bolts a login screen onto your *mouse dpi*. a fine idea drowned in shittification.

neuron is the opposite design, on purpose:

- **one resident app process, with a hidden window in tray mode.** the live remap loop runs *inside* it. Python workers start on the first macro, a manual arm, or an editor action; they are not separate device-control daemons.
- **no cloud, no account.** your config is plain TOML on your disk. you can read it, diff it, and check it into git if you want :P
- **deterministic.** it changes what you ask and nothing else. no surprise re-enables, no "smart" anything you turned off three separate times. new Python macros start BOUND to Neuron's capability surface; add `# neuron: raw` when you deliberately want full Python to LITERALLY do whatever you want. true freedom, with the escalation visible in source.
- **on-device first.** push settings to the mouse's onboard memory and you can uninstall *everything*. the dream is no software at all. (older hardware has no onboard storage, so we make do.)

i'll be honest about the name, though: neuron isn't a faithful, minimal re-implementation of synapse. it's closer to *synapse+++*: it does **more** (gestures, an open effects engine, real-code macros, a whiteboard tool built in, a suite of hand-built actions). all of it is built low-level, and every decision has a reason i can point at. it's meant for *me*, and replacing slop with slop would defeat the whole point. more, sure. bloat, never.


## the idea: `trigger → action`

everything in neuron is **one primitive**. *something happened* (a `Trigger`) so *do this* (an `Action`). that's the magic. a button press, a drawn glyph, a radial flick, the foreground app changing, a tap on your mic, a held hypershift layer are all `Trigger`s; a keystroke, a macro, a dpi cycle, a profile switch, a python script, "teleport to the other monitor" are all `Action`s.

that isn't a description of the architecture, it's the reason the thing is worth building. because a drawn glyph and a button press are *the same kind of event*, anything you can bind to one you can bind to the other, and a new input source doesn't need a new pipeline to hang off. there is exactly one dispatch engine in here.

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

## what it does

the short tour. each line links into [the feature doc](docs/GDD.md), which has the real depth.

<p align="center"><img src="docs/media/lighting-aurora-loop.webp" alt="The lighting page: an aurora effect running on the keyboard render while every catalog tile plays its own preview" width="100%"></p>

<p align="center"><img src="docs/media/device-feel.webp" alt="The device page: dpi with its stage table on the fader, the side plate readout, and the verify-gated shelf for unconfirmed writes" width="100%"></p>

| | |
|---|---|
| **[talks to your gear](docs/GDD.md#talks-to-your-gear)** | dpi (single or the whole stage table), polling to 8000 Hz where the hardware has it, brightness, idle timer, scroll stage, lift-off distance, onboard storage, battery. reads decode the device's own bytes and match synapse byte-for-byte. no driver, no vendor SDK: razer's control collection answers feature reports on an access-zero handle, and that one trick is the whole foundation. |
| **[lighting](docs/GDD.md#lighting)** | native firmware effects invoked by their real effect-id, per-key frames painted at the device's true LED count, and an open effects engine where a look is a **pattern** (shape and motion) composed with a **spectrum** (colour as a whole program). presets are pure data, from fire and aurora to Wildlife's seasonal cellular habitat. live vitals drop in as another layer in the same stack. |
| **[audio](docs/GDD.md#audio)** | mute and gain for any mic or output, and flipping your default device, from a binding. your mic's mute is itself a trigger. |
| **[actions](docs/reference/CLI.md#triggers-and-actions)** | absolute mic gain stays distinct from relative nudges; dial actions can scroll at the pointer or at a hold-anchored window. Undo restores the last successful audio, profile, or app lighting change only while its resource still matches. |
| **[the spine](docs/GDD.md#the-spine)** | binds, hypershift layers with four stances (hold · latch · smart · one-shot), side-plate layers that scope binds to the plate actually seated on the mouse, and app-aware profile switching with a fallback so closing a game puts you back. |
| **[spellweaving](docs/GDD.md#spellweaving)** | hold, weave a stroke, release, and it fires as a real keybind. recognised by **eigenmotion** — a stroke fit as a damped complex oscillator, where the eigenvalues are the stroke's identity, so it's invariant to where you drew it, how big, and how fast. the same capture drives a family of instruments: teleport, tether, whiteboard, glance, window verbs, dial, knockback, control. |
| **[macros & beacons](docs/GDD.md#macros--beacons)** | bundled CPython starts on demand and stays **warm** in two authority domains: new macros are BOUND to Neuron's brokered capabilities, while `# neuron: raw` is the explicit full-Python escape hatch. every macro gets a frozen trigger snapshot, persistent state, macro composition, and beacons; RAW and BOUND never share an interpreter. don't want to write Python? the block builder edits the same source document and preserves module-level code/metadata while you work visually. |
| **[life after synapse](docs/GDD.md#life-after-synapse)** | import your synapse export (it's a zip of plaintext XML), purge synapse off the machine properly, and point `neuron discover` at hardware it's never seen to fingerprint it into a TOML. |
| **[the app](docs/GDD.md#the-app)** | a tray-resident GUI in four sections — device, lighting, input, system — plus profiles as one object: its settings, its lighting, and its binds. |

<p align="center"><img src="docs/media/macro-blocks.webp" alt="The macro workshop in blocks view: press, ask, then a yes branch and a no branch" width="100%"></p>

<p align="center"><img src="docs/media/profiles-sheet.webp" alt="The profiles sheet: saved profiles with their dpi, polling, brightness and lighting, and auto-switch by app" width="55%"></p>

## won't surprise you

this is a tool whose whole job is injecting input and writing to your hardware, so the safety has to be real. three mechanisms, always on:

<table>
<tr>
<td width="42%"><img src="docs/media/safety-gates.webp" alt="The safety gates: device writes on, input and macros off until armed"></td>
<td width="58%"><img src="docs/media/toasts.webp" alt="Three confirmation cards in the corner of the desktop: profile, polling and dpi"></td>
</tr>
</table>

- **[the arm gate](docs/GDD.md#the-arm-gate).** every synthesised keystroke, click, and process-spawn goes through one process-wide switch. it starts **disarmed**, and only the running app or daemon arms it: a normal launch does, so your binds work after logon, `--safe` doesn't, turning it off is one instant flip and turning it back on asks first. tests can't arm it — there's a test whose only job is enforcing that. reads are always safe.
- **[writes that verify themselves](docs/GDD.md#writes-that-verify-themselves).** writes are volatile (`NOSTORE`) unless you ask for storage, with one exception: `scroll` stores the stage onboard by default, the way synapse does (`--volatile` opts out). every write then re-reads the matching getter and confirms the bytes it sent actually landed. a mismatch is a hard error, never a silent success. when there's no opcode it trusts, it refuses rather than guessing at your hardware.
- **[confirmations](docs/GDD.md#confirmations).** nothing changes silently. every committed change pops a small card *after* it actually lands — and unlike the OSD this replaces, you can move it, batch it, or turn it off.

a thing that remaps your buttons and runs python on a keypress is, by definition, an input hook, which is exactly why you get the full source. read it, build it yourself, throw the binary at virustotal.

## get it

### with an agent

if you'd rather not install the windows release by hand, point your AI agent at [`skills/neuron-lazy-update`](skills/neuron-lazy-update/SKILL.md). it's in the repo and the windows packages. the linux updater waits for a linux release asset.

it can install or update neuron, restore a portable update, run CLI commands for you, and answer questions from the docs. installer-managed updates stay in Windows Setup so install and uninstall remain one coherent lifecycle. when something doesn't work, it looks into it first, and offers to draft a proper issue only if it turns out to be a real, unreported bug. it checks every download before installing and never overwrites your config. it's written to be followed step by step, so it doesn't need a frontier model.

for something that looks broken, start with [troubleshooting and bug reports](skills/neuron-lazy-update/issues.md): known limits, setup checks, existing reports, then a useful issue if it is new. for writing Python macros, [macros in neuron](skills/neuron-macros/SKILL.md) covers the API, authority modes, beacons, and how to check a macro before running it.

the script under it does the risky parts and reports plain status lines, one per platform — `neuron-update.ps1` for windows, `neuron-update.sh` for linux. you can run either yourself without an agent anywhere in the loop; `--action check` (or `-Action check`) only reads.

### build

windows packages provide an installer and portable zip, each with the app and CLI. both include the license bundle, the agent skills, and a `SOURCE.txt` naming the source commit and build method. linux packaging is deferred; the source still builds there.

the windows builds are **not code-signed**. windows SmartScreen may warn on first run. check `SHA256SUMS.txt` against the downloaded installer or zip, then read the packaged `SOURCE.txt` for the exact commit and build method. github-built artifacts may also carry a provenance attestation; locally built artifacts do not. when an attestation is attached, verify it with:

```
gh attestation verify neuron-<version>-windows-x86_64.zip --repo woflolabs/neuron
```

The `open / run` action uses the existing shell helper. A Windows URL example is
`start "" "https://example.com"`; a bare URL is not a shell command. Shell scripts use that
same helper, while Python macros alone use the warm Macro Host.

the installer places neuron in `%LOCALAPPDATA%\Programs\Neuron` and adds a Start menu shortcut. the zip stays portable: extract it anywhere writable and run `neuron-app.exe`.

windows packages include the native Chroma broker. Windows Setup provisions it before
replacing app files after one elevation prompt; declining cancels without leaving a partial
installer-managed update. the portable updater provisions it automatically after copying the
app, and a manually extracted portable copy asks when Connections first needs it. the tray and
macros stay at limited privilege. repeat installs do not prompt again while the protected broker
already matches the package.
Chroma REST and OpenRGB work without elevation.

```
cargo build --release      # -> target/release/neuron.exe (CLI) + neuron-app.exe (GUI)
.\validate.ps1             # the gates: the suite, disarmed. the same ones CI runs.
```

if the window cannot open on a VM, remote desktop, or an older graphics driver, launch the app with `NEURON_RENDERER=software`. that selects Slint's software UI renderer for that run; it does not change device control or the Windows overlay instruments.

### where your config lives

both binaries resolve every runtime path against one **run root**, so the tray app (autostarted from `System32`) and a CLI you type from anywhere read the same config. it is never the working directory. the same three rules decide it on both platforms:

- **the binary's own folder** when the release archive carries `portable.flag`. this is the portable layout: copy the folder, keep your setup.
- **the per-user data dir** for installer and source builds — `%LOCALAPPDATA%\neuron` on windows, `$XDG_DATA_HOME/neuron` (usually `~/.local/share/neuron`) on linux. config stays across installer upgrades and out of `target/`, where one `cargo clean` would destroy it.
- **`NEURON_RUN_DIR`** whenever you set it, which wins over both. pin it if you want your config somewhere specific.

a symlink on your `PATH` doesn't change any of this: the binary resolves its real location, so a marked portable copy stays portable and `~/.local/bin/neuron` is safe.

upgrading from v0.1.1's Windows installer, or from a build that kept config in `target/release`? the first launch carries the old beside-the-executable config forward and prints where it went. it copies rather than moves, so the old folder stays put as a backup. if that copy fails, neuron reports the error and stops before using partial config; the next launch retries.

the normal `--release` build is tuned for snappy runtime (ThinLTO, stripped). use `--profile release-size` if you want it small, `--profile release-fast` if you want it quick, and `RUSTFLAGS="-C target-cpu=native"` outside the repo for native codegen. we keep cargo's default `unwind` (not `abort`), deliberately (see the comment in `Cargo.toml`): cleanup still runs when something panics, so the app never leaves your gear in a state you didn't ask for. every panic gets logged.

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
devices   list · info · battery · adopt · storage · mode · backup · verify · badge · button
feel      feel (show · timing · sniper · dpi · polling · stages · scroll · lod · brightness ·
          game-mode · idle)
input     bind · control · action · trigger · cast · gesture · radial · macro · pocket ·
          run [--safe] · watch · pads · rumble · audio · twin
lighting  lighting (catalog · stack · fps · apply · effect · …)
setup     profile · config · dump · apply · reload · status · catalog · import
gui       neuron-app  [--safe · --tray · --purge-synapse · --scan-synapse]
```

</details>

Clipboard tools live on the same Trigger → Action path: ordered bounded text transforms,
full-format pockets, in-session displaced-state history, and screen/window/region screenshots.
`neuron pocket --help` lists pocket management and history commands; `neuron action list` shows the
typed action forms.

## contributing

neuron is one person, one desk, one vendor gone deep. that's the point, but it also means a handful of pieces are wide open, and some are shaped so you can own one cleanly without reading the whole tree.

the honest map of what's pickable — a device's wire-captured leftovers (scroll stages, side-plate maps), a lighting pattern (one registry entry plus a `field()` generator), a preset (pure data, zero code), a neuron-host protocol adapter, or one of the bigger chunks like the linux/mac port — is in **[CONTRIBUTING.md](CONTRIBUTING.md)**, graded by how much groundwork is already done. the board, **[neuron · orbit](https://github.com/users/worflor/projects/1)**, is the front door: anything in *Up for grabs* is blessed and ready to claim.

new to the tree entirely? **[AGENTS.md](AGENTS.md)** is the fast orientation — the layout, the three hard invariants, and what "verified" has to mean here before you claim it.

the short version of the gates: `cargo test --workspace` is green or it doesn't go in; tests may never arm input; device writes read-back-verify or stay gated. and please don't run `cargo fmt --all` — the source is hand-formatted, and a blanket format would bury your change in ~1900 lines of noise.

### the legal bit

most changes land under GPL-3.0-or-later with the Neuron-Woflo exception. Engram and three reusable codec/eigenmotion modules keep their Woflo Labs community-source terms because they're research components rather than neuron-specific application code. [the license file](LICENSE.md) shows the exact four paths and how the combined build works.

what you write stays yours. the checkbox on a pull request gives Woflo Labs enough permission to ship, maintain, relicense, and commercially license an accepted contribution, with a promise that work accepted into the public project stays available in source form under a public project license. the full agreement is [here](LICENSES/CONTRIBUTOR-AGREEMENT-1.0.md); if an employer or client might own your work, please clear it with them before sending it.

## honesty: proven, gated, absent

the full per-feature status (solid to barely-started) lives in [state of the project](docs/STATUS.md); this section is just the device-write ledger.

**linux is in progress**: the app and CLI build from source, and a razer device has now been driven over hidraw on fedora 44 with gnome 50 — dpi, polling, brightness and battery each read back what was written — but no linux download is published yet. the [runtime parity branch](https://github.com/woflolabs/neuron/tree/codex/linux-runtime-parity) carries the live input, overlay, and audio backends: live binds and remaps grab the device's evdev node and replay through uinput; the overlay uses GTK/Cairo and still needs the windows renderer's full look; audio controls and meters use the PulseAudio-compatible server available with PulseAudio or PipeWire through `pactl` and `parec` (`pulseaudio-utils` on Ubuntu). it needs GTK 3, AppIndicator, `xclip` (clipboard fallback) at runtime; tray chords bind over the X11 protocol itself on Xorg sessions (no helper binary), and `gtk-layer-shell` is optional on layer-shell compositors (sway, Hyprland, KDE) — dlopen'd, so its absence is a fallback, never a failure to start. load the `uinput` module and install the bundled udev rule to grant the active desktop user access to razer hidraw and input nodes, `/dev/uinput`, neuron's own virtual nodes, and gamepad nodes — without that virtual-node rule a compositor ignores synthesized input entirely, so the armed path looks fine and does nothing. the app stays disarmed when input access is unavailable.

on gnome, a wayland session will not let any app read another app's windows, so the window verbs and app-aware profiles need the bundled shell bridge in [`packaging/linux/gnome-shell`](packaging/linux/gnome-shell/README.md): it republishes the window list, raises and moves a window, reads its real state back, screens, and knows where the pointer is — the things mutter alone can read. install it and log back in: gnome loads extensions at shell start only, so there is no in-session path, though the app does turn it on for you when it finds it installed.

that bridge is gnome's. the same verbs work on other desktops through their own mechanisms — sway and i3 over their socket, hyprctl, x11/ewmh on a plain X session, and `neuron seams` will tell you which of them your session is using and what it can do. where a desktop genuinely cannot do something, the verb says which desktop and what to use instead, rather than reporting "unavailable".

screenshots run through a chain too: the bridge where it exists, then the desktop's own screenshot tool (grim, spectacle, or an X11 tool), each verified by reading back the image it wrote. the xdg portal is last and asks every time. region selection is a rubber-band drag over the screen with escape to cancel, and the rect is chosen before the capture so the selector is never in the picture.

gamepads read through the kernel's own gamepad abi, so every vendor's pad works through one path rather than one per vendor, and `neuron pads` shows live sticks and buttons. rumble rides the same interface — the pad's two motors, uploaded once and updated thereafter — so `neuron rumble --tour` walks a pad that has them. trigger motors are not driven on linux: the interface sets two strengths and an xbox pad's triggers are neither.

everything else — settings, lighting, input, clipboard, audio — needs no extension. if you try a source build, [tell me what happened](https://github.com/worflor/neuron/issues). mac seam is unwritten.

on linux, [openrazer](https://github.com/openrazer/openrazer) is the mature option while neuron's hardware path gets real-device testing. if you want one panel for every RGB brand under the sun, that's [OpenRGB](https://openrgb.org). neuron's verified writes remain Razer-focused; the experimental HID++ dialect only discovers read-only Logitech capabilities so far.

every device write is sorted by how sure i am of it:

| capability | status |
|---|---|
| reads: dpi, battery, polling, brightness, storage, lighting state | **proven** on hardware |
| dpi · polling · lighting writes | **proven** on hardware; current setters require matching read-back |
| brightness write | **proven**: matrix and legacy setters read back the same varstore and LED region; live round-trip checked on the Naga V2 Pro and BlackWidow Chroma V2 |
| dpi-stage table · scroll-stage select | **wire-confirmed** off synapse (USBPcap) + round-tripped |
| symmetric lift-off distance | **proven**: reads back clean on the Naga |
| asymmetric lift-off distance (split lift/landing) | **proven**: set/read round-trip on the Naga (the `0x0B/0x85` getter echoes mode=async + the lift/landing pair; the physical split confirmed by feel) |
| idle/sleep timer | **proven**: set/read round-trip on the naga (write echoes back on the getter); behind the `idle-power-write` feature, which both shipped binaries turn on (a bare `neuron-core` library build leaves it off) |
| thumb-grid binds in firmware (`02/0C`) | **proven** live on the Naga V2 Pro: read back through `02/8C`, and the pressed key emitted the bound one. volatile direct profile, **normal mode only**, re-applied by neuron on connect and wake (`neuron button plan` / `apply` from the CLI). `15/02` reads back but does not change what a key emits, so nothing uses it any more |
| in-game hi-res polling · scroll *stage* table · snap-tap (SOCD) | **gated** behind `NEURON_*_WRITE` until a capture confirms; payloads unit-tested, still read-back-verified |
| debounce | **no known opcode**: bails with a "needs RE" note, never a blind write |
| saving binds into an onboard slot | **known, unused**: `02/0C` with profile 1-5 persists across power cycles per naga-companion; neuron keeps binds volatile |

things it flat-out doesn't do, so you know before you install:

- **doesn't crack synapse's encrypted cloud profiles.** the AES'd account cache is the lock-in, and we don't touch it. the plaintext in-app *export* is what migration can read.
- **doesn't pretend CPython is a hostile-code sandbox.** BOUND is the safer default capability tier, not an adversarial isolation promise. RAW remains full unsandboxed Python one explicit source line away; if you choose RAW, it can do anything your user account can.
- **no telemetry, no account, no cloud.**

## philosophy / non-goals

- no cloud. no account. no telemetry. ever.
- do what's asked, change nothing else.
- the device's own numbers are the truth: no weird filters or translations.
- novelty done well (spellweaving, radial, the open effects engine) is the fun. reheated gimmicks are not, and won't be added.
- lean is a feature. every background cost has to earn itself.
- more than synapse is fine; bloat is not. every extra thing here is deliberate and low-level, or it doesn't ship.
- built for one desk: mine. if it fits yours too, great; that was never the requirement.
- when neuron doesn't know something about your hardware, it says so instead of guessing.

built from first principles because the alternative is a 2GB login screen for a mouse.
