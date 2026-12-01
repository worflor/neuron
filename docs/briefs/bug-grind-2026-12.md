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
  up to 30 s for the slot.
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

## Leads, not fixed

- #35: openrazer issue 2454 reports the V3 X drops from driver mode (03) back to normal after
  its idle timeout, and that in normal mode its middle click and sniper button register nothing.
  Neuron flips 00B9 to driver mode only before a host write (`writes::ensure_custody`), so after
  an idle timeout the mouse may sit in normal mode until the next write. Reasserting would need
  a mode read on a schedule, which risks waking an AA-powered mouse; not changed without
  hardware.
- `macro_host`: a cold or dead lane's 20 s warm-wait runs under the global `inner` lock, so
  every invoke/fire blocks behind it. Python-bridge work; flagged `risky`.
