# Bug grind, December 2026

Status: working log for an agent pass over open issues and the briefs backlog. Not current truth;
each entry names what changed and what is still unverified on hardware.

## Addressed

### #35 Basilisk V3 X HyperSpeed: keyboard binds don't reach games
- Observation (reporter): mouse binds that output keys (5, 9, WASD) work on the desktop and in
  Neuron but not in games; binds that output a left click work in games.
- Cause found in code: every keystroke an action synthesized went out as a virtual key with scan
  code 0. Games that read Raw Input or DirectInput key on the make code and drop those events.
  Mouse synthesis has no scan code, which matches "left click works".
- Fix: `action::win_key::mk` fills the scan code from the active layout (E0 prefix for the
  navigation cluster, which `MapVirtualKey` reports without it), and stamps `ACTION_SYNTH_SIG`.
  The Raw Input reader skips keyboard events carrying that stamp, so an action's output still
  never re-enters dispatch as a trigger (before, the zero make code hid it).
- Unverified: in-game delivery on real hardware; no V3 X here.
- Still open on #35: capture seeing only one button, and lighting not applying. Neither has a
  code-level cause yet; needs the reporter's check/report output.

### Briefs "bugs to fix": two instances fight over the devices
- Cause: nothing stopped a second `neuron-app` from starting beside a running one.
- Fix: `shutdown::Instance` claims a per-session named mutex after the one-shot harness and
  purge paths. A second launch hands over the foreground right, signals the running copy to show
  its window, waits briefly for it to exit, and otherwise exits itself. A crash respawn waits
  up to 30 s for the slot. The claim comes before the update guard counts a start, so a
  rejected second launch never counts against a fresh update; one-shot launches (proof harnesses,
  Synapse purge and scan) don't claim the slot.
- Unverified: launching the installed exe twice on the desktop.

### Primed instruments never expired
- A try-button or bound action that primed teleport, dial or control waited for the next hold
  of the cast trigger with no time limit, so a forgotten prime hijacked a later cast.
- Fix: `beacon::INSTRUMENT_REQ_AT` stamps each request; a prime older than 15 s is dropped at
  arming, and an armed prime that hasn't activated by then cancels its capture with a status line.

### Volume/mute readout: a dead endpoint read as 0%
- The weave's audio cache read held `VolumeCtl`s with `get_volume()`/`get_mute()`, which turn a
  failed HRESULT into 0.0/false, for up to 2 s until the next topology pass.
- Fix: it reads with `try_*`, re-resolves the endpoints at once on a failed read, and publishes
  "unavailable" rather than a fake 0%.

### #35 capture: a dongle's streams overwrote each other's baseline
- `capture::ControlCaptureState::seen` was keyed by pid only. A wireless dongle reports its
  pointer, keyboard and vendor collections under one pid, so another stream's report reset the
  baseline and a held button read as freshly pressed; the capture returned it instead of the
  button just pressed. A held left button also hid any side button reported with it.
- Fix: the baseline is keyed by `(pid, stream)` (`ControlEvent::bucket`, the same key the
  dispatcher's edge diff uses), and the pointer's left button is dropped before the pick.

### Releases were dropped while a capture ran
- `dispatch::live_edge` skipped every edge during a capture, Up included. A layer, held remap
  key, momentary mic or sniper DPI held when a capture began stayed engaged until reload.
- Fix: only Down edges are suppressed.

### Raw Input mouse/keyboard held state
- A report carrying both edges of one click pushed and removed the button in one pass, so no
  Down edge ever existed. Presses and releases are now published as separate snapshots.
- A keyboard or mouse removed mid-press kept its down-set entry (only HID collections were
  flushed on `GIDC_REMOVAL`), so its next press read as already down. Removal now releases it.

### Sequence recorder state
- A finished older recording cleared `RECORDING` for a newer one. The flag now carries the
  capture generation and only its own take clears it.

### Lighting: a static scene never reached a board that came back
- `HidSink::write` returns early while writes are paused or the device is unreachable, but the
  writer had already marked the frame delivered. A static scene then got only the heal sweep's
  ~8 re-offers, fewer than the 32-frame retry decimation, and the board kept stale colours.
- Fix: `FrameSink::owes_frame`; the writer re-offers until the sink reports the frame landed.

### Lighting preview: a panicking render spun a core
- A render that panicked every time was removed from the cache, re-selected as due at once
  and panicked again with no pause. It now restarts as a fresh session after 1 s.

### #35 lighting: mice took the Naga's logo LED unconditionally
- Synthesized mouse lighting always addressed LED 0x04. OpenRGB drives every extended mouse at
  0x00 or 0x05; the Basilisk V3 X HyperSpeed at 0x00.
- Fix: a mouse whose `0F/84 [00,04]` read goes unanswered is asked at the mouse atlas's LED
  and takes it (brightness only if that read answered). `SYNTH_VERSION` 6 rebuilds generated
  mouse files of that shape. Unverified on a V3 X.

### Profiles: padded names, aliases and broken files
- `profile new "game "` checked `game_.toml` for a clash but saved `game.toml`, replacing the
  existing profile; `import_bundle` had the same gap and saved under the untrimmed name. Both
  trim before checking and save under the checked name.
- Rename and delete matched routes and the fallback by exact string, so a route stored as
  `GAME` for `game.toml` went dangling. They compare `Profile::file_key`, as everything else
  does; so do the GUI's active-profile clear and `AppRules::switch_target`.
- A profile with one bad value could not be deleted ("no profile"): deletion checks the file
  exists instead of requiring a clean load (core and the CLI's `--yes` preview).

### gestures.json and feel-intent.toml lost data
- `gestures.json` was written with `fs::write` and a corrupt file loaded as empty, which the
  next recorded glyph then overwrote. It now writes atomically and backs up an unparseable file
  (`salvage::backup_degraded_bytes`) before starting empty.
- One malformed device record made `feel-intent.toml` read as empty; the next DPI record then
  erased every device's intent. It now salvages record by record, after a backup.

### Chroma REST server
- A connection that went quiet held one of 32 client slots forever; Chroma connections now
  close after 60 s idle between requests or 10 s on half a request.
- A malformed head (non-numeric Content-Length, non-UTF-8 header, chunked body) left the
  request hanging; it now gets a 400.
- A flat colour grid silently dropped non-integer cells, shifting every later LED. Both grid
  shapes now accept integral floats and refuse anything else.
- Turning Chroma off left REST sessions painting until their 15 s leases lapsed; their owners
  are released at once, as the SHM face already did.
- Not changed: OpenRGB connections have no idle limit, because SDK clients hold idle
  connections for hours by design.

### #8 push-to-talk: restores aimed at the wrong mic or the wrong state
- The release re-resolved the mic from the bind's device needle, so a mic that connected or
  re-enumerated mid-hold got the restore and the one actually flipped stayed flipped. Each hold
  now records the endpoint id it wrote.
- A failed `GetMute` read as "unmuted": a flip hold on a muted mic ended with it hot. A hold
  whose rest state can't be read no longer engages.
- Two binds on one mic overlapping: the second read the first's flip as its rest state, so the
  mic ended muted with both keys up. Holds share the endpoint's original rest state; a release
  leaves the newest remaining hold's state, and the last restores rest.
- Unchanged: the 3 s self-write window can still hide a real external mute right after a quick
  tap (a documented trade-off in `mic_state`).

### Live dispatcher
- A Reload that revived a breaker-halted dispatcher was consumed by the halt loop, so the
  listener reopened on the engine that kept faulting. Revival now queues the rebuild.
- A tray HyperShift latch was dropped by a tap of the physical HyperShift key and nothing put it
  back; the latch is re-asserted after each edge batch.
- A contained listener fault released mics, keys and sniper DPI but not layers or turbos, whose
  Up edges the fault had lost. Respawn releases those too.
- The tray HyperShift toggle reported "off" when the worker took over 80 ms to answer, though
  the flip still landed; it now says it is toggling and lets the SHIFT pill show the result.

### Weave instruments
- Every weave capture's `click_guard::disarm()` also cleared knockback's drum swallow, so drum
  clicks reached the game again after any cast on another key. The two modes now arm and disarm
  separately (`disarm` / `disarm_button`).
- The guard's deadman, once tripped by one slow tick, left teleport's clicks unguarded for the
  rest of the aim. Clicks now pass only while renewal is stale; the next renewal restores it.
- `force_foreground` raised a window by toggling it TOPMOST then NOTOPMOST, silently un-pinning
  a window the user had made always-on-top. A pinned window keeps its pin.
- `take_wheel_ticks` divided and discarded the remainder on every poll, so a high-resolution
  wheel or touchpad (steps under 120) did nothing on the dials. The remainder now carries.

### Updates
- `neuron update install` after a dismiss was swallowed by the dismiss's cancel and the CLI said
  there was nothing to install. A CLI install lifts the cancel as the pill's button does.
- Not changed: a launch of the old version before a pending portable handoff lands still clears
  the probation and kept copy (see "Leads closed" for the chained-update case).

### Linux hidraw (compiled only by CI; no Linux build here)
- A `DevicePath` held across a replug opened `/dev/hidrawN` by number, which Linux reuses, so
  reports could go to a different device. Opening now checks the node still resolves to the
  stored sysfs path.
- A Bluetooth device on a kernel `hidp` link took its adapter's USB product name; it now reads
  `HID_NAME` from its uevent.
- `flock` waits only on contention; any other failure falls back to the process lock at once
  instead of after 2 s.

### Second sweep: auto-switch
- Focusing neuron's own window (or an overlay) read as leaving the game: with a `default` route,
  tuning the game's profile in the GUI switched to the fallback underneath you. `AppFocusSwitch`
  skips neuron's own exe (`app::is_neuron`).
- A packaged (Store/UWP) app resolved to `applicationframehost.exe`, so a rule naming it never
  fired. The foreground lookup resolves the hosted app's child window.
- A rule saved as `" app "` never matched: the needle is trimmed before the match, as it already
  was for the empty check.
- The CLI daemon kept the old profile's turbos firing across a switch; it now clears them with
  the binds, as the GUI does.

### Second sweep: input synthesis
- A disarm landing mid-hold (macro `hold`, a held mouse button) dropped the release at the arm
  gate and stranded the key down. A release is now owed only for a press the gate accepted, and
  goes out whatever the gate says by then; a refused press owes nothing, so tests stay inert.

### Second sweep: sniper and DPI
- `Action::Sniper { dpi: 0 }` (the palette's "0 = default 400", and any rule with no `dpi`)
  never fired. It drops to 400.
- Releasing sniper wrote the snapshot back over a DPI changed mid-hold (a DPI button, a bound
  DPI action). The restore now checks the mouse is still at the precision DPI first.
- Two sniper holds on one mouse: the second snapshotted the first's precision DPI as its base,
  so the mouse ended at precision with both released. Holds on a unit share the first base, and
  releasing one while another is held moves to the other's precision DPI.
- The restore forced Y to X; it keeps both axes.
- A profile DPI write to a mouse asleep at the time rolled back the recorded intent, so the
  wake reassert restored the previous profile's DPI. A device that never answered keeps the
  claim (`capability::set_dpi`, `writes::set_dpi_stages`); one that refused or vanished rolls
  back as before.
- A profile `dpi` that is not one of its stages was dropped (the mouse sat on stage 1). It
  lands after the table. The apply report numbers stages from 1, as the CLI does.
- `DpiSet` from a bind or macro wrote the onboard plane every time; it is volatile now, like
  `DpiCycle` (the durable intent covers wake).
- The verified in-game polling rate recorded the requested rate, not the tier the bitmask snapped
  to (3000 Hz reads back as 2000 Hz). Still gated, unverified on hardware.

### Second sweep: CLI and authoring
- Every verb that edits `gui.rules.toml` (bind add, HyperShift hold, sniper, reorder, edit,
  remove) read it with the lenient loader, so a file that would not parse (one rule from a newer
  build) was saved over with just the new rule. They now refuse, as `RuleStore::load` does.
- `cast wedge clear N` past the wheel padded `cast.toml` with N no-op wedges; any wedge write
  past `sectors` is refused in core. A hand-edited `sectors` is clamped on load (0 divided by
  zero in the overlay; over 255 lit one wedge and fired another).
- `cast set --sectors 6 --deadzone 15` failed or passed depending on flag order; the pair is
  judged on where it ends up.
- `mouse:rigth`, `media:volup`, `system:slep`, `scroll-stage:sideways` bound the fallback (a
  left click, play/pause, lock). They are refused with the accepted words.
- `profile save` and profile import took DPI 5, polling 333 and brightness 250; they use the
  `profile set` ranges (`manage::check_profile_fields`).
- `profile apply` exited 0 when a device refused a write or nothing landed at all. It exits 1
  then; an absent device is still only a note.
- `brightness 150` clamped, printed MISMATCH and exited 0; over 100 is refused and a
  read-back mismatch exits 1.
- `update install` exited 0 when the update stopped on an error.
- `audio mic` / `audio out` applied the gain before rejecting a bad `--mute`.

### Second sweep: GUI
- Capturing a profile from a keyboard filled DPI and polling from the slider drafts left by the
  last mouse viewed. A slider fallback now only fills a setting the selected device has.

### Second sweep: lighting knobs
- Fire's `density` was flat below 0.5 and above 2.5; Comet's did nothing below ~1.17. Fire's
  cooling now spans the whole knob (default unchanged); Comet's density also paces its respawn
  gap. Radial keeps its four arrows: dropping two would mark saved layers invalid.

### Second sweep: engram
- The decoder re-derived the micro sub-block size from `length / n_sub` instead of using the
  packet's `micro_block`, so a cascaded block whose length wasn't a multiple decoded wrong.
- `from_wire` indexed raw bytes: a truncated buffer, a long varint or a forged block length
  panicked or allocated gigabytes. Every read is bounds-checked and returns `None`.
- f16 subnormals decoded at half their value.
- The overlay's wedge highlight used a midpoint approximation of the commit's direction
  integral; it calls `radial::intent_vector` itself.

### Third pass: device families (Opus audit)
- Raw razer_report codes reached VIA and HID++ devices through `Device::exec_dynamic`. VIA reads
  the class byte as its command id: the settings pane's lift-off read (0x0B) is VIA's bootloader
  jump and the idle read (0x07) a custom-value SET, sent whenever a VIA board's row loaded its
  settings; the backup sweep walked 0x00..0x0F. HID++ read it as a feature index. Raw codes now
  only reach `razer` / `razer-audio` defs (`dialect::speaks_razer_codes`); a family's own named
  commands are unaffected. The settings snapshot, backup and sleep timer skip the families.
- With host connections on, the bridge took a family device's lighting and sent it razer row
  frames, so it went dark or froze. Family devices now paint through `neuron::family`.
- A VIA board (no firmware or DPI getter) read as disconnected; any answered read marks a row
  reachable. HID++ silence is a typed `NoReply`. The Logitech check asks for the same battery
  and DPI features adoption uses. The ledger's "HID++ writes are absent" entry was stale.
- Not changed, recorded in STATUS: one row per receiver (not per slot), feature indices frozen at
  adoption, host mode setting a Logitech mouse's onboard DPI aside, and no re-take of a family
  device that sleeps or replugs mid-session. Each touches a family write path and needs hardware.
- Design gaps logged: HID++ charging, device-pushed HID++ events, a rumble action on the spine.

### Test instruments added
Each one is aimed at a class of bug the sweeps found, and each was checked against the bug it
targets (the knob sweep flags the old Fire curve; the lint finds its two allowed loaders).
- `authoring::a_typo_is_refused_not_turned_into_the_fallback`: every palette action either
  refuses a junk word or is named as free text or paramless. It found `kill`/`banish`/`pin`
  (typo picked the focused window), `ghost-paste`, `momentary-mic`, `mute` and summon modes.
- `pattern::every_range_knob_moves_the_output_across_its_travel`: renders every self-running
  pattern across 25 points of each range knob and fails on a dead stretch.
- `testsupport::no_file_parse_falls_back_to_a_default_unseen`: a workspace lint for a file parse
  that turns an error into a default. It found `badges.toml`, `board.toml` and macro state, now
  read through `salvage::read_preserving`.
- `cli::a_rejected_command_writes_nothing` and `cli::an_unreadable_binds_file_survives_every_edit`:
  the real binary against a scratch run root, snapshotted byte for byte around each rejection.
- `via::razer_codes_never_reach_a_via_board`.

### Leads closed
- Synthesis wrote a file from a sweep a wireless mouse dozed off partway through (no `dpi`, so
  no event reader, for good). The sweep is trusted only if the device still answers the
  firmware getter at its end; otherwise it is "not answering yet" and the next adoption pass
  probes afresh. A hiccup that loses one getter mid-sweep and recovers is not caught.
- Profile apply: a GUI apply that timed out could still land minutes later from the worker's
  queue. The worker now skips an apply its caller gave up on before it started. Whether a
  partial apply moves the active profile: kept as is (binds and lighting are host-side and do
  switch), and the DPI part now waits for the mouse's wake via the kept intent.
- Updater: a second update while the first was on probation kept a copy of the unproven version
  and leaked the proven one's. It now keeps the proven copy as the rollback target.
- A reload drops a layer whose key is held across it: kept. A reload re-reads the binds, and the
  new set may not have that layer; the next press engages it.

## Leads, not fixed

- #35: openrazer issue 2454 reports the V3 X drops from driver mode (03) back to normal after
  its idle timeout, and that in normal mode its middle click and sniper button register nothing.
  Neuron flips 00B9 to driver mode only before a host write (`writes::ensure_custody`), so after
  an idle timeout the mouse may sit in normal mode until the next write. Reasserting would need
  a mode read on a schedule, which risks waking an AA-powered mouse; not changed without
  hardware.
- hidwatch keys a unit by the event collection's `path_instance`, which on Windows differs from
  the control pipe's, so `open_device_for_unit` and DPI echo attribution miss on devices whose
  event and control collections differ. The app-wide identity change is the owner's call
  (KEYBOARD-LIGHTING-COMPAT.md, Open).
- `macro_host`: a cold or dead lane's 20 s warm-wait runs under the global `inner` lock, so
  every invoke/fire blocks behind it. Python-bridge work; flagged `risky`.

## 0.2.1 pass (2026-12-08)

Picked from #36, #37 and a read-only sweep of the 0.2.x share and release-notes code.

### Addressed
- #37 device check: **report** handed a ~6 KB issue link to `explorer.exe`, which opens Documents
  instead. `glue::open_external` goes through `ShellExecuteW`; the bug report reuses it, and its
  zip reveal quotes only the path after `/select,` (a whole quoted argument also opens Documents).
- Trying a received look flushed it to the device's saved lighting, and put-back lived only in
  memory, so a quit or crash mid-try kept it. Saves during an untouched try write the replaced
  stack (`library::persisted_layers`); keep saves the tried one.
- Release notes: a publish racing the greeted request reopened the greeting; a UI-side flag stops
  a stale view raising it again. The greeting stays `updated`-only: once a newer release is
  offered, the drawer holds that release's notes.
- Notes parser: comments across lines showed as text, a comment-only line under thanks added an
  empty entry, and an image line with a trailing comment was dropped.
- The show-me card stayed over other pages; leaving the target's page ends the walk.
- Share plan: a shortened palette name read "(the name is taken)"; `palettes::plan_add` ignored
  the 512-palette cap, so keep was promised and then failed.

- OBS WebSocket: a ping at a frame boundary armed the message deadline, so silence after it read
  as an incomplete message and dropped the link. Each frame has its own budget now; only an open
  fragmented message gets the longer whole-message one.
- Synapse mapping-log import cut oversized logs at the first 65,536 lines; the log appends and the
  last write wins, so it keeps the newest lines.
- `open_external` falls back to `url.dll,FileProtocolHandler` when `ShellExecuteW` fails.
- Update guard: a blocked launch (kept copy gone, installer live) quit with only a console line; the
  GUI shows a message box with the reason and the releases link. The restore helper retries a
  briefly locked file. The Setup wrapper turns a stale `10` outcome into `0` when Setup exits 0, so
  a failed final outcome write cannot roll back a good install. `neuron-update.ps1` leaves the
  backup live when created files could not be removed, so rollback can be retried.
- #37 GUI binds fired on every profile: the bind editor wrote `gui.rules.toml` whatever profile
  was active. New binds go to the active profile's sidecar (`authoring::BindStore`), the add panel
  can choose every profile, every-profile rows wear ALL, and each verb edits its row's own store.
- #36 wheel and tilt: Raw Input `RI_MOUSE_WHEEL`/`RI_MOUSE_HWHEEL` decode into `WHEEL_PAGE`
  controls (one press and release per notch), and the mouse hook takes `WM_MOUSEWHEEL` /
  `WM_MOUSEHWHEEL` for a pid-scoped wheel bind, attributed like the middle and X buttons.
  Unverified on hardware.
- Update helpers spawned from a PowerShell 7 session inherited its `PSModulePath`, and the restore
  lost `Get-FileHash`; they hash with .NET and spawn without that variable.

### Leads, not fixed
- Red-team, left as designed: a launch whose kept copy is missing stays blocked (with the message
  now) instead of running the failed version; Chroma refuses browser-origin clients; the OpenRGB
  per-read frame cap drops the rest of a flood; macro state files over 2 MiB are refused.
- `settle_launch` can retire an update whose PowerShell wrapper has not taken its lease yet, if a
  second launch lands in that window (unverified ordering).
- #37 capture and CLI mouse binds on the Basilisk V3 X HyperSpeed: its check reads device mode 03
  (driver mode). No code-level cause found; needs the reporter's flight recorder or hardware.
- Share, not changed: `lost_fields` refuses a hand-written share that spells out a default
  (`"ease":"linear"`); the palette library's lock is per process, so a CLI and the app writing at
  the same moment can lose one edit; the clipboard watch reacts to a damaged code.
