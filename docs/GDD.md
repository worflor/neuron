> **kind:** feature design — what neuron does, how it behaves, and why each piece
> is shaped the way it is. The counterpart to [`TDD.md`](TDD.md), which covers how it
> is built. If you want the pitch instead, that's the [README](../README.md); if you
> want what actually works today, that's [`STATUS.md`](STATUS.md).

# Neuron Feature Design

Every subsystem, in depth. The README is the front door and stays short on purpose;
this is the whole house.

One thing frames all of it. neuron is not a settings panel with features bolted on —
it is **one engine with one primitive**, and every capability below is something that
plugs into that primitive. That is why a drawn glyph and a button press and the
foreground app changing are all the same kind of thing here, and why adding a new
input source does not mean adding a new pipeline.

## contents

- [the idea: `trigger → action`](#the-idea-trigger--action)
- [talks to your gear](#talks-to-your-gear) — device control · lighting · audio
- [what you bind](#what-you-bind) — the spine · spellweaving · macros & beacons
- [won't surprise you](#wont-surprise-you) — the arm gate · safe writes · confirmations
- [life after synapse](#life-after-synapse) — import · purge · discover
- [the app](#the-app)

---

## the idea: `trigger → action`

everything in neuron is **one primitive**. *something happened* (a `Trigger`) so *do this* (an `Action`). that's the magic. a button press, a drawn glyph, a radial flick, the foreground app changing, a tap on your mic, a held hypershift layer are all `Trigger`s; a keystroke, a macro, a dpi cycle, a profile switch, a python script, "teleport to the other monitor" are all `Action`s.

**the triggers**, *something happened:*

| trigger | fires when |
|---|---|
| `Input` | a hardware button or key goes down, or a mouse wheel notches or tilts (each notch is one press) |
| `Gesture` | a drawn glyph is recognised |
| `RadialSector` | a held flick lands in a wheel sector |
| `AppFocus` | the foreground app matches (e.g. `valorant.exe`, `obs.exe`) |
| `MicTap` | the mic's mute is toggled at the device |
| `Hold` | a hypershift layer is held |
| `Cast` | the spellweave activation rhythm fires |
| `GameLight` | a connected Chroma game plays a recurring lighting effect, as the Chroma lab grouped it; it may only drive feedback actions, never input, clicks, macros or commands |

**the actions**, *do this:*

| group | what's in it |
|---|---|
| **input** | key / chord, mouse button, media key, autofire (turbo), ghost-paste, echo-last |
| **device** | dpi set + stage-cycle, sniper (hold to drop to precision DPI), scroll-stage cycle, profile switch + cycle |
| **audio** | mic & output mute/gain, momentary mic (push-to-talk), output flip |
| **macros** | run a sequence, run python (which can itself call another macro) |
| **instruments** | teleport, tether, whiteboard, glance, window verbs (summon · banish · pin · kill), dial, knockback, control |
| **system** | run a shell command, lock, sleep, curtain, pocket |
| **integrations** | OBS: switch scenes, start and stop streaming or recording |

polling and brightness aren't in that list on purpose. you set them from the GUI, the tray, or the CLI, but they aren't bindable actions.

**press-to-bind anything and everything**: don't like my setup? make it yours

a bind on one device's key, middle or side button, or wheel owns it: the app underneath never sees the press, only what the bind does. windows' input hook can block a press but can't say which device sent it, so neuron matches a blocked press to the device you're using: the last one to type, move, click or scroll where windows could see it. a wheel bind counts whole notches, so a smooth-scrolling wheel fires once per notch. set **original** to **passes through** and the press reaches the app as well; the bind then fires from the event windows tags with its device, so it never guesses.

## talks to your gear

first, how neuron reaches a protected device without installing a driver. razer's vendor control collection answers `HidD_Get/SetFeature`, and those IOCTLs are `FILE_ANY_ACCESS`, so neuron opens the device with `dwDesiredAccess = 0`. windows blocks `GENERIC_READ/WRITE` on a mouse; it doesn't block access-zero feature reports. that gives neuron the same feature-report path synapse uses without bundling a kernel driver, and avoids the vulnerable-driver dependency that has caused trouble for other RGB tools.

### device control

the bread and butter: DPI (a single value or the full stage cycle), polling rate, brightness, idle/sleep timer, scroll stage, lift-off distance, onboard-storage accounting, battery and charge state. reads decode the device's own bytes and match synapse byte-for-byte: DPI comes back as a big-endian X/Y pair, the onboard pool reports the same "% remaining" math synapse shows (`free = available + recycle`).

Settings and profile capture follow the selected device. A cable and receiver appear as separate links unless the operating system identifies them as part of the same device. When a selected link disappears before its queued operation starts, the operation reports that the device is unavailable.

a bind on the naga's thumb grid runs **in the mouse itself** whenever the mouse can express it. bind a thumb key to `g` or `ctrl+s` and neuron writes that into the mouse's own button table (`02/0C`), so the button emits the key at the source: no hook, no injection, no double-send. a bind the firmware can't express (a macro, an app action, anything on a hypershift layer) gets a private key only that button sends (`f13`-`f24`), which neuron swallows and runs. every write is read back through `02/8C`. the functions live in the mouse's volatile direct profile, which only runs in normal device mode, so neuron keeps the naga in normal mode, puts them back on connect and wake, and restores the factory button functions when input is disarmed. On exit, it starts that restore once ongoing device work has stopped.

some of it the device just *volunteers*. press the onboard DPI button, toggle the scroll stage, or snap a magnetic side-plate onto a Naga and the mouse pushes its own HID report saying so; neuron hears it on a separate read channel and turns it into a live readout, the same instant-OSD path synapse listens on without polling.

polling covers both the legacy divisor path (1000/500/250/125 Hz) and the hi-res "HyperPolling" path up to 8000 Hz where the device exposes it. The HyperPolling card shows a rate only once the device has echoed it back after a write; until then the readout is a dash. A picked rate stays a pick until apply lands it, and apply stays off until a rate is picked. DPI stages write the whole table at once (`0x04/0x06`, openrazer-confirmed, verified live on a Naga V2 Pro) with a chosen active stage. sniper / on-the-fly DPI (a hold-to-drop-to-precision binding razer never put on MY mouse) is here too.

### lighting

razer's lighting hardware speaks two dialects, and neuron confirmed both live: the **legacy** keyboard class `0x03` (effect-first, key-grid) and the **matrix** modern class `0x0F` (per-LED). neuron's model covers both. semantics in code, every opcode / matrix dimension / effect-id in device TOML, which the device itself fills in when first seen. three things run on that model:

- **native firmware effects** (off / static / breathing / spectrum / wave / reactive / starlight, where the firmware has them) invoked by their real effect-id byte and run on-device. they survive synapse being uninstalled, and on matrix devices persist to onboard memory.
- **per-key custom frames** painted at the device's *true* LED count, one report per matrix row, never downsampled. you can paint directly on the device in the GUI.
- **an open effects engine** that computes frames host-side for anything the firmware lacks.

When a native Chroma game exits, its lighting fades back to the profile. LEDs without a profile colour fade to black.

that last one is the fun part. a custom effect is two halves that compose, a **pattern** and a **spectrum**:

```rust
trait Pattern { fn field(&mut self, rows: u8, cols: u8, t: f32) -> Field; }
```

the **pattern** is the shape and motion (a heat sim, a scroll, a keypress ripple, an aurora flow field), and for each cell it emits just a position and a brightness (or, for the screen ambilight, colour directly). the **spectrum** is the colour, and it's a whole *program*: a gradient of N stops, with its own motion, played across a keyframe timeline. the pattern says *where* light lands and how bright; the spectrum says *what colour* at that spot and time; compose them (`cell = spectrum.at(t, u) × intensity`) and a small set of shapes × colour programs covers every look.

a preset is just a pattern plus a spectrum, pure data, no code (adding your own pattern or preset is covered in [contributing](../CONTRIBUTING.md)). and a spectrum is only as complicated as you make it: one stop is a solid colour, two is a gradient, add motion (drift / cycle / breathe / flow) and it animates, add keyframes and it sequences over time. it serialises down to the tightest shape that still describes it (a bare hex for a solid, an array for a gradient, a table only when you ask for more). the built-in presets:

Eight named gradients (rainbow, fire, aurora, thermal, sunset, meadow, tidepool, bubble) sit under the colour picker as one-click bases, and the editor header names the palette in its own colours. Effect tiles that colour through the spectrum carry a small chip that opens in place into suggested pairings: hand-picked ones first, then the best gradients by a lightness and hue score, never the effect's own colours. A pairing can also set a mode, like Cascade's matrix or Comet's light painting.

The spectrum header switches between two colour pickers. The first is the hue strip that opens under the hex field. The second addresses a colour as lightness, vividness and hue in OKLCh: a plane sets lightness and vividness at the current hue, a rail sets hue at the current lightness and vividness, each drawn with the colours a click would give, and the rail ticks the other stops' hues. Changing hue keeps how light the colour looks, and a grey keeps the hue it was reached from. With the second picker come suggestions, shown where the thing they change is. While you recolour a stop, a colour suggested for that stop is a dot of that colour on the plane, at its own lightness and vividness, with a tick at its hue on the rail: it sits where you would have picked it by hand. A suggestion for the whole palette is a capsule in a row under the picker: carry the change through the neighbouring stops, even out a ramp whose lightness doubles back, or mix through hue where a direct blend goes grey. Resting on a dot or a capsule shows it on the strip and the board, leaving puts the palette back, and only a click keeps it; the row then offers the way back as a capsule marked undo. A dot on show says in a few words why it is offered. A drag across the plane never lands on a dot, and a palette nobody is editing gets no offers. A stop just added is the exception: it is offered colours before anyone has picked one. `hold` beside the add and remove keys holds the selected stop against every offer, marked by a bar at the foot of its handle; holds last for the session. The prism picks the colour it draws. Clicking the plane or grabbing a stop on the strip hands the picker the keyboard: arrows step lightness and vividness, Shift with left or right steps hue, Tab puts the first choice on show (a second Tab keeps it; holding Tab numbers the offers so a number key shows or keeps that one), Enter keeps the keyed offer on show, R rolls a palette, Ctrl+Z takes the way back, and Escape puts the palette back (then drops keyboard focus). The page keys 1 to 4 keep switching pages while the picker has focus.

The offers come from [Luma-T](https://huggingface.co/woflo/Luma-T), a learned colour palette model that ships with neuron and runs natively (Luma core v4.6 with spreads calibrated by stop count, and taste head v7; `models/colour-model.lumacore` and an optional matching `models/colour-taste.lumataste` in the run root replace it). When a taste head is attached the model answers alone: its silence is a judgement, so the fixed colour rules stay quiet too (they only run when a core model without a taste head is loaded). The rules answer at once; the model is asked on its own thread once a drag has settled, and its answer joins the row if the palette is still the one it was asked about. It answers four questions, each weighed against leaving the palette alone: a colour for a new stop, another colour for the stop being recoloured (a short move is put to it as "roughly this way, about this far", a long one as the colour now tried), how the other stops could follow that change, and which other stops look out of place. It reads the other palettes in the lighting stack as the owner's taste. It also shows its view before offering anything. A stop it would move even with "leave it" favoured wears a small amber squiggle under its chip on the strip, whether or not an edit is in progress, with a pip beneath it in the colour the model would rather see; that colour is a dot in the picker once the stop is selected. Behind the plane it draws its terrain for the selected stop like a relief map: rings around the colours it would put at that place in the palette, and on the rail a skyline that stands tallest at the hues where that ground lies. The terrain reads the other stops and not the selected stop's own colour, so it holds still while the stop is dragged. Its proposals stay within a fixed distance of the colours they replace. Every offer, whatever makes it, is checked so it cannot change the stop count, positions or a held stop, and at most three of each kind are shown. `ask` (or Tab when nothing is offered) lists the options the model would otherwise keep to itself, drawn faint, a few more each time. `roll` generates a palette: around this one, fresh (three to eight stops, mostly three or four), like the owner's other palettes, or by chance; the model fills the stops around the held colours or a random anchor, so rolls tend to hang together. Every roll keeps the held colours: around this one they stay exactly, and the other modes put each, in order, at the new stop nearest where it sat. Keeping a roll, or going back, keeps the hold on those colours. A roll goes on show at the head of the row and is kept like any offer. Picks and the offers shown for them are appended to `models/picker-sessions.jsonl` in the run root, in Luma's session-log format (colours, positions and timings only); the model refits the person's taste from it after every offer taken or passed over (a slate counts as passed over only after it was on screen for 0.8 s). `picker_journal = false` in the preferences turns it off; nothing sends that file anywhere. The second picker is the default; `v1` in the spectrum header switches back.

| preset | pattern × spectrum |
|---|---|
| `fire` | a real upward heat sim, run through a *recolourable* ember→white gradient; paint it blue and it's cold fire |
| `typing heat` | every keypress deposits radial heat that cools the way heat actually does (radiatively, lingering) over an incandescent ramp |
| `wildlife` | a seeded Conway habitat: little colonies age, contact feeds exact keys, and the palette follows spring, summer, autumn, and winter |
| `tidepool` | shallow sunlit water: 2D wave tank with reflective boundary walls, directional wakes, held-key diffraction, colliding seafoam, and Snell's-law caustic photon focusing |
| `aurora` | a multi-octave flow field under an animated, settable aurora palette |
| `wave` / `cycle` | a hue rolling in the chosen direction, or a board-wide hue cycle |
| `cascade` / `comet` | rain and shooting streaks with real head→tail gradients (type the key a comet's head sits on to *break* it); comet's light painting leaves a long fading trail |
| `starlight` / `reactive` / `ripple` | stars twinkling and fading, the key you pressed lighting up, rings spreading from each strike |
| `audio meter` / `pulse` | your live output *or mic* peak, or live CPU and RAM, painted low→high |
| `ambient` | the whole board as an ambilight, mirroring your screen |
| `static` / `breathing` / `colorwheel` | the classics: one colour, one colour rising and falling, a hue wheel turning around the centre |
| `vitals` | your battery and charge level, drawn as a gauge |
| `onair` | lights wherever you paint it while your stream is live (reads OBS) |
| `miclight` | lights wherever you paint it while your mic is muted, or while it's hot |
| `modeheld` | lights while a hold layer or sniper is engaged |
| `signal` | a light your macros drive directly: `neuron.signal(n, v)` |

Palette drift with a clamp boundary stays at the endpoint once it reaches it. Wrap and mirror boundaries keep the palette moving.
Saving preserves exact stop positions and keyframe settings, even with a single stop or frame.

the catalog groups presets by what feeds them: pure light shows, ones that react to your keys, and ones reading a live feed. Wildlife runs without live input and uses the same 64-second seasonal loop for its biology and four-frame default palette. A faint habitat glow follows its sunlight and soil even when colonies empty. Its key reactions use the passive read-side keyboard edge ring when the resident pump is available; polling-only surfaces keep best-effort behavior.

and since a frame is just data, a data readout is just another layer. your device's live vitals (battery and charge) render as a `vitals` layer in the same stack as any effect, so you drop it wherever you want on the board, at whatever size, and stack it over a running effect with the effect showing through around it. edits stream to the board as you make them, there's no apply button. the CLI keeps the cross-device version too: **`lighting mirror`** paints one device's state onto another's LEDs, your mouse's battery gauge across the keyboard's number row. synapse silos every device and openrazer has no cross-device layer :P

**share a look.** the ↗ on an effect copies a link, with the look's name in front of it, ready for
any chat. the link opens a page that draws the look in the browser, so a friend without neuron still
sees it, and offers `open in neuron`, `copy link` and `get neuron` (which leaves the look on the
clipboard for neuron to find when it starts). the look lives in the part after `#`, which a browser
never sends, so nothing is uploaded and there's no account. a chat's link preview can't show the look
for the same reason; the name in the message carries it. right-click copies the bare code instead, or
the link with a note: the tile's name (or the line naming a palette under its shelf) becomes a field for a line to them, up to
140 characters, and enter copies it, empty or not. `neuron share` makes either, with `--note` and
`--credit`, or a `.neuronshare` file.

a share reaches neuron however it travels: `neuron://` and a double-clicked file open it in the running
app, `paste share` and `open` read one in Lighting, and a link or code you copy wakes in neuron the
moment you switch to it (only text carrying neuron's share prefix is looked at, and the same share
opens once). it arrives in three beats once decoding has finished: a hairline pulse, the colour
opening from the centre as its stops drop into place, then the name. the strip it lands in wears the
purple of things from someone else, and says what it is, what it reacts to, and who sent it with their
note. opening it changes nothing. `try` dissolves your board into it as an ordinary edit (`put back`
restores what was there), and `keep` puts a copy on your shelf beside yours, leaving it on the board
if you were trying it; a shared palette goes into the layer or into your palettes. the same look
already saved is recognised, a taken name gets the next free one, and a name in any script keeps as
written, so keeping never replaces anything. a share from a newer neuron, or one a chat mangled, is
refused whole with the reason. share text is limited to 4 MiB, and a link can pass through up to four
layers of URL escaping.

**your palettes.** the row of ramps under the spectrum editor is a shelf: the built-in ones, then
yours in your order. the `+` keeps the layer's palette; right-click a chip to use, share, rename, move
or delete it (a built-in one saves as a copy you can edit). the hairline round a chip says where it
came from: a thin neutral line is built in, accent is yours, purple is one you kept from a share, and
hovering names it and who sent it. using a palette copies it into the layer, so deleting it later
changes nothing you've saved. saved effects wear the same frame on their previews, and right-click on
any tile loads it, layers it above or below, or copies its link or code; a saved one renames in place.

**stack sense.** layering is the choice you make; how a layer lands on the rest is neuron's job. it records each layer on its own for a few seconds and re-blends what it saw, so it judges the stack the way you'd see it. a look dropped in from the catalog starts in whatever blend and opacity lets it and everything under it read best.

when one layer buries another, a line above the stack rows says so ("Tidepool and Starlight hidden under Wildlife"), with up to three fixes under it ("Wildlife → screen", "Wildlife → 35%", "Wave ↑ above Wildlife"). like a linter, the line has a tier: a quiet note when two layers wash out a little to white, amber when a layer is buried but still partly shows, red when it's as good as invisible. the strip grows in when there's trouble and folds away when there isn't. rest on a fix and the board plays the stack with it, from what neuron recorded; your layers, the controls and the keyboard stay as they are, and moving off puts the board back. click to keep it, and the status bar's undo takes it back. a setting you chose by hand is never second-guessed: the next best fix takes its place.

the board answers the same question. point at a stack row and the keys that layer doesn't reach dim, a key where it's lit but lost wears a faint ring, and the keys where it fights another layer wear a ring in the strip's colour. point at a key and the row of the layer showing there lights up. the opacity rail is shaded for the selected layer (grey where it goes unseen, the accent where it reads, amber where it buries what's beneath), and each blend in the picker previews the stack under it, the one the fixes favour wearing the accent.

a layer can also duck what's beneath it, like a sidechain: under each key it lights, and a little around it, the layers below dim, down to a fifth, so key presses or an indicator read on top of a busy effect without painting a mask. there's no switch for it. stack sense offers "→ ducks" for a layer that's getting lost, a new layer starts ducking when that's what lets it read, and a ducking layer's row says "ducks", which you click to turn off.

layers lit by audio, the screen or a live readout are left out of the judging: the recording can't play what you'll actually see.

the inline `lighting-layer` action edits the selected UI stack through the same validator, persistence and existing streamer: toggle, enable/disable, push, pop, replace, move, change spectrum or pattern knobs, and set/clear a region mask. indexes are bottom-up (0 at the bottom); moving uses the destination index after removal. It clones and validates the full replacement before commit, preserves unrelated layer data, and a repeated push deliberately creates another layer. A headless daemon has no compositor stream, so it reports this action unavailable.

### audio

turn the volume up or down and mute any mic or output (headphones, speakers, a USB dongle, whatever) and switch your default output from one device to another, all from a binding. you pick the device by name, so it works on anything without hard-coding.

`mic-gain` remains a relative percentage-point nudge; `mic-gain-set` sets an absolute 0–100 percent value. Dial targets include output volume, mic volume, scroll under the pointer, and scroll anchored to the window and screen point captured at each hold. Scroll carries fractional wheel units, never emits during priming, never moves the cursor, and drops safely if the window identity or input desktop changes. Anchored delivery uses a bounded window message because `SendInput` alone cannot direct a wheel event to a stored point.

Session Undo holds at most 20 successful reversible changes. It captures exact audio endpoint ids and profile or selected-lighting state, checks the current value against the recorded applied value before restoring, and retains stale or failed entries. A profile Undo reapplies the previous named profile and is recorded only when the apply report has no skipped or gated fields; it is not a byte-for-byte snapshot of hardware. Automatic app-focus profile switches and the first profile activation from an empty cursor are not journaled. Keystrokes, launches, arbitrary scripts and other actions without a reliable inverse are not recorded. The journal survives profile switches and clears when the resident session ends.

there's nothing to reverse-engineer here: windows already lets you control every mic and speaker, and neuron just uses that (the same controls the volume mixer does). one nice side effect: your mic's mute *is* a trigger (`MicTap`), so toggling it can fire an action. and "output flip" swaps your default speakers exactly like you would in sound settings, skipping anything that's unplugged.

## what you bind

the trigger side, up close: everything you can make *fire* an action, from a plain remap to a drawn glyph to real python.

### the spine

**bindings** are the floor: a control event → an action, stored as plain rules you can hand-edit. the shipped defaults are intentionally empty. some razer controls (the BlackShark's knob, for one) are handled inside the hardware and never reach the host, so any universal default would be a lie. you bind what your hardware actually sends.

**hypershift layers.** razer ships hypershift as hold-only; neuron makes the layer first-class and gives it four *stances*:

| stance | behaviour |
|---|---|
| **hold** | active only while held |
| **latch** | a press toggles it on, another toggles it off |
| **smart** | holds immediately, then on release decides tap-vs-hold for you |
| **one-shot** | arms for exactly the next trigger, then drops |

releasing one input drops only *its* layer, so two held layers don't stomp each other. this is the fix razer never shipped.

**side-plate layers.** the naga's magnetic side plates swap the buttons under your thumb — twelve, six, two — so which binds even *exist* depends on which plate is on. neuron reads the plate off the report the mouse pushes when you seat it (there's no getter to poll; the report is the detection) and makes it a **latched layer**: binds tagged `plate:12-button` are live exactly while that plate is seated, swapping to the six displaces them instead of stacking, and pulling the plate off clears them. it's the same layer machinery as hypershift with one difference that matters — a held layer is an *act*, a seated plate is a *state*, so a hypershift bind still wins over a plate bind for the same button, and losing window focus drops your held layers but never your plate.

**app-aware switching** is a tiny read-only query of the foreground exe (no hooks): a rule like `valorant → game profile` fires on `valorant.exe` by substring. rules are read top to bottom and the first match wins; name a fallback profile and closing the game puts you back on it, which is the half synapse gets right and most remaps forget.

**the radial menu** is the simple end of spellweaving: hold, flick a direction, release. The most recent part of the stroke carries more weight, and adding samples along a straight segment leaves its vote unchanged.

### controllers and anything else with buttons

a gamepad, a tartarus, a $20 pad from anywhere: if it's a HID device, neuron reads what it is from the device's own report descriptor, not from a table of known devices. buttons are buttons; every value field is watched until it's clear what it is. an axis that settles mid-range is a stick axis and becomes two bindable directions, one that settles at an end is a trigger, a hat is four cardinals. whether it rests in the middle or at an end is measured from where the value actually sits still, so a stick held at the edge when it's plugged in doesn't get misread for good, and a slider parked partway presses nothing until it has been seen at rest.

on windows, pads GameInput knows (every xbox-protocol pad, and others it classes as a gamepad) come through it, the only path that hears them from the tray; everything else comes through raw input. devices whose descriptor doesn't match what they send (a switch pro in full mode fills its "button" bytes with a timer and motion data) are caught by the obvious tell, several buttons toggling many times a second, and ignored rather than firing phantom presses; a small layout file describes the real stream instead (the switch pro's comes from SDL's zlib-licensed driver). pads that arrive through GameInput or a layout share the standard pad's names, so a bind on the south button is the same bind on any of them; a raw input pad keeps its descriptor's own button numbers.

every device wears a badge wherever a bind names it: an emblem (a mouse, a pad, a keypad, a headset…) and a name. both come from the device first, its product string and the kind of collections it declares (a short list of product words covers kinds a descriptor can't show, like a headset), and either can be changed in place from the device chip under a captured trigger. rules, trigger wells and the cast trigger all follow the change, so "Pad south · couch pad" replaces a pid nobody remembers.

hold the cast trigger and push a stick: the stick aims the radial. a pad trigger uses finite sticks matching its canonical product id; identical physical pads still share that id, so the source is latched by device path once aiming engages and a disconnect cancels the cast. a mouse or keyboard trigger can use whichever stick you push. release fires the wedge the stick last pointed at firmly, so the spring back to centre never changes the choice, and a full push reaches a wedge's second tier.

on a pad with motors the wheel is a knob you can feel. each wedge boundary is a detent: a ridge that builds as the stick nears it and a click as it crosses, sharper the faster you sweep, landing on the trigger motor on the side you're pointing. a stick parked on a boundary hums faintly, so you know you're between two wedges without looking. pushing out through a fan's rim taps twice; firing strikes, then settles. it's synthesised per frame from the stick's angle, reach and speed, not played from canned clips. PAD FEEL, beside the wedge count, sets how strong it is (off to 150%), and "feel it" plays the whole phrase on the pad in your hands.

### spellweaving

hold a trigger, weave a stroke, release; it fires an action: **live, as a real keybind**. one engine across a continuum. at the simple end it's a **radial** flick (direction only, bucketed into N sectors); at the rich end a full **glyph** (any drawn shape).

while you weave, the real cursor is pinned (clipped to a 1px box, hidden) so drawing the shape doesn't drag windows or fire stray clicks.

glyphs are recognised by **eigenmotion**. a stroke is the complex sequence `z[n] = x + iy`; each segment is fit by a damped complex oscillator, `z[n] = K·z[n-1] − G·z[n-2]`, and **the eigenvalues of that recurrence are the stroke's identity**: its natural frequency and decay, not its pixels. magnitude is damping (an open arc vs a sustained loop), and the *signed* rotation is handedness, so clockwise ≠ counter-clockwise falls out for free. the fit is on velocity and arc-length-resampled, so it's invariant to where you drew it, how big, and how fast. do wizard shit.

the recognition core is its own crate, [`engram`](https://github.com/worflor/engram), a general trajectory codec. the same oscillator math also does lossy compression (a real cascaded encoder, plus a streaming mode) and will embed any byte stream, not just pen strokes. it's reused beyond gestures: it's the engine behind the rhythm familiar below, and the reason the twin knocks back *your* rhythm instead of a canned loop.

because a resolved weave is just another `Trigger`, it dispatches through the same engine as a hardware button, which is what lets it drive a whole family of **new-input instruments** off the same capture:

- **teleport**: tap-hold pops a live minimap of your real monitor layout with your open windows as blobs; drag a ghost and release to warp the cursor (and focus a window if you land on it). left-click *summons* a window to your hand; right-click *grabs* one and drops it on another monitor or virtual desktop. dwell on a window and a live DWM-thumbnail portal blooms without stealing focus.
- **tether**, the "warpstone": drop a spot, warp back to it later at the same relative pixel. a second mode is a **wormhole** between two fixed anchors: one press swaps you A⇄B.
- **whiteboard**, a virtual-screen, click-through annotation canvas: custom brushes, command-strokes (loop = lasso, `~` = tidy, slash = delete), lasso-select-and-edit (recolour, rebrush, resize), undo/redo, and a laser presentation mode.
- **glance**: cast a target and every matching window opens as a live thumbnail tile in a magnetic collage; a right-drag crops a tile, a double-click steps you through the portal.
- **window verbs**: summon / banish (with submodes: the hovered window, or any window behind others) / kill / pin.
- **dial**: the next hold becomes an analog slide where speed *is* sensitivity, mapped to output volume, mic volume, or vertical scroll (under the pointer or anchored to the held window point).

an action or try-button that primes teleport, dial or control onto "the next hold" waits 15 seconds for it. after that the trigger casts normally again, so a forgotten prime can't hijack a hold later.
- **knockback**: a rhythm familiar. you drum on the cast trigger while idle or in queue, and a spectral twin knocks your rhythm back with a small flourish for you to finish. there's no difficulty: you play, and the twin adapts to your rhythm.
- **control**: a quick wheel of system state. which network you're on (ethernet/wifi + SSID + whether you're actually online), your current output device, and a bluetooth toggle, all from instant win32 reads.

and since every one of these is just an `Action`, the palette is full of plainer ones you can hang off *any* trigger, weave or not: autofire/turbo, media keys, lock, sleep, **echo** ("do that again", replay the last action in the current context), **ghost-paste** (the clipboard typed as real keystrokes for game chats and RDP, one paste at a time and up to 4,096 UTF-16 units), **clipboard transform** (ordered text operations, including one stored Python macro), a portable **pocket** clipboard that carries every format and can persist to disk, and **curtain**, a panic privacy overlay across every monitor.

new input is the whole reason for building an engine instead of a settings panel.

### macros & beacons

a macro is just an `Action` that happens to be a sequence of steps, or a whole python script.

python is the fun tier. write a file with `def macro(ctx):` and neuron starts bundled CPython on the first macro, a manual arm, or when the Workshop needs it, then keeps the *Macro Host* warm for subsequent macros. normal tray startup does not load Python. plain key→key remaps still never touch Python at all.

new macros start **BOUND**. they get ordinary Python computation plus the public `neuron` capability surface, while machine effects and persistent macro state cross the Rust host boundary. BOUND deliberately withholds ambient filesystem/process/network/native-FFI access from the supported language surface, and Rust independently re-checks the arm/mock gate before effectful broker requests land. this is policy containment for ordinary and agent-authored macros, not a claim that CPython safely contains hostile code. the BOUND process also walls itself off at runtime.

need the whole language with the whole machine? add exactly one source line:

```python
# neuron: raw
```

that macro runs **RAW** in a separate warm interpreter with normal `ctypes`, `subprocess`, sockets and filesystem access — the old full-power contract, still there on purpose. existing pre-BOUND macros are stamped RAW once on upgrade so nothing silently loses authority. the Workshop's RAW toggle literally adds/removes that line; source is the setting.

BOUND and RAW do not share an interpreter. a RAW crash cannot poison BOUND, and composition is authority-monotonic: BOUND → RAW is refused; RAW → BOUND is allowed but the callee stays inside BOUND. each domain has its own crash breaker and recovery. a broken RAW pointer can still kill only the RAW worker, not the app controlling your hardware.

every macro gets a snapshot of **where you were when you fired it**: foreground app, window title, working dir, clipboard, the window you came from. it's frozen at trigger time, so the whole run reasons about one consistent moment. each macro also runs on its own bounded serial queue; different macros can run concurrently. synchronous same-domain `invoke(wait=True)` is intentionally subroutine semantics and can overlap a separately-fired target, while async invoke enters the target's queue.

a macro can drive neuron itself, too. through the broker it can set DPI, flip a profile, nudge brightness, mute the mic, read the battery, check which profile is live, use a **key-value store** that survives restarts, and **call another macro**. BOUND's store is host-owned but file-compatible with RAW, so changing modes does not fork its memory.

don't want to write python? the GUI has a **block builder**: drag typed nodes (type, click, open, ask, notify, plus `if` / `repeat` / `for-each`) and it edits the same Python source document. module-level imports, options, helpers, comments around the entry, and the BOUND/RAW directive survive structural edits; statements the visual model does not understand remain raw Python nodes.

the Workshop runs editor source once in its own Python process. after 30 seconds it reports a timeout and closes that process, including any open beacon from that test.

**beacons: a macro can stop and ask you something.** `neuron.ask("deploy it?")` pauses just that one macro and floats a quiet line at the top of your monitor: no focus steal, no dialog box. hold your cast trigger and an answer wheel appears under the cursor: flick west for yes, east for no, up or down to pass (the macro takes its default). bailing costs nothing. answering doesn't synthesise any input, so `ask` and `notify` work even in SAFE mode. a macro can talk to you while every keystroke is disarmed. and on the CLI the same question just shows up in your terminal (`[beacon] asks: deploy it?  [y/n]`), so it works headless too.

every helper, with an example of each, is in [the macro API reference](reference/MACROS.md).

## won't surprise you

neuron can send input, change hardware settings and run Python. these are the rules it follows.

### the arm gate

the input gate starts disarmed. a normal GUI or daemon launch arms it once live dispatch starts, so your binds work after sign-in. `--safe` leaves input disarmed and pauses device writes. the GUI can pause writes separately, too. disarming is immediate; manually re-arming asks first. tests can't arm real input.

Neuron-managed actions and BOUND macro helpers check this gate. RAW Python is unrestricted and can bypass it, so treat RAW macros like any other program you'd run. [the full security model](../SECURITY.md) spells out the difference.

### writes that verify themselves

receiving a command isn't the same as knowing the hardware kept the setting. neuron separates the two:

1. **backup if you want a baseline.** `neuron backup` and `neuron verify` let you compare device state before and after changing it.
2. **use the right device mode.** some hardware needs driver-mode custody; other functions, including firmware-backed Naga binds, work in normal mode. Neuron keeps those distinct instead of forcing every device into one state.
3. **prefer volatile changes.** settings use `NOSTORE` when the command supports it. `--persist` is deliberate; scroll stage selection stores onboard by default (`--volatile` opts out).
4. **verify settings with getters.** DPI, polling and other supported settings read back the result. a mismatch fails loudly instead of becoming a fake success.
5. **check streaming replies.** live lighting frames validate the device's protocol response. that's not the same as reading back every LED, and it isn't described as such.

lower-confidence write commands stay gated unless the ledger records an explicit exception and why. [the device-write ledger](../README.md#honesty-proven-gated-absent) says which ones.

on Windows, the Basilisk V3 X HyperSpeed resumes its binds after idle. with input armed and writes enabled, neuron checks driver mode on the waking mouse and restores it if the mouse returned to normal mode.

### confirmations

committed changes can show a small on-screen card: DPI, polling, profile, lighting, battery and more. move them, group them or turn them off. optional sounds and battery thresholds are yours to configure. it's the useful part of Synapse's OSD without being stuck with it.

## life after synapse

getting your settings off synapse, getting synapse off your machine, and teaching neuron hardware it's never seen.

### import a profile

synapse's export files (`.synapse3` / `.ChromaEffects`) are just zips of plaintext XML with a funny extension. no crypto. (its *cloud* cache is properly AES-encrypted, and we leave that alone, but the in-app Export is wide open.)

```
neuron import your-profile.synapse3 --apply
```

neuron unzips it and reads each capability by its **feature-GUID** rather than its name, which happens to be stable across devices and synapse versions, so it doesn't care which synapse made the file, and anything it doesn't recognise gets logged and skipped instead of blowing up. it also throws out the **noise**: a synapse keymap exports ~100 keys, most of them still bound to their own default, so neuron diffs against the standard key table and keeps only the ones you actually changed. a handful of real rules instead of a hundred. DPI, stages, polling, brightness, idle-off, gaming-mode, your binds (base *and* hypershift, kept apart), lighting: it all comes over. animated lighting becomes live compositor layers, static frames are captured per-key. run it without `--apply` and it just shows you what it *would* import and what it dropped.

what you get is a clean neuron profile (plain TOML in `profiles/`) where every field is optional, so applying it only touches what it sets, and a write that doesn't take just shows up as `skipped` rather than a faked success.

### purge synapse

importing is half of it. the other half is getting synapse *off the machine*:

```
neuron-app --scan-synapse      # dry run: list every razer service + process it would touch
neuron-app --purge-synapse     # demote the services, stop the respawn engine, end the tree
```

it works out which services are razer's by asking windows who installed them (not a hardcoded list), sets them to manual so they stop resurrecting, then walks the process tree and ends the whole razer branch, asking for admin once to do it. there's a button for it on the system page. synapse and neuron can't really share a device anyway, so this is just the clean break. (and if you'd rather pull your settings out of a live install first, `neuron import` does that.)

### discover new devices

```
neuron adopt
```

point it at a `razer_report` candidate and it probes the command space (finding the right pipe by vendor id and a 91-byte feature report, wherever it lives) then sorts each reply by its *shape*: an enum, a level, an x/y pair, a table, a string. line two devices up and the pattern falls out: a command they both answer is shared protocol, one only a single device answers is that device's own trick. this gives unfamiliar devices a starting definition; each device family still needs its own checks before we call its controls verified.

an unfamiliar device is probed, synthesized, and written to the run root's `devices/auto/razer-<pid>.toml` as a starting def. `neuron adopt` runs the pass by hand; `adopt --dry-run` prints the TOML instead of writing it. (`neuron discover` is the older, hidden debug form of the same probe.) Logitech HID++ devices, plugged in or behind a receiver, QMK keyboards with VIA enabled, and any device with a HID LampArray (the standard behind Windows Dynamic Lighting) are adopted the same way; [the status page](STATUS.md#feature-status) says what each one reads. they get lighting too, as deep as their protocol goes: a Logitech keyboard per key, a Logitech mouse or headset per zone, a Vial board per LED, any other QMK board one colour at a time, and a LampArray device per lamp. a LampArray describes itself: how many lamps, where each sits, which key it lights, how many levels each colour has. so its keyboard lamps land on their keys and anything else's run left to right. while Windows Dynamic Lighting is on, Windows drives those devices and neuron leaves them be; a device neuron already speaks to in its own protocol (a Razer or Logitech board that also has a LampArray) stays on that protocol while its lighting works there. if its own lighting never answered, or never landed, the same row lights through the LampArray and says so. every effect and layer plays on them the same way it does on a Razer board, on a frame shaped like the device: its keys on the keyboard grid, its zones in a row, a Vial board's matrix. nothing is saved to the device, and when neuron lets go it hands the lighting back. a board taking one colour is drawn as one slab, and while neuron colours it the brightness slider dims what neuron paints.

keyboards get extra care, because razer's boards differ in ways a quick probe misses. some only answer their lighting at one transaction id, some keep their lighting on a different usb interface from the one that answers first, and the matrix size is something no getter reveals. so neuron asks each of a keyboard's control collections, at each transaction id, until its lighting answers, and fills in what it can't ask from a keyboard atlas: what openrazer, openrgb and signalrgb each send that exact board, where two projects that copied each other count as one voice. the generated file says which values came from where. a board can answer a question and still ignore a write, so the first time a learned keyboard is used neuron nudges its brightness one step at each of those places, reads it back, puts it back, and keeps the place where the write landed, then shows a test frame at each transaction id until the board reports it. a lamp beside "learned" shows what that found: solid when the lighting checked out, a square when no write landed, a ring when a fix waits on a file you edited.

the file is the memo, not the input — it records what the device answered, and is ordinary editable config from then on. curated defs in `crates/neuron-core/devices/` shadow an auto one, and exist for the few things no getter reveals: a wire-captured command, a side-plate map, a transaction-id era the heuristic guessed wrong.

a device running on an auto def says so on its row: **learned · check**. every row has the check (a curated device shows it on hover or when selected). it asks that device the read-only questions `neuron compat lighting` asks and opens a drawer under the row: a lamp per transaction id on each control collection (lit answered, square refused, half unclear, dark silent), a line for what the lamps can't show, and **copy**, **report** and **again**. report opens the device report with the device, system, version and this check filled in, so the person only adds what worked. reports like that are how an auto def gets curated.

devices arrive without a scan: neuron rescans when windows says a HID device came or went. one it couldn't learn gets a row saying why (not answering yet, answers everything the same, its learned file doesn't load, another app holds it). a board refusing most of its live lighting says **lights not landing · check** on its row until that stops.

## the app

there's a GUI. dark, set in Common Sans (SemiBold, Bold where it leans, every figure one width), no decoration. Consolas, the monospace it started in, is one switch away in SYSTEM. the green accent means something is live.

it lives in the tray. the window is built once at startup and just hidden when you close it, so the live `trigger → action` loop always has something to talk to, and it's still one process, no separate daemon. the tray menu handles most of the day-to-day, and reads as neuron's state: its first line says whether neuron is live, paused or in safe mode, and each row names what it's set to now (profile, lighting, brightness, dpi), with the exact values one hover away. the rows keep the same order whatever's plugged in, so you learn where things are; a row with nothing to act on stays put, greyed, saying why. the global hotkeys sit beside the rows they trigger (ctrl+alt+n open, ctrl+alt+h hypershift, ctrl+alt+p pause device writes), so the menu teaches them. report a bug, settings and quit close it out. the tray, the window and the executable all wear the same mark: a lowercase `n.`, the stroke as the trigger and the full stop as the action it lands on. if it crashes it relaunches itself and writes a plain, readable crash log so you can see what actually happened. **report a bug** on the system page bundles that log, a flight-recorder snapshot, your version, os build and connected devices into a folder and a zip, with your home folder, user name and pc name scrubbed out. then it opens a pre-filled issue for you to drag the zip into, or, under **for your agent**, copies a prompt that points a coding agent at the folder and neuron's investigation skill. nothing gets sent by itself.

four sections, because that's what a user actually needs:

- **device**: dpi (with the stage table on the slider), polling, brightness, sniper, battery, and a clearly-marked *gated* shelf for the writes that aren't hardware-confirmed yet. the device list scrolls by the wheel once the rows outgrow the page, and a row keeps its values whole at the narrowest width. every row has a [check](#discover-new-devices).
- **lighting**: a render of *your* board, generated from what the registry actually knows (rows × cols + device kind). you paint per-key directly on it, and effects run on it with the same frame math the hardware gets. the catalog below it is split by what actually feeds each look: pure light shows, the ones that react to your typing, and the ones reading a live feed (audio, screen, battery, stream state). every tile plays its own looping preview, says in plain words what it does, and the fed ones carry a chip naming the feed they read. knobs are generated from the effect's own registry entry; an option knob draws a small live preview of each choice. a stack strip handles layering, and a tile can drop its effect in as a new layer above or below the one you're on; [stack sense](#lighting) keeps the layers readable. a mouse with a few LEDs falls back to zones, and says so.
- **input**: direct binds and spellweaving, sharing one action palette. longer direct lists have search and eight-row pages; edits expand on the same row, with base and hypershift kept apart. a lamp lights on each rule when its trigger fires, so you can check a bind just by pressing it. a macro's card binds it in one click when nothing fires it yet, or narrows the list to the rules that do. pockets sit in a row you can open: click one to see what it holds, as it changes, and copy its text out. a clipboard transform previews each step on a sample pasted from your clipboard.
- **system**: one page of titled groups, each a column of rows with the words on the left and the control on the right, and an index across the top that jumps to any of them: startup & safety (the two gates, launch, restart after a crash), updates, appearance (the typeface, each choice set in itself, the interface accent, the weave colour and its live materials), notifications, connections, beacons, files & synapse (the config folder, import and the purge), and health: worker heartbeats as a row of lamps, the crash record, report a bug, and the diagnostics bench, nine real probes (enumerate HID, load the registry, round-trip a device, build a lighting frame, resolve the effect engine, assemble the spine, check the macro runtime, load the gesture vault, resolve a mic endpoint) shown as one line each, pass, fail or skip, with what a failing one said. read-only and always safe to run.

status reads from the colour of its text. pills, warning chips and the status bar carry the state in the ink and draw no dot; a lamp appears only where something is live or listening: a rule's fire lamp, a connection, a worker heartbeat, a macro's beacon. the four signals are live (solid dot), listening (aperture), provisional (half dot) and consequence (square), each shaped so it reads without colour. the `neuron` wordmark drifts through the accent colours while the pointer is over it.

book buttons open a guide: a tooltip that a drag on its title bar turns into a window. each tab opens at the top, a drag across a code cell selects it, the wheel scrolls the guide from anywhere over it, and a code line wider than the cell scrolls sideways under a fade. the tab dock floats over a fade so the last lines scroll clear of it.

the footer is a row of things you can click: an undo for the last profile, lighting or audio change, what fired last (click it for the rule that did it), and the app in front (click it to start an app rule for it).

profiles open as a sheet from the header wherever you are, saving and restoring the other sections as one bundle (read back from the live device, not from the sliders). a profile is one object: its settings, its lighting stack, and its binds, which are live only while it's the active profile. a bind you add while a profile is active is that profile's; the add panel can put it on every profile instead, and those binds wear ALL in the list. rename it and its binds and auto-switch rules follow; delete it and they go with it. the profile you're on survives a restart.

the SYSTEM page ends in neuron's nameplate and one small **star on GitHub** key, beside "a star helps people find neuron". the app doesn't ask for stars anywhere else.

### updates

neuron updates itself, quietly. a few seconds after launch, then every 12 hours or so, it asks GitHub for the latest release (a conditional request, so asking when nothing changed costs next to nothing). when a newer one exists a small pill shows up in the header: `v0.1.8 │ download │ & install`. no popup, no "are you sure". click the version and the release's notes drop open under it, so you can read what changed before you take it: its tagline, its pictures one at a time (an animated one plays), every line of the notes (an entry's parts indented under it, Luma-T in its ink and an effect's name in its own palette), and the next step at the foot, the same one the pill offers. `download` fetches it in the background with a thin progress line along the pill; `& install` does the whole thing in one click: download, shut neuron down the normal way (devices handed back to their firmware), install, and start the new version. if anything fails, the old version keeps running and the pill says what went wrong in a couple of words. `not now` hides that version for a few days; a newer one shows up anyway. one confirmation card, once per version, and that's it. the tray carries it too: a line under the status that says `Install v0.1.8 and restart`, or how far the download has got. opening the window checks again if the last check is over an hour old.

after an update the new version's notes open by themselves, once, the first time you see the window. untouched, a click anywhere else puts them away; use anything in them (scroll, a picture, a control) and they stay until you close them with the × or Escape. the pill stays until you say got it, so nothing is lost by a stray click. a note can carry its own live control (the typeface note has the switch right in it) and a **show me**, which folds the notes away, takes you to the thing, scrolled into view, and rings it once. a small card under the header says which note you're on, steps to the next one that has somewhere to show, and closes with the × or Escape. show me only points; it never changes a setting.

the same updater answers the terminal. `neuron update status` says what you're on, what's out and what the updater is doing; `check` looks now; `install` has the app download, verify, install and restart. that's the path an agent takes too, through the same signature checks. and `neuron update preview <state>` puts the pill in any state it can be in, with this build's own notes, so you can see the whole flow (download, install, the updated card, a rollback) without a release.

trust is a signature, not a website. every release carries a small manifest signed with a key only the release pipeline has, and neuron checks it before it believes anything: the version, the notes, and the size and SHA-256 of each file it downloads. no matching signature, no install. it never installs something older than what you have.

and it won't brick you. before installing, neuron keeps a copy of its own program files (never your config). the new version has to run for a minute with its window, tray and dispatch up before it counts as healthy. if it crashes or gets killed twice before that, the next start puts the previous version back, keeps the crash log, says "0.1.8 didn't start, so you're back on 0.1.7" with a way to report it, and skips that version until a newer one exists.

it stays off where it doesn't belong: source builds (use git), Steam copies (Steam updates those), and anywhere `NEURON_NO_UPDATE` is set. SYSTEM has the switch for automatic checks, a `check now`, and the running version's own notes, which open in place.
