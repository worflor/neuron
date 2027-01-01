# neuron CLI

Everything the app can author, the CLI can author: binds, rebinds, macros, the cast wheel, glyphs,
lighting, profiles, routes, badges, feel, preferences, and the whole setup as one document. Reads are
machine-readable, writes are validated before they touch disk and echo the state that landed, and a
running app picks the edit up without a restart.

Grammar: `neuron <noun> <verb> [args]`. `neuron --help` groups the commands (Devices, Feel, Input, Lighting,
Setup); `neuron <noun> --help` lists the verbs, `neuron catalog --json` lists everything that can be named.
The device verbs live under `neuron feel`; the older top-level spellings (`dpi`, `polling`, `dpi-stages`,
`scroll`, `lod`, `brightness`, `game-mode`, `sniper`, `idle`) and `import-export` still work but are hidden from
help, as are the debug harnesses (`prof`, `probe`, `discover`) and `bind legacy|init`.

## Compatibility Lab

`neuron compat` collects hardware evidence independently of normal device adoption.
It never initializes live dispatch. Only `lighting` sends protocol commands, and only
getters. `collect` reads the registry without migrating app configuration; offline
verbs need neither registry nor hardware access.

```text
neuron compat collect --out LOCAL_DIRECTORY --json
neuron compat inspect LOCAL_DIRECTORY --local-names --json
neuron compat inspect LOCAL_DIRECTORY --device DEVICE_ID --json
neuron compat capture LOCAL_DIRECTORY --interface ID --seconds 10 --consent-input --json
neuron compat export LOCAL_DIRECTORY --device DEVICE_ID --out SHAREABLE_DIRECTORY --json
neuron compat verify SHAREABLE_DIRECTORY --json
neuron compat pack SHAREABLE_DIRECTORY --out ATTACHMENT.zip --json
neuron compat replay APPROVED_INPUT_BUNDLE --json
neuron compat lighting [--pid 024e] [--wait-ms 120] --json
```

`lighting` asks every Razer control collection (each 91-byte feature collection of a
unit) the lighting reads at transaction ids 0x1F, 0x3F, 0x9F and 0xFF: firmware, device
mode, matrix brightness at LEDs 0x05, 0x04 and 0x00 and with VARSTORE, matrix state, and
the legacy brightness, state and game-mode reads. Each cell is an answer, a refusal, a
reply Neuron's validator would reject (wrong tx or CRC), another program's traffic, or
nothing. The report shows what the keyboard atlas expects for the PID and whether the unit
also exposes a HID LampArray. It names no serial, path or product string. Quit other
lighting software for a clean table.

Device and interface IDs are positive and scoped to a single dossier. `--local-names`
shows local product strings for selection; it is not shareable evidence. `--device`
limits inspection or export to a group with its auxiliary interfaces and trials,
leaving the complete local dossier unchanged. Collection includes
unknown and auxiliary HID interfaces rather than using the adoption ledger's
filter. Windows reads input/output/feature fields and PnP Container IDs; grouping
falls back to the existing path heuristic with explicit provenance. Linux retains
raw sysfs descriptors locally; normalized fields and public passive capture remain
unavailable there. Interfaces the OS enumeration backend cannot read may be absent.

The local directory contains `local.json`: paths, device-provided strings, topology
keys and optional recordings. Keep it private. Export builds a new directory from
typed fields, excluding unique identifiers, paths, device strings, raw descriptors,
config and logs. Numeric descriptors, grouping relationships, findings, analysis,
draft issues and SHA-256 artifact hashes are retained. Both destinations must be
new; no existing dossier or bundle is overwritten.

Capture requires explicit consent and a complete vendor-input descriptor without
keyboard fields. Standard keyboard/mouse collections are refused. The recipe is
bounded to 30 seconds, 2,048 reports and 256 KiB of payload; reports stay local. Raw vendor data can
still contain private information. After separately reviewing and approving it,
`export --include-input` includes recordings for offline replay;
`--include-descriptors` separately includes reviewed local Linux descriptor bytes.
Default exports
contain only aggregate bit-variation analysis, which does not establish a control
mapping. Integrity checks are not hardware attestation or proof of anonymity.

`pack` packages only verified artifacts into a new ZIP attachment; `verify` accepts
that ZIP or a directory and bounds archive size and expansion to 64 MiB. Keep edited
issue text outside the bundle so its manifest hashes remain valid.

No command uploads evidence or files GitHub issues. For a manual walkthrough,
see [Compatibility Lab](COMPATIBILITY-LAB.md#try-it-yourself); the
[neuron-device-report skill](../../skills/neuron-device-report/SKILL.md) can guide the same steps.
In the app, a device row's **check** runs `lighting` (or the HID++ or VIA reads) for
that one device. This collector does not claim that a registry capability worked.

## Conventions

| | |
|---|---|
| Output | `--json` on any verb prints one JSON document on stdout. Reads emit their data; writes emit the resulting state (re-read from disk) plus a `live` field. |
| Errors | one plain line `error: ...`, or with `--json` `{"error": "..."}`, on stderr. Exit code 1 for a failure (bad value, missing thing, failed run), 2 for a usage error (unknown command, missing or malformed argument). Nothing is written on a rejected command. |
| Reads | reads never write. `list` reports a device no definition covers as ``new device NAME (pid PID): run `neuron adopt` to learn it``; only `adopt` writes `devices/auto/`. With several devices, `info` describes the first and says `(1 of 3 devices; --pid to pick)`. |
| Chatter | engine start-up lines (`[macro host] ...`) are hidden; `--verbose` or `NEURON_DEBUG=1` shows them. |
| Run root | every config file lives under one directory (`neuron config path`). `NEURON_RUN_DIR` points a session at a scratch directory; tests and dry rehearsals should use it. `neuron status` says whether an app runs and whether it uses this root (`yes, on another run root`). A portable copy whose folder isn't writable uses the per-user root instead; `config path` says so in a note (`fallback` in `--json`). |
| Live reload | a config write signals the running app, which re-reads within about a second (`live`: `reloaded`, `no-app`, `other-root`, `skipped`, `failed`). The signal only goes to an app that uses the same run root: an app publishes its root in `app.pid`, and when `NEURON_RUN_DIR` is set and no such file matches, nothing is sent (`other-root`). `--no-live` skips the signal; `neuron reload` sends it once. Preferences (`config app`) take effect when the app next starts. |
| Indexes | lists (`bind`, `light stack`, `profile route`) count from **0** and are printed by `list`. Edits address an index; `bind rm` also takes `--trigger`. Hardware stages count from **1**, as Synapse numbers them: `dpi-stages --active`, `scroll STAGE`. |
| Specs | `@file` reads a spec from a file, `-` from stdin. |
| Safety | no verb here synthesizes input. Device writes (`button apply`, `idle`, ...) re-read the device and fail loudly on a mismatch; `button apply` also needs `--arm`. The gated writes stay gated. |

### Triggers and actions

A trigger or action is written as a shorthand, an inline JSON object, or an inline TOML table; all three
are the same typed value the config files hold.

```text
--trigger mouse:4                     --action key:ctrl+shift+s
--trigger mouse:tilt-left@00ab        --action key:alt+left
--trigger key:f13@00a8                --action dpi:1600
--trigger macro:M1                    --action macro:my_macro
--trigger input:0x09/0x04@00a8        --action '{"type":"run","cmd":"start \"\" \"https://example.com\""}'
--trigger 'label:Left Ctrl'           --action keys:w:180 ~90 a
--trigger gesture:circle              --action '{"type":"dpi-set","dpi":800}'
--trigger radial:3                    --action '{type="key", key="F5"}'
--trigger app:valorant
--trigger mic-tap  hold:LAYER  cast:2  game-light:APP/EFFECT
--trigger '{"kind":"input","page":9,"usage":4}'
```

`mouse:` takes a button (`left`, `right`, `middle`, `back`, `forward`, `1`..`32`) or a wheel direction
(`wheel-up`, `wheel-down`, `tilt-left`, `tilt-right`); each wheel notch or tilt is one press. A wheel bind
scoped to a mouse with `@pid` stops that mouse's scroll in that direction from reaching the app.

`neuron action list` prints the shorthand ids with a short description of what each does, its parameter
grammar, and a JSON example of every action variant (`does` in `--json`); `neuron trigger list` does the same for triggers. `neuron action check SPEC` and
`neuron trigger check SPEC` resolve a spec, print it normalized as JSON and TOML, and report problems
without writing.

Validation is the GUI's own (unknown keys, DPI range, cps 1-50, empty sequences, scene names, ...).
An unknown key gets a suggestion (`'ctrlx' isn't a key. Did you mean ctrl+x?`). A `turbo:f` with no rate runs
at 10 cps and the confirmation says `(10 cps is the default ...)`; `turbo:f · 12` sets it.
A macro or profile that does not exist yet is an error unless `--allow-missing-refs`, which downgrades it
to a warning in the reply.

The `open / run` action passes its command line to the existing shell helper. A bare URL is not a
Windows command; use `start "" "https://example.com"`. An application name such as `notepad.exe`
also works. `script` with kind `shell` uses the same helper; Python alone uses the warm Macro Host.

Mic gain keeps two distinct contracts: `mic-gain` nudges by percentage points, while
`mic-gain-set` sets an absolute percentage. The dial targets `output-volume`, `mic-volume`,
`scroll-hover`, or `scroll-anchored`; scroll targets preserve their selection through round-trips.

```toml
{ type = "mic-gain", delta_pct = 4.0 }
{ type = "mic-gain-set", pct = 60.0 }
{ type = "dial", target = "scroll-anchored" }
{ type = "lighting-layer", op = "push", preset = "fire" }
{ type = "undo" }
```

`lighting-layer` edits the selected compositor stack in the resident app; the headless daemon has
no compositor target and reports it unavailable. Session Undo records successful audio/profile
changes in the daemon and app; app lighting edits also record their concrete selected device. A
profile Undo reapplies the previous named profile after a complete apply report; it is not a
byte-for-byte snapshot of hardware.
Automatic app-focus profile switches are not journaled, and the first profile activation from an
empty cursor has no restorable prior state. Undo refuses if that resource changed afterward and
keeps the entry for retry. Its session journal clears when the resident session ends.

## Reference

### bind: the Trigger -> Action spine

| verb | |
|---|---|
| `bind list [--layer L \| --base] [--profile P]` | binds with their indexes |
| `bind show INDEX` | one bind |
| `bind add --trigger T --action A [--layer L \| --hypershift] [--pass-through] [--profile P] [--allow-missing-refs]` | add; the same trigger on the same layer is replaced. `--capture` presses a control instead of naming one. A bind on one device's key, middle/side button or wheel blocks it from the app; `--pass-through` lets it through too |
| `bind set INDEX [--trigger T] [--action A] [--layer L \| --base] [--pass-through true\|false]` | edit in place |
| `bind rm INDEX` / `bind rm --trigger T [--layer L]` | remove |
| `bind mv FROM TO` | reorder |
| `bind clear (--base \| --layer L) --yes` | remove a whole layer |
| `bind hold show \| set --trigger T \| clear` | the HyperShift hold key |
| `bind check --trigger T --action A` | validate only |
| `bind live` | the spine as the engine assembles it (binds, cast wedges, glyphs, rhythms, profile binds) |

Without `--profile` binds go to `profiles/gui.rules.toml`, live whatever profile is active. With
`--profile P` they go to that profile's own file and are live while it is active. The HyperShift layer
stance (hold, latch, smart, one-shot) is `feel timing --hypershift`.

### control, action, trigger, catalog

`control list [--pid P]` devices with their controls and bindable specs. `control catalog [--page
keyboard|mouse|consumer|macro|all]` every named control. `control name PAGE USAGE`. `control capture
[--seconds N] [--pid P]` press a control, print its trigger (Windows; with the app running and firmware
functions applied, a pressed button can report its remapped key: name it with `label:` or `input:`).
`catalog` prints actions, triggers, lighting presets and knobs, emblems, profile fields, preference keys
and setup sections in one document.

### button: firmware button functions (rebinding)

A bind whose trigger is a firmware-assignable button is performed by the device itself when the action is
a single key or chord; anything else is performed by the app's interceptor on a private F13-F24 key. The
app applies this plan whenever input is armed.

| verb | |
|---|---|
| `button plan [--pid P] [--plate LABEL]` | per button: `stock`, `firmware` or `host`, and the 7-byte record (no hardware touched). `--plate 12-button` plans for that seated side plate; without it every plate's binds count |
| `button read [--pid P] [--all] [--profile N] [--hypershift]` | what each button holds now (read-only). `--all` walks every button the firmware lists (`02/84`), not just the thumb grid: clicks, tilt, plates. `--profile` 0 is the live direct profile, 1..5 the onboard slots |
| `button apply [--pid P] [--plate LABEL] --arm` | write the firmware part, each write read back; host-performed binds stay stock (the CLI has no interceptor). Volatile: the device forgets on replug |
| `button restore [--pid P]` | factory functions, verified |

`neuron remap` is retired: it wrote `15/02`, which never changed what a key emits. It now authors the bind
(`--key <stock key> --to <key>`), and `--reset` points at `button restore`.

### macro

`macro list`, `macro show NAME`, `macro add NAME (FILE \| - \| --source TEXT) [--mode raw\|bound]
[--no-check]`, `macro rm NAME` (reports binds still naming it), `macro mode NAME raw\|bound`, `macro check
(FILE \| - \| --name N)`, `macro run (NAME \| --file F) [--arm]` (input helpers are traced, not fired,
unless `--arm`; `macro run --file F` runs a candidate once in a disposable Python process and gives
it up to 10 minutes to finish), `macro options NAME [--set JSON]`, `macro prelude`. A macro runs from a trigger with
`--action macro:NAME`. `add` checks the source with the bundled Python and registers it warm;
`--no-check` writes the file without a runtime.

### cast, gesture

`cast show`; `cast set [--trigger T \| --capture] [--activation "tap hold"] [--sectors N] [--deadzone D]
[--assist 0-0.6] [--mode auto\|radial\|gesture] [--hyper on\|off]`; `cast wedge list|set N --action A
[--hyper]|clear N [--hyper]`; `cast rhythm list|set TAPS --action A|rm TAPS`; `cast glyph bind NAME
--action A | unbind NAME`; `cast init`, `cast run`.

`gesture list`, `record NAME [--trigger T]`, `rename OLD NEW`, `delete NAME`, `clear --yes`, `bind NAME
--action A`, `unbind NAME`, `tune ...`, `match`, `selftest`. Recording needs the physical stroke; binding,
renaming and deleting do not.

Limits are the GUI's: 3 wedges up to what the deadzone allows, assist 0-0.6, activation phrases parse as
`tap`/`hold` (a hold only last).

### lighting (`light` is an alias)

A look is a bottom-up stack of layers: a pattern, its knobs, a colour spectrum, an optional region, a
blend. It lives on a profile (`--profile P`, painted by `profile apply`) or as a device's saved look
(`--pid HEX`, resumed by the app at launch).

| verb | |
|---|---|
| `lighting catalog` | presets, patterns, knob schemas (range, enum options, toggles) |
| `lighting stack list --profile P` | layers, bottom first, with problems |
| `lighting stack add (--preset S \| --pattern K \| --spec JSON) [--color RRGGBB] [--gradient A,B,..] [--motion drift:0.5] [--blend add] [--opacity 60] [--duck] [--param k=v]... [--region 0,1,2 \| --rect r0,c0,r1,c1 --board 6x22] [--disable] [--at N]` | add a layer |
| `lighting stack set INDEX ...` | edit in place (`--no-duck` stops ducking) |
| `lighting stack rm INDEX`, `mv FROM TO`, `clear --yes`, `replace JSON` | |
| `lighting saved save NAME [--tags A,B] --profile P` | save a validated layer stack as a reusable effect; reports replacement |
| `lighting saved list`, `rename SLUG NAME`, `delete SLUG --yes` | list, rename (never over another) or remove saved effects |
| `lighting saved export SLUG [--out FILE]`, `import FILE` | share a plain TOML stack; stdout export is TOML, or one JSON document under `--json` |
| `lighting fps --pid HEX [N]` | stream frame rate 1-30, `0` clears |
| `lighting apply NAME` | paint a profile now (same as `profile apply`) |

Knobs are checked against the pattern's own schema; an enum knob takes an option name or index. A
hand-painted per-key frame is a `custom` layer: `--spec '{"pattern":"custom","frame":[[r,g,b],...]}'`.
The built-in `wildlife` preset (`life` pattern) runs its cellular habitat without live input. Its only
knobs are `speed` and `density`; key contacts use the resident read-side edge stream where available.
For example: `neuron lighting stack add --preset wildlife --profile work`.
The older `lighting run|effect|mirror|keytest|cellsweep|cells` verbs are the hardware bench and unchanged.

### share

A share carries one saved effect or one spectrum, whole: a code to paste into a chat, or a readable
`.neuronshare` file (JSON). Nothing is fetched. Reading a share changes nothing; keeping one adds a
saved effect and never replaces one.

| | |
|---|---|
| `share effect SLUG [--credit TEXT] [--note TEXT] [--file PATH] [--link]` | a saved effect as a code (`--link`: a link that opens in a browser); `--file` also writes a `.neuronshare` |
| `share spectrum INDEX --profile P [--name N] [--credit ..] [--note ..] [--file PATH] [--link]` | one layer's spectrum as a code or link |
| `share palette NAME [--credit ..] [--note ..] [--file PATH] [--link]` | a palette (yours, kept or built-in) as a code or link |
| `share inspect CODE\|LINK\|@FILE\|-` | what it holds, what it reacts to, and where keeping would put it |
| `share keep CODE\|LINK\|@FILE\|- [--name N] [--dry-run]` | keep a share: an effect on your shelf, a spectrum in your palettes |

A code is `neuron-share:v1:` and base64url; pasted with chat text around it, the code is found. A
saved-effect TOML from `lighting saved export` reads too. A code over 1,800 characters still works,
but the command says to send the file. Keeping the same look as one already saved does nothing and
says where it is; a taken name gets the next free one (`Dusk 2`). A share from a newer neuron, or one
damaged on the way, is refused whole with the reason. `credit` and `note` are the sender's words, not
verified, and are never filled in for you.

### palette

Your palettes: named spectra, yours or kept from a share, in your order. Using one copies it into a
layer, so editing or deleting a palette changes no saved look. The built-in ramps work by name too.

| | |
|---|---|
| `palette list` | built-in ramps, then yours with where each came from |
| `palette show NAME` | its spectrum as JSON |
| `palette save NAME --layer N --profile P` | keep a layer's spectrum; the same one already kept is reported |
| `palette use NAME --layer N --profile P` | put it into a layer |
| `palette rename NAME TO`, `mv NAME POS`, `rm NAME --yes` | names are unique ignoring case; a taken one is refused |

`share palette NAME` makes a code from one; `share keep` adds a received spectrum as an imported palette.

### profile

A profile is settings, a lighting stack and its own binds.

`profile list|show NAME|active`; `profile new NAME`; `profile set NAME KEY=VALUE...` (fields: dpi,
dpi-stages, polling, brightness, lod, idle-secs, in-game-polling, disable-alt-tab, disable-win,
disable-alt-f4, disable-alt-esc, persist; `unset` clears an optional one); `profile save NAME [--dpi ...] [--lod 0|1|2]`; `profile apply
NAME [--live]` (`--live` has the running app apply it through its own device session); `profile rename
FROM TO` (binds and routes follow); `profile delete NAME --yes`; `profile capture NAME` (reads the
hardware); `profile export NAME [--out F]`; `profile import FILE [--replace] [--allow-code]`.

`profile route list|add APP PROFILE|rm INDEX|mv FROM TO|default PROFILE|--clear`: which focused app
switches to which profile. First match wins; `default` is where a non-matching app returns.

### feel

`feel show`; `feel timing [--hold-ms N] [--gap-ms N] [--coyote-ms N] [--hypershift hold|latch|smart|one-shot]`;
`feel sniper [--trigger SPEC \| --trigger] [--dpi N] [--unbind]` (`--bind` is the old spelling; bare `--trigger` presses a control); and the device verbs
`feel dpi|polling|stages|scroll|lod|brightness|game-mode|idle`, identical to their top-level forms (`brightness` also accepts `--pid PID`). Every
device write is verified by read-back.

### fan

`fan [--rpm 500..=3200 | --off] [--pid PID]`: Razer Laptop Cooling Pad (`1532:0F43`) requested fan speed in 50 RPM steps, or off/release command with lighting left on (unverified on hardware whether firmware stops the blades or resumes auto control). No flag prints range and gate state. Writes require `NEURON_COOLING_PAD_FAN_WRITE=1` until verified on hardware; the pad has no tachometer.

### badge

`badge list`, `badge set PID [--emblem mouse|keyboard|keypad|pad|stick|headset|mic|dial|fan|device] [--name N]`,
`badge clear PID`.

### pocket

`pocket NAME` swaps a named slot with the system clipboard, carrying every supported clipboard
format. `pocket --list` shows metadata only; with the resident app it includes session slots, while
offline it lists durable slots only. `pocket NAME --inspect` explicitly prints that slot's text
body when present. `pocket NAME --delete` removes its durable file before reporting success.
`pocket --history` lists the resident app's newest-first, in-session displaced snapshots without
their contents; `pocket --history-item INDEX` explicitly prints one item's text, and
`pocket --clear-history` clears the session list. History commands require the resident app.
`pocket --sigil FILE.svg` exports the named slot's content sigil. CLI pocket swaps are durable
because the one-shot process exits after the operation.

Clipboard text actions use `clipboard-transform` with a JSON array of ordered operations, for
example `[{"op":"trim"},{"op":"uppercase"}]`; a stored Python macro can join the same chain,
for example `[{"op":"macro","id":"rewrite"}]`. It receives the current intermediate text as
`ctx.clipboard` and must return a Python `str` (an empty string is allowed). One macro operation is
allowed per transform; macro-backed transforms run asynchronously and require input to be armed.
Supported operations are listed by `action list`. `pocket-history` restores a newest-first history index. `screenshot` captures the
virtual desktop by default, or accepts `window` / `region`; a typed JSON `Screenshot` action may
also set an explicit PNG `path` and `clipboard` destination. The native screenshot action is
Windows-only. Headless CLI/daemon screen and window captures report their completion to stderr;
region selection requires the resident app overlay and is refused immediately by the CLI/daemon.

### config, status, reload

`config path`; `config app list|get KEY|set KEY VALUE|unset KEY` for the GUI's `app.toml` (notifications,
accents, phoenix, start_minimized, the CONNECTIONS settings, ...; values are type- and range-checked;
secrets such as the OBS password are never read or written here). `status` gives version, run root,
whether the app runs, the active profile and counts. `reload` signals the app.

### universal

Read-only discovery and capability-spine tooling across non-Razer protocols (all non-Razer protocol
families remain experimental, mock-tested / source-derived until run on real hardware):

```text
neuron universal list [--live] [--json]
neuron universal protocols [--json]
neuron universal midi [--json]
neuron universal watch [--opentrack-port 4242] [--duration-secs 0]
neuron universal capture [--vid HEX] [--pid HEX] [--json]
neuron universal forensics [--json]
neuron universal doctor [--json]
neuron universal nintendo-inspect [--dump-spi PATH] [--json]
neuron universal light [--vid HEX] [--pid HEX] (--hex RRGGBB | --off) [--json]
neuron universal pair-wiimote [--guest]
neuron universal pair-ds3 <HOST_MAC>
```

`list` deduplicates attached USB/BLE/I2C HID interfaces through `UniversalDeviceRouter` without
writing to devices; `--live` opens live backends via `UniversalSession::reconcile` (refusing
ambiguous VID:PID matches when exact path/instance keys are unavailable) and expands Logitech
Bolt/Unifying/Lightspeed receiver slots. `protocols` prints all 79 built-in protocol families with
maturity labels. `midi` enumerates OS-native MIDI ports (ALSA rawmidi on Linux, WinMM on Windows).
`watch` listens for loopback OpenTrack UDP and OS-native MIDI input. `capture` emits a zero-PII
read-only JSON hardware fixture (hashed serial/MAC, report lengths, descriptor/`HidP_*` map
summary, hints). `forensics` reads SMBIOS Type 0/1/2 board identity and cross-bus USB/I2C HID RGB
classifications without writing. `doctor` runs read-only host USB xHCI root-hub ghost-port,
USB class filter (`USBPcap`/`VBoxUSBMon`), `HidHide`/vendor-service, and Bluetooth radio/ghost
diagnostics. `nintendo-inspect` inspects connected Nintendo Wii/Wii U/Switch HID controllers
(model, bus, Switch `0x02` firmware/BT MAC, read-only `0x10` SPI shell colors, serial, stick/IMU
calibration + deadzone/range params, optional 512 KiB `0x10` SPI archival backup via `--dump-spi`,
and Wii/Wii U `0x15` status + `0x04A400FA` extension identification with volatile unencrypted
extension unlock if uninitialized). `light` pushes a volatile RAM-only
RGB colour (or `--off` blackout/restore) to matching OEM RGB controllers under `writes_paused()`
and `WorkplacePolicy`. `pair-wiimote` and `pair-ds3` are explicit pairing writes.

### update

The running app owns its updater; these drive it through livesync and read what it shows from
`update/live.json`. `update status` prints this version, whether this copy updates itself (and
why not), the newest release, when it was last checked, and the app's update phase and download
progress (`--json`: `version`, `updates_itself`, `why_not`, `app_running`, `latest_release`,
`last_check`, `phase`, `offered`, `progress`, `error`, `preview`, `status`). `update check` asks
for a newer release now, through the app when it runs and from the CLI when it does not.
`update install` has the app download, verify, install and restart; it needs the app running.
`update preview <phase>` shows the update UI in `available`, `downloading`, `ready`, `installed`,
`installing`, `updated`, `rolled-back` or `error` with this build's own notes, fetching and
installing nothing; the pill's buttons then walk the states. `update preview off` ends it. It
works in any build.

### report

`report bug [--what TEXT]` writes `reports/bug-<date>-<time>/` under the run root (`report.md` from the
bug template, with version, OS build and connected devices, plus the tail of `neuron-crash.log`) and a
zip beside it. The home folder, user name and PC name are scrubbed. It prints the folder, the zip, a
pre-filled new-issue URL and a prompt for a coding agent (`--json` gives `dir`, `zip`, `issue_url`,
`agent_prompt`). Nothing is sent anywhere.

### dump, apply: the whole setup

`neuron dump [--only rules,cast,...] [--vault] [--out F]` writes TOML (JSON with `--json`). Sections:
`rules` (always-live binds), `cast`, `feel`, `apps` (routes), `bindings`, `profiles` (each with lighting
and binds), `badges`, `macros` (sources) with their option values, `app` (preferences, secrets removed),
and with `--vault` the glyph shapes.

`neuron apply FILE [--dry-run] [--prune] [--strict] [--check-macros] [--allow-code]` makes the
machine match the document. A section in the document is authoritative for that part; a section left
out is untouched. Everything is validated first and nothing is written if anything is wrong. Applying
is idempotent: a section already equal to disk is reported `unchanged` and not rewritten. `--prune`
also deletes profiles, macros, badges and preference keys the document omits; `--strict` makes
unresolved macro/profile names errors. The reply lists each section with `unchanged`, `updated` or
`would-update`.

A document that adds RAW macros, binds that run a command, shell script or program, screenshots
saved to a path, or profiles that write onboard memory is refused, with each item listed, unless
`--allow-code` is given. Items already installed don't count, so re-applying your own dump needs no
flag; restoring it onto a fresh machine does. `profile import` follows the same rule.

## JSON shapes

```text
bind list/add/set/rm/mv   {store, path, rules:[{index, layer, trigger:{kind,...}, action:{type,...},
                           trigger_text, action_text}], outcome?, index?, rule?, warnings?, live}
action check              {ok, action, action_text, toml, issues:[{severity, message}]}
cast show                 {trigger, activation, sectors, deadzone, assist, mode, hyper_radial_on,
                           wedges:[{index, compass, action}], hyper_wedges, glyphs, rhythms, slots, complaints}
profile show              {name, summary, profile:{...}, binds:[rule...]}
lighting stack *          {target, layers:[LayerDef...], issues, paint, live}
control list              {devices:[{pid, name, emblem, def, controls:[{name, spec, trigger, ...}]}]}
dump / apply              a setup document / {sections:[{section, status, detail}], issues, applied, live}
```

## Appendix: capability matrix (GUI -> CLI)

| GUI | CLI |
|---|---|
| Bindings: add (press-to-bind), edit, remove, reorder, base and HyperShift, hold key, stance | `bind add --capture`, `set`, `rm`, `mv`, `hold`, `feel timing --hypershift` |
| Every action in the picker, and every `Action` variant | `--action` shorthand or JSON/TOML; `action list`, `action check` |
| Triggers: control, glyph, radial sector, app focus, mic tap, hold layer, cast rhythm, game light | `--trigger` of each kind; `trigger list` |
| Controls with names, capture a control | `control list`, `control catalog`, `control capture` |
| Rebinding a device button in firmware | a bind, then `button plan`, `button apply --arm`, `button restore`; the app applies it itself |
| Macros: list, open, save, delete, options, raw/bound | `macro list|show|add|rm|options|mode|check|run` |
| Macro block editor | write the Python source (`macro add`); `macro prelude` documents the API |
| Cast: trigger, rhythm, sectors, assist, hypershift wheel, wedges, rhythm map | `cast set`, `cast wedge`, `cast rhythm` |
| Glyphs: record, rename, delete, clear, bind | `gesture record|rename|delete|clear|bind`, `cast glyph` |
| Lighting: effect tiles, stack, colours, knobs, motion, region, blend, fps | `lighting catalog`, `lighting stack`, `lighting fps` |
| Lighting: hand-painted frame, import a light file | `--spec` custom layer; `import FILE` |
| Profiles: capture/save, apply, rename, delete, default, app rules | `profile new|set|save|capture|apply|rename|delete|route` |
| Device badges | `badge list|set|clear` |
| Feel: DPI, stages, polling, brightness, scroll stage, LOD, sleep timer, game mode, sniper | `feel ...` (and the top-level verbs) |
| Cooling pad fan speed / release (`1532:0F43`) | `fan [--rpm RPM \| --off] [--pid PID]` (gated behind `NEURON_COOLING_PAD_FAN_WRITE=1`) |
| Timing windows, tap/hold, coyote | `feel timing` |
| Settings: accents, notifications, connections, phoenix, launch to tray | `config app ...` |
| Import wizard | `import` (survey, lists Synapse 3 mapping logs), `import FILE [--apply]` (a Synapse export, or a Synapse 3 `*Mapping*.log`) |
| Onboard storage, backup, verify | `storage`, `backup`, `verify` |
| A device row's check (Razer) | `compat lighting --pid PID`; the HID++ and VIA checks and the prefilled device report are app-only |
| Pockets, audio endpoints | `pocket`, `audio` |
| Everything authored, at once | `dump`, `apply` |

Not reachable from the CLI, and why:

| GUI | why |
|---|---|
| Scroll stage table, in-game polling split, Snap Tap | active scroll-stage selection uses `scroll` (`0x15/0x00`); the old `0x0B/0x02` stage table is unsupported. in-game polling and Snap Tap profile fields can be authored and applied automatically when the device supports them |
| Live lighting preview, brush painting, stroke previews | interactive by nature (`cast run`, `radial pick`, `lighting run` are the terminal equivalents) |
| Teleport/whiteboard "try now", overlay instruments | drawn by the resident app; bind them (`--action teleport`) |
| Chroma lab names, hides, scenes | persisted by the app in `chroma/<exe>.toml` and edited from the live Chroma lab; binds to lab effects still work from the CLI (`--trigger game-light:APP/EFFECT`) |
| Weave material knobs, input arm stance, pause writes | per-session app state, not persisted |
| OBS password | a secret; set it in the app |
| Start with Windows | a registry value owned by the app |
| Purge Synapse | destructive and confirmed in the app |
