# changelog

## Unreleased
tell your friends. draft notes for 0.3.0 (not cut as a release yet): neuron grows beyond one brand's desk, brings native WYVRN and Nintendo controllers online, stays snappy under load, and gives the whiteboard a big pass.

### note
- **update the Chroma broker for WYVRN.** a normal install or update upgrades the broker automatically. on portable or older setups, Chroma lighting keeps working on the existing broker, though native WYVRN stays quiet until you click **upgrade broker** in `SYSTEM → CONNECTIONS` or reinstall `neuron-chroma-broker` (restarting the old one won't add WYVRN's new event ring).

### new
- **Switch Pro and Wii U Pro controllers (Windows).** connected controllers show up right on `DEVICE` with battery, live sticks, haptics test, and quick bind links. **Switch Pro (USB)** wakes cold with Steam closed, loads stick and motion calibration, and supports HD Rumble and the Home ring LED (no opt-in flag). **Wii U Pro (Bluetooth)** pairs headlessly via `neuron universal pair-wiimote`, lights player LED 1, and drives rumble without disturbing Wii Remote Plus units sharing the same ID. tested on Windows 11; Switch Pro over Bluetooth, Joy-Con, Balance Board, live controller button tests in games, and Linux/macOS remain experimental. ([status](docs/STATUS.md))
- **a foundation for more hardware.** neuron organises devices by what they can do, beyond one maker. Razer remains the hardware daily-driven on real desks, while Logitech HID++, QMK/VIA, and Windows Dynamic Lighting (LampArray) build on shared discovery. `neuron universal` adds `list --live`, `forensics`, `doctor` (checks USB/Bluetooth ghost ports and capture filters), `light`, `protocols`, `midi`, `watch`, `capture`, `pair-wiimote`, and `pair-ds3`. non-Razer RGB and other protocol backends are mostly experimental and haven't run on real hardware yet (PowerA pad input/rumble and read-only `0x1532:0x0529` checks ran on Windows). (#46, #52)
- **native WYVRN and multi-client Chroma.** games speaking native WYVRN project lighting across devices of different shapes and drive vibration on connected controllers, sharing devices cleanly across clients without leaving lights stuck when a game crashes. verified live with **Marvel Rivals** on Windows 11 using the standalone Razer Chroma App (`Continue as Guest`, no Synapse 4, account, or Cortex needed) with all Razer services stopped. broader game support beyond Marvel Rivals remains experimental. (#47, #52)
  - **guided setup and controls.** `SYSTEM → CONNECTIONS` splits HTTP, SHM (`N/15`), and WYVRN lamps with an inline install/upgrade broker button, signed-runtime check, opt-in game catalogue download, and a step-by-step setup drawer (with a **preview missing** button). `LIGHTING → VISITORS` shows who owns each surface plus per-device vibration toggles and strength sliders.
  - **Kraken V4 Pro Sensa (experimental).** wired into live hotplug and sleep/wake teardown behind `NEURON_SENSA_WRITE=1`; hasn't run on real hardware yet.
- **Razer Laptop Cooling Pad (`1532:0F43`, experimental).** native lighting effects, brightness, and a compact `LIGHTING` strip suited to non-mouse/keyboard gear, plus fan controls in `DEVICE` and `neuron fan` behind `NEURON_COOLING_PAD_FAN_WRITE=1` (no tachometer; not yet run on real hardware). (#53, #54)
- **device blueprints and `FAIR-PLAY` badges.** `DEVICE` draws a procedural blueprint with finish, size, and zone count. `INPUT` marks feedback-only game rules with `FAIR-PLAY`. (#52)
- **workplace policies.** organisations can lock down macros, hardware writes, lighting, allowed USB vendors, and unsigned bundles in ways a normal user can't weaken. `STARTUP & SAFETY` shows active restrictions and open experimental gates. (#46)
- **Connections drawer and guides.** `openrgb · drive devices` opens inline to list remote devices and whether local edits mirror or override them. `STARTUP & SAFETY` and `CONNECTIONS` each have a `?` guide.

### better
- **snappier everywhere.** settings toggles, host controls, autostart, audio sliders, catalogue scans, and lighting saves no longer stall the window waiting on disk, devices, or external tools. rapid slider drags collapse cleanly to the latest value, idle background churn is down, and shutting down wakes parked workers cleanly instead of stalling. (#60, #61)
- **whiteboard.** a big pass over drawing on your desk (live desktop feel is still experimental, and ink isn't saved to disk yet). (#51)
  - **the ink.** your marker stays the exact colour you picked, while Luma-T quietly shades rims, laser tails, pings, and directed ink with companion colours tuned to your palettes, and can tidy clashing swatches around the pen.
  - **the stroke & undo.** fast curves smooth out, pausing or drawing `~` snaps loose marks into lines, arrows, boxes, and ovals, selections wear a faint CRT fringe, and undo/redo (up to 64 steps) covers clearing, deleting, moving, tidying, and preset swaps.
  - **taking it with you.** copy the annotated patch of screen (or just your selection) straight to the clipboard.
- **fewer opt-in gates.** Snap Tap, extended HyperPolling, selector-verified lift-off distance, idle timeout, descriptor-bounded gamepad haptics, volatile OEM RGB, and Switch Pro USB wake now run automatically under bounds checks, pre-flight checks, and read-back verification. the old scroll-stage table editor is replaced with active stage selection (`0x15/0x00`), and hard opt-ins remain only for external relays, persistent flash commits, unverified cooling-pad fan control, and unverified Kraken V4 Pro headset actuators. (#52)
- **lighter when idle.** `4.6 MB` less model RAM (not a full app-memory number), roughly `40/s` fewer idle listener wakeups, `8×` fewer volatile reads per keyboard frame, fewer idle worker threads, and canvas buffers released while the whiteboard is hidden. (#50)
- **smoother upgrades and device controls.** upgrading from an older 14-slot Chroma broker activates WYVRN live without restarting neuron, Snap Tap reflects its real on/off state, HyperPolling probes `0x00/0xC0` automatically while keeping legacy 1000 Hz mice on the legacy path, and the haptics intensity slider drives connected gamepads too. (#47, #52)

### fixed
- **WYVRN disconnects and stalls.** closing or Alt+F4-ing a game checks exit immediately, accepts JSON `load`/`unload` targets, and keeps vibration and runtime checks off the event loop so a slow or disconnecting controller can't stall WYVRN for 20+ seconds or hold lighting hostage. broker upgrades also release the old Chroma lock cleanly during handoff. (unit/mock-tested; live Marvel Rivals Alt+F4 retest pending.)
- **emergency pause, holds, and captures.** pausing writes stops new device writes immediately even if a device op is stuck, and a queued resume can never undo a newer pause. held keys, layers, mic, and sniper release properly when bindings change; cancelled press-to-bind captures stay cancelled; unknown macro IDs default safely to bounded mode; and bad audio samples can't poison the Audio Meter. (#60, #61)
- **Wii U Pro reconnect.** lights player LED 1 and verifies continuous `0x34` reporting on reconnect instead of silently stalling with flashing indicators.
- **non-mouse Razer devices.** @NYCDrifter's cooling pad report exposed places where neuron assumed Razer gear behaved like mice. cooling pads, headsets, and lighting-only gear now skip mouse-only settings and custom frames, keep `KEY GUARD` on keyboards, keypads, and game-mode devices, show `FAN` and `FEEL` cleanly, and keep USB mics off the Core Audio card. (#53, #54)
- **Windows HID discovery.** stopped Windows from dropping button and LED capabilities on headsets and telephony devices (verified read-only on `0x1532:0x0529`). (#46)
- **CLI fixes.** `neuron lighting --json` prints valid JSON, `neuron lighting list` stopped asking "Did you mean list?", missing subcommands under `--json` give a short error, and `brightness` / `feel brightness` accept `--pid`.
- **stale device readouts and previews.** unread DPI stages, active stage, idle timer, lift-off, and game mode clear on device switch or read failure so old numbers can't get written back. effect catalogue previews render through the live pattern engine. (#52)
- **Chroma, updater, and policies.** empty-body Chroma `PUT` requests succeed, update manifest cache writes stay atomic, pause-writes and workplace policies apply consistently across more paths (including held VIA brightness, Switch Pro setup, and outbound OpenRGB), and Windows tells you directly at launch when a broken policy blocks startup.

### thanks
thanks to @NYCDrifter (#53) for the Razer Laptop Cooling Pad report, which brought both the pad support and the broader non-mouse Razer fixes.

## 0.2.5 · 2026-12-21
cleaner clicks, sharper Audio Meter, steadier whiteboard. HyperShift swallows mouse buttons and wheel properly, macros stop looping back into Raw Input, Audio Meter gets a 24-band overhaul, and whiteboard drops its cursor/lifecycle freezes.

### new
- **Audio Meter 24-band overhaul.** adds 24-band spectrum and spectral-flux onset detection with EQ, mirror, bands, pulse, and peak-hold modes, plus gravity peak caps, pulse wavefronts, focus spotlight, and feathered bands (unit/CI-tested; live WASAPI loopback + keyboard output experimental).

### better
- **hardening and performance.** tighter RAWINPUT bounds and wheel reads, blocked HTTPS redirect downgrades in the updater, hardened WebSocket/OBS/Chroma parsing and DNS concurrency bounds, `engram::stability` Schur-coordinate solver with NaN guards, `macro_host` poison recovery, non-finite shader guards, and reused `RenderScratch` / `WriterCore` buffers.

### fixed
- **HyperShift mouse and wheel swallowing.** Right Click now claims conditionally behind HyperShift, software-latched layers swallow mouse, wheel, and key binds like physical holds, and teardown clears latched state atomically. (#38, #48)
- **duplicate macro keys.** stamped synthetic `SendInput` mouse events and Python macro outputs, and filtered `hdev == 0` / synthetic events out of Raw Input so macros no longer loop back or poison mouse attribution. (#38, #48)
- **lift-off distance readout.** unselected (`—`) when unread instead of showing `LOW`, with any saved intent beside the dash (`— (saved: medium)`), plus error logging on read failures. (#38, #48)
- **DPI flash custom colour.** replaced the bare hex field with the shared colour picker (swatches, prism wheel, inline hex validation). (#38, #48)
- **whiteboard.** prevents cursor lockup and stuck-hold freezes on activation, makes `WB_STATE` lifecycle and overlay teardown atomic, offloads `board.toml` saves off the mutex, pumps thread messages, syncs palette hover/active/veiled state, hoists ichor preview, and centers preset labels.

### thanks
thanks to @bettmitkasten-cell (#38, #48) for testing v0.2.4 on the Basilisk V3 X HyperSpeed and reporting the HyperShift swallowing, duplicate macro key, lift-off readout, and colour picker bugs.

## 0.2.4 · 2026-12-18
plays nice with more. neuron can now drive an external OpenRGB server, flash a colour cue when your DPI changes, learn the wired Basilisk V3, and keep wireless mice, Logitech, and QMK/VIA boards behaving properly.
![hand-drawn release art titled "Neuron wow!!" with an amazed stick figure labelled "You" next to a smug thumbs-up neuron cube](docs/media/release-v0.2.4-wow.jpg)

### new
- **OpenRGB client mode.** connect from `SYSTEM → CONNECTIONS` to an external OpenRGB server to mirror neuron's lighting onto other brands' devices, with hotplug tracking and loop protection (not yet run against a live external OpenRGB server). (#9)
- **DPI flash.** flash your mouse — or all lit devices — when you step DPI stages, using per-stage colours, a fixed colour, or a rainbow cycle under `DEVICE`. (#38)
- **Razer Basilisk V3 (wired).** learned from the mouse atlas with 11-zone underglow, whole-device effects, and brightness (not yet run on a real one). (#40)
- **lift-off distance in profiles.** save and restore mouse lift-off distance with your profiles (`profile set`, `profile save --lod`) and across sleep/wake. (#38)

### fixed
- **wireless mice and capture.** press-to-bind now catches wireless/dongle mouse buttons reliably, HyperShift can remap Left Click without hijacking normal clicks, DPI and scroll buttons bind properly, Basilisk V3 X HyperSpeed recovers cleanly from modern standby, and device cards refresh on profile switches. (#38, #35)
- **lighting reliability.** dropped devices recover cleanly instead of getting stuck, non-Razer devices restore their prior state when released, and concurrent feel settings no longer race each other. (#4, #11)
- **Logitech, QMK/VIA, and auto-adoption.** sleeping devices keep their learned files instead of disappearing until they wake and re-probe, Logitech HID++ reads 64-byte and battery-voltage devices more accurately, VIA brightness checks handle QMK rounding cleanly, and ISO and Right Win keys map to the right cells (not yet run on real Logitech or VIA hardware). (#2, #40)
- **Windows shortcuts.** the app, installer, and updater share one Windows app identity, and portable or secondary copies no longer overwrite an existing Start Menu shortcut. (#38)

### thanks
thanks to @KaaaooS (#40) for the Razer Basilisk V3 report and device details, and to @bettmitkasten-cell (#38, #35) for Basilisk V3 X HyperSpeed reports, captures, and wake confirmation.

## 0.2.3 · 2026-12-13
waking back up. the Basilisk V3 X HyperSpeed keeps its binds after it sleeps now, from neuron's first outside pull request.

### fixed
- **Basilisk V3 X HyperSpeed after idle.** when the mouse slept and woke back up on Windows, it dropped out of driver mode, so binds and HyperShift stopped working until the next write. neuron catches its wake event and puts it back in driver mode now. (#38, #39)

### thanks
thanks to @bettmitkasten-cell (#38, #39) for neuron's first pull request, tracking down the Basilisk V3 X HyperSpeed wake bug and testing the fix on their mouse.

## 0.2.2 · 2026-12-09
wheel fixes. smooth-scrolling wheels and two-mouse setups bind properly now, and a bind can let its control through.

### new
- **let it through.** a bind on a key, button or wheel can let the original reach the app too: **original** in the bind editor, or `--pass-through` in the CLI. a wheel that steps DPI or volume keeps scrolling. (#36)

### fixed
- **wheel binds.** on a smooth-scrolling wheel a bind fired several times a notch. it fires once per notch now. with two mice, a scroll goes to the one in your hand, so binding one mouse's wheel leaves the other's alone. (#36)

## 0.2.1 · 2026-12-08
lots more hardening. i went over the edges of neuron again: updates, imports, links, macros and the servers games talk to. it also has a new typeface, and notes that can show you where things are.

### new
- **Common Sans.** neuron is set in Common Sans now, SemiBold for words and Bold where it leans. every figure is the same width, so a live number holds still while it changes. Consolas is one click away, right here or in SYSTEM. <!-- control: typeface --> <!-- show: settings.typeface -->
- **show me.** a note about something you can try takes you to it and rings it.
- **the scroll wheel.** wheel up, wheel down and tilt left and right bind like buttons now, on any mouse or keypad with a wheel. press-to-bind picks them up, and a bind on one mouse keeps that scroll from reaching the app. (#36)
- **Dynamic Lighting devices.** neuron learns any keyboard, mouse or light strip that speaks HID LampArray, the standard behind Windows Dynamic Lighting, whoever made it. the device says where each lamp sits and which key it lights, so effects land on the right keys. while Dynamic Lighting is on in Windows, neuron leaves those devices to it. not yet run on a real one; i don't own one.
  - **dark boards.** a keyboard whose own lighting never answers or never lands, like the BlackWidow V4 X, lights through its Dynamic Lighting side instead, in the same row. (#23)

### better
- **what's new.** after an update it opens by itself, once, the first time you see the window. a click elsewhere closes it until you use something in it; then it stays until you close it.
- **hardening.** a long pass over the parts that face the outside.
  - **updates.** a rollback removes the files the failed version added, keeps your own edits, and two copies of neuron sharing one config folder no longer act on each other's update. if neuron can't start after an update, it tells you why.
  - **imports.** a Synapse export, a shared link or a saved gesture that is damaged or built to be huge is refused cleanly, never half-read.
  - **Chroma and OpenRGB.** a web page can't drive your lights through the Chroma server, and a client that stalls mid-request is let go.
  - **macros.** test runs from the Workshop are capped and time out, and a macro can't flood the app with messages or a huge clipboard.
  - **devices.** two connections are only treated as one device when Windows says they are, and button actions and settings stay on the device you picked.

### fixed
- **binds on a profile.** a bind added in the app went on every profile, so it fired on all of them. it belongs to the profile you're on now. the add panel can still put one on every profile, and those wear ALL in the list. (#37)
- **device reports.** **report** on a device check opened File Explorer instead of the issue. it opens your browser now. (#37)
- **trying a look.** quitting while you tried a friend's look left it as your saved one. your own comes back now unless you keep theirs.
- **a sleeping mouse at startup.** neuron checked your wireless mouse's buttons before it opened, so a mouse asleep behind its receiver held the window back several seconds. the check runs alongside now, and binds still wait for it.
- **started by another program.** if a tool or terminal started neuron and then closed, neuron crashed on its next message, once while handing your mouse buttons back. that can't happen now.
- **the crash log.** it never shrank, and on one machine reached 293 MB, slowing the SYSTEM page. it keeps its newest 4 MB.

## 0.2.0 · 2026-12-02
looks travel. copy a link and a friend sees your lighting in their browser, or tries it on their own keyboard in neuron. the rest is a bug hunt, so keys your binds send reach games, a QMK board can't be tipped into its bootloader, and holds, saves and binds stay put.
![a keyboard in a dark room cycling through four of neuron's effects](docs/media/release-v0.2.0-teaser.webp)

### new
- **share a look.** the ↗ on an effect copies a link, and right-click lets you send a note with it. a friend opens it and sees the look in their browser, with or without neuron. there's no account and nothing is uploaded; the look lives in the link.
  - **receiving one.** copy a link and neuron opens it the moment you switch over. it says what the look is and what it reacts to, `try` plays it on your keyboard, and `keep` saves a copy, never over one of yours.
  - **your palettes.** keep your own and the ones friends send, then rename, reorder or delete them. a thin line round each says where it came from, in your accent colour for yours and purple for ones you were sent.
  - **right-click.** effects and palettes have menus for loading, layering, sharing, renaming and deleting.

### better
- **Luma-T on short palettes.** its colour model was too sure of itself when a palette has only a few stops. it now widens its guesses by how many stops there are, so its offers land better when you recolour a stop. a much bigger Luma-T update is coming soon.
- **one neuron at a time.** opening it again brings the running one forward.
- **quiet devices.** a device that doesn't answer shows up straight away, with **try again**.
- **dark keyboards.** a keyboard whose lighting never answered says so on its row. (#33, #23)
- **app rules.** Microsoft Store apps can have their own, and switching to neuron's window doesn't count as leaving your game.

### fixed
mostly input, holds and saves.
- **QMK boards.** selecting one could send it a Razer command that VIA reads as "jump to bootloader". every board only hears its own brand's commands now, and Logitech and QMK lighting works with Connections turned on.
- **keys in games.** keys from binds and macros carry real scan codes, so games see them. (#35)
- **wireless mice.** press-to-bind takes the button you pressed, and the Basilisk V3 X HyperSpeed lights up (not yet checked on a real one). (#35)
- **push-to-talk.** puts back the right mic, in the right state, even with two binds on it. (#8)
- **stuck holds.** layers, keys, mics and sniper let go after binding, unplugging or a macro cut short, and HyperShift latched from the tray stays latched when you tap the key.
- **sniper and DPI.** `dpi = 0` means 400, a DPI you change mid-hold stands, and a profile applied while the mouse slept lands when it wakes.
- **your binds.** if the binds file can't be read, edits stop instead of saving over it.
- **saves.** a profile with a stray space or one bad value still loads, and a damaged gesture, feel, badge, whiteboard or macro file is backed up before neuron starts fresh.
- **casting.** knockback survives a cast, pinned windows stay pinned, precision wheels turn dials, primes give up after 15 s, and the lit wedge is the one that fires.
- **lighting.** a board that comes back gets repainted, Wave follows its arrow, Ambient fades to black, Fire and Comet density use the whole slider, and palettes keep their stops.
- **Chroma.** fades back when a game exits, clears when you turn it off, and refuses bad colours.
- **typos.** a mistyped action word is refused (`kill:hovr` used to close the app in front). the CLI refuses out-of-range values too, and a failed `apply` or `install` reports it to scripts.
- **updates.** dismiss cancels the download, errors say what went wrong, and a hang still rolls back to the last version that worked.
- **deleting a saved effect.** the × on its tile deletes it; it used to say it failed.
- **small fixes.** diagnostic reports, Python macros, Echo, flicks, device checks and Logitech DPI.

### thanks
thanks to @bettmitkasten-cell (#35) for reporting their Basilisk V3 X HyperSpeed, which turned up the game-key, capture and lighting bugs.

## 0.1.9 · 2026-11-18
plug in and go. neuron learns more devices on its own, and the lighting layers spot what's hiding what and offer a fix.
![the stack names Tidepool hidden under Wildlife and offers fixes, while the keyboard previews Wildlife at 50%](docs/media/release-layers-fix.webp)
![the fix kept: Wildlife at 50% over Tidepool, and the warning gone](docs/media/release-layers-kept.webp)

### new
- **found on plug-in.** devices show up as you plug them in, no scan needed. if neuron can't learn one, its row says why.
- **Logitech.** mice and keyboards, plugged in or on a receiver, with their name, battery, DPI and colour, per key on keyboards.
- **custom keyboards.** QMK boards with VIA turned on, with brightness and colour, per LED on Vial boards.
- **layers that help.** neuron spots a layer hiding another and offers a fix you can preview.
- **check any device.** a button on its row shows what the device answers, ready to copy or send as a report.

### better
- **Razer keyboards.** more of them light up, and stay lit on animated effects. (#33, #23)
- **Razer mice.** neuron lights every LED on the ones it learns, paced for their receiver.

### fixed
- **a crash.** opening the window after neuron had been running a while.
- **closing neuron.** your devices are left as neuron found them.
- **HyperPolling.** only shows a rate your device has confirmed.
- **small fixes.** in the colour picker, guides, the Python editor and lighting tiles.

### thanks
thanks to @kurakanai (#33) and @shinobun33t (#23) for their BlackWidow reports, which drove the keyboard lighting work.

## 0.1.8 · 2026-11-14
the colour picker grew a brain: Luma-T, a real-time colour model that edits with you. neuron updates itself now, plus a pile of everyday fixes.
![picker v2 with Luma-T's first idea drafted on a stop, contour rings around where it fits](docs/media/picker-v2-suggest.webp)
![a fresh roll on show, with the roll drawer open](docs/media/picker-v2-roll.webp)
![Tidepool, neuron's new shallow-water effect, rendered on a keyboard](docs/media/release-v0.1.8-tidepool.webp)

### new
- **Luma-T, in the colour picker.** 663k parameters, running on your computer in real time, with no GPU or internet.
  - **suggestions.** colours for the stop you're editing, a change carried through the palette, new stops coloured in. hover to try one, click to keep it.
  - **ask and roll.** ask for the ideas it would keep to itself, or roll a whole palette around the stops you hold.
  - **its thinking, drawn.** a squiggle on a stop it would change, rings and hills where a colour would fit.
  - **your taste.** it learns from what you keep and pass over, on your machine only.
- **picker v2, now the default.** lightness and vividness on a plane, hue on a rail, in an even colour space. arrows nudge a stop, Tab takes an idea, `R` rolls. `v1` in the spectrum header brings the old one back.
- **Tidepool.** sunlit shallow water on your keys, rippling where you type.
- **neuron updates itself.** a pill in the header says when a signed release is out: click it for what's new, `& install` for the rest. the old version stays until the new one runs cleanly. also from the tray, and `neuron update` in a terminal.
- **Fn keys survive driver mode.** keyboards held for their macro keys keep their Fn combos and media keys, and there's a new `game-mode` action.
- **a tray and status bar that talk back.**
  - **the tray** says whether neuron's live and what everything is set to, with the hotkeys beside what they do.
  - **the status bar** undoes the last change, jumps to the rule that fired, and makes an app rule from the app in front.
- **report a bug** from the system page: neuron writes a report with your name and paths scrubbed and opens an issue for it, or copies a prompt for your agent.
- **see inside pockets and transforms.** click a pocket to read and copy it; paste a sample to watch a clipboard transform work step by step.
- **effect options preview themselves.**
- **neuron has a face.** a lowercase `n.`, in the tray, the taskbar and on the exe.

### better
- **system, sorted.** one page in the order you reach for things, with an index to jump around.
- **macros know where they're bound.** a macro's card shows what fires it, or binds it in one click.
- **add a layer above or below** the one you're on, straight from an effect's tile.
- **devices update live** when you adopt or edit one.
- **crisper UI.** thin lines stay sharp, and long names fade at the edge.
- **longer timeline holds.** `stay` goes to 30 s and `fade in` to 10 s.

### fixed
mostly input, found living with it every day.
- **binds on keys a device can't remap itself** fire again, and a key shared by several keyboards goes to the one you typed on.
- **HyperShift** keys type normally unless you're holding HyperShift.
- **a device asleep at startup** gets retried, and input arms once it wakes.
- **macros on a busy machine** get the time they need to arm.
- **quitting with a sleeping wireless Naga** is quick again.
- **closing a guide card** leaves your next click for what's under it.
- **shared device files** can't attach commands to keys a built-in definition doesn't have.

### p.s.
- **Tidepool** gets an honourable second mention, just cuz. use it, try it, it's cool. pls <3

## 0.1.7 · 2026-11-08
a hardening pass. i went through neuron trying to break it and fixed what fell out: macros and shared setups locked down, and the keyboards you reported now light up properly.

### new
- **a macro API reference,** in `docs/reference/MACROS.md`.
- **more for BOUND macros.** `signal` and the OBS helpers work in BOUND mode. `obs_request` stays RAW-only.

### better
- **BOUND macros live in a box.** file, process, network, native-library and new-module access is refused by every route i know of, and BOUND ignores `PYTHONPATH`, `PYTHONHOME` and user site packages.
- **imports ask before they run code.** `neuron apply` and `profile import` list and refuse RAW macros, command binds, path screenshots and onboard-memory profiles unless you pass `--allow-code`.
- **device files have limits.** a definition can only use commands neuron knows; anything refused or unreadable is reported.
- **tighter helpers.** the Chroma REST server only answers requests addressed to this computer, the updater checks its source and the installer's attestation, the bundled Python is pinned, and elevated helpers never load from folders you can write to.
- **broker updates can't strand you.** the Chroma broker stages and checks its replacement before stopping the old one, and puts it back if anything fails.
- **macro helpers answer clearly.** effect helpers return `True`, or something falsy with the reason, in both modes.

### fixed
- **BlackWidow V3 and V4 X lighting.** generated definitions now cover the whole board and the backlight. older files get rebuilt, with a backup (#33, #23).
- **M keys on a keyboard plugged in after neuron started** (#23).
- **sleep and Modern Standby** no longer set off false stall warnings.
- **quitting from the tray** no longer crashes on the way out.
- **macro odds and ends.** `datetime.strptime` works in BOUND macros, dry runs leave your live lighting alone, and a slow parse doesn't restart Python anymore.
- **`neuron apply`** rejects sections it doesn't know and says which one failed.

### thanks
thanks to @shinobun33t (#23) and @kurakanai (#32, #33) for trying neuron on their keyboards and telling me what broke.

## 0.1.6 · 2026-10-16
tagged but never published. everything here went out in 0.1.7.

### new
- **see every copy at once.** `neuron-update.ps1 -Action status` (`-Json` for agents) tells apart the build you're running, the installed copy, what starts with Windows and where the config lives.

### fixed
- **lighting ownership** survives a host restart, and single-LED OpenRGB updates work after a surface resizes.
- **macro keys** pick up a keyboard adopted mid-session, with held keys tracked across its sibling devices.
- **malformed replies** from Razer discovery and HID++ get rejected instead of trusted.
- **other copies stay put.** builds, installers and uninstall leave other copies' startup target and the shared Chroma broker alone, and never take your config with them.
- **updates you already have** skip the download and backup, and clean up after themselves.

## 0.1.5 · 2026-10-13
a much faster lighting page. then it kept going: layers, gradients, pairings, and a lab for hardware neuron doesn't know yet.
![lighting layers: an exploded engine render beside the real spectrum editor](artifacts/promo/release-v0.1.5/diagonal-screenshot-draft.png)

### new
- **lighting layers.** an ordered stack with visibility, duplicates, per-layer opacity and blends (normal, screen, add, multiply, cutout), and dissolves between looks.
- **gradient presets.** rainbow, fire, aurora, thermal, sunset, meadow, ice and bubble (a soap-film ramp from actual thin-film interference). one click swaps the colours and keeps your motion and blend.
- **suggested pairings.** a chip on each effect tile tries it with another gradient or mode. my favourites first, the rest scored.
- **Compatibility Lab.** HID inventory, cleaned-up evidence bundles and issue drafts for unknown hardware. input trials only run with your say-so.
- **palette names in their own colours,** with an "edited" tag once you change a stock one.

### better
- **a snappier editor.** simulation, thumbnails and saved effects run off the UI thread, and tiles you can't see go to sleep.
- **a tighter inspector,** with a colour-mix dropdown, reversible colour motion and inline property pickers.
- **Fire and Typing Heat** keep a dark foot on bright gradients, and Comet's light painting now lingers about 30 s.

### fixed
- **Ripple** keeps its waves when you type fast.
- **animation timing:** effect swaps, Comet retriggering, Heat on repeated timestamps and the breathing loop's seam.

## 0.1.4 · 2026-10-04
more intentional UI, general controllers, and a little wildlife on your keyboard.
![Wildlife: neuron's lighting rendered on a mock keyboard](docs/media/release-v0.1.4-wildlife.webp)

### new
- **controllers.** general controller input on Windows, radial casting with a stick, Xbox-protocol pad rumble, device badges and sensor reads.
- **Wildlife,** a seasonal lighting habitat that lives off your typing.
- **clipboard tools.** transforms, session history, screenshots, lighting-layer actions and session undo.
- **a CLI for everything.** `neuron <noun> <verb>` with `--json`, writes that check themselves, live reload of a running app, and your whole setup as one document.
- **Synapse 3 import,** from its mapping logs.

### better
- **binds and lighting** got grouped action picking, inline controls, filtered bind lists and device identity in the preview.
- **hardened by trying to break it:** controller identity, Naga side-plate binds, clipboard formats, screenshots and nested actions.

## 0.1.3 · 2026-09-29
games' lighting, picked apart. a game paints a lot onto your keys; now you can see what each part of it is.

### new
- **Chroma lab.** splits a game's lighting into ambient, held keys, animated keys and repeating effects, with replay, hiding and a colour lens.
- **game scenes and rules.** a heads-up when a flagged scene ends while the game's in the background, plus rules that fire a clip, OBS scene, profile or mute.
- **Game Light,** a layer that carries a Chroma game's colours to any device.

### better
- **native Chroma decoding,** rewritten per device type, with SDK preset effects and suspended games recognised.
- **one signal language** for colours and lamps. faders take typed values, reset and fine adjustment.

## 0.1.2 · 2026-09-26
quieter in the tray. neuron lives there, so it shouldn't be busy while nothing's happening.

### better
- **less idle work** in dispatch, capture, the tray, audio, gestures and previews.
- **renderer fallback** got smarter, and there's an opt-in WGPU renderer.
- **the Windows lifecycle.** autostart without admin, Chroma setup that sets itself up and recovers, and your 0.1.1 config carried forward.
- **safe mode** starts with input disarmed and device writes paused.

### fixed
- **hardware replies and writes,** hardened. intercepted keys let go properly and sniper DPI comes back on the right mouse.
- **profile updates** no longer trip over each other across processes.

## 0.1.1 · 2026-09-20
Windows beta. the updater finds beta releases, and the docs got shorter and truer.

### fixed
- **updates** find prereleases and download from private repositories.
- **the docs** for install, platforms, troubleshooting and macros.

## 0.1.0 · 2026-09-19
beta mk1. the first public one.

### new
- **neuron.** a Windows tray app and CLI for Razer device control, profiles, remaps, lighting, macros and audio. input stays disarmed until you arm it, and every device write is checked by reading it back.
