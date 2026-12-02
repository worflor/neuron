# 0.2.0 teaser: "beyond Razer."

A room after closing. The version is a sign: "2.0" burns, and the "0." in front of it is a dead tube,
so the lockup reads "neuron 2.0" until the tube tries to strike (`timeline.FLICKER`), the room's
supply sagging each time it does. Everything uneasy here is generic: dead neon, mains hum, grain.

A 12-second, 1920×1080, 30 fps loop for the 0.2.0 release on an 80 BPM grid, with a 960×540 WebP
of the same cut for the in-app patch notes. The WebP keeps every other frame (15 fps): it stores each
frame whole, so 12 s at 30 fps would not fit the notes' 4 MiB, and every strike of the tube starts on
a frame it keeps. The type is signage in the room: "neuron 2.0",
"beyond Razer.", "try it early with" over three brands, and "sharing, compatibility, bug fixes." are on screen in
every frame, so nothing pops in or out and every line can be read in any frame. What moves is the
light. The board shows four presets, 3 s each, and only changes look inside a brownout
(`timeline.BROWNOUT`): the tube catches, the room drops nearly to black for three frames, and the
light comes back on the next look. The loop's seam sits in one too, and the camera's slow drift
closes on itself. A ribbon along the foot runs the share code of the look on screen and flips,
left to right, to the next look's code on each cut: a look is a code you can pass on.

## What is real and what is staged

- **Every LED colour is Neuron's own output.** `make_frames.py` runs `../pattern-export`, which links
  neuron-core and renders `starlight`, `fire`, `cascade` and `tidepool` through `pattern::Compositor`.
  Each preset is rendered on its own and warmed for 3 s first; the teaser cuts between them every
  four beats, 3 s each (`timeline.CUTS`). The cuts are edits. Inside a cut, every frame is the engine's,
  unchanged, at the clip's own clock.
- **No key is pressed.** Key reads are scripted all up (`capture::script_key_reads`).
- **The keyboard is a stylised model**, the generic 6×22 fixture from the ignored `.local/showcase`
  harness, built from Neuron's core key map. It is not a scan of a real board.
- **The brands are type.** They do not show a Logitech device, a Keychron or a QMK board. The words
  are set in neuron's provisional amber under "try it early with" (learned from the wire, not yet
  run on a real device; docs/STATUS.md, device adoption). Keychron stands for its QMK boards with VIA, the
  family neuron reads them through.
- **The ribbon's codes are real.** `gen_codes.py` makes each preset a saved effect in a scratch run
  root and runs `neuron share effect`; the ribbon shows those exact strings. Each decodes to the
  look on screen.
- **Staging lives in the scene and the compose step:** the camera's closed drift, the focus, the fixture's floor and lights, a dark falloff behind the type, and the
  grade (`compose.grade` and `finish`): halation round bright keys, a 12% desaturation, a green-grey
  lift in the shadows, a vignette, grain, faint scan rows, and the supply's sag (up to 24% darker
  while the tube strikes). The grade applies to the whole frame, the LEDs included; the engine's
  frames themselves are unchanged. `--led-power` sets
  the fixture's optical output and never changes an RGB value.
- **The score** is composed in Harmonia (`gen_music.py`) on the picture's 80 BPM grid: one slow
  chord per look (Am add9, Fmaj7, Dm9, Esus4, the E leaning back into the A minor at the seam), soft
  pads with a faint octave above, and a music box left running that follows the chords. The one hit
  is a soft thud in each brownout. It is then wired into the sign's supply: a hum on A (110 Hz, a
  whole number of cycles per loop) throughout, and on each strike a soft buzz, a starter tick, and
  the music dipping with the room, deepest in a brownout. It is written three times and the middle
  pass kept, with its first 30 ms blended from what follows its end, so the loop point steps 0.006
  (the music's own steps run to 0.045 at the 99th percentile). It was measured, never listened to:
  per-beat RMS runs about -16.1 to -11.8 dB; peak -1.5 dBFS.

## Build

Requirements: the `.local/showcase` harness with its local bpy 4.5 wheel, Python 3.11 with Pillow
and numpy, Rust, the Harmonia repo, ffmpeg, and Bahnschrift and Cascadia Mono (Windows fonts).
Output goes to `D:\build-cache\promo\release-v0.2.0` (`PROMO_OUT`).

```powershell
$env:CARGO_TARGET_DIR = "D:\build-cache\promo\target"
cargo build --release --manifest-path ..\pattern-export\Cargo.toml
python make_frames.py                      # teaser-frames.json, through the real engine
python gen_codes.py path\to\neuron.exe     # codes.json, by the real `neuron share`
& C:\Users\Micha\Documents\Projects\Harmonia\.venv\Scripts\python.exe gen_music.py   # music.wav
$py = "C:\Users\Micha\AppData\Local\Programs\Python\Python311\python.exe"
& $py ..\..\..\.local\showcase\tools\run_bpy.py --script teaser.py `
    --frames D:\build-cache\promo\release-v0.2.0\teaser-frames.json `
    --output D:\build-cache\promo\release-v0.2.0\render --samples 32 --resume
python compose.py                          # type, then the MP4 (with sound) and the WebP
```

`teaser.py` takes `--only 0,30,75`, `--scale` and `--samples` for test frames. The engine frames
depend on neuron-core at build time: rebuild the exporter after core changes before trusting old
output.
