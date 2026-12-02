# 0.2.0 teaser: "beyond Razer."

A 4.5-second, 1920×1080, 30 fps loop for the 0.2.0 release, with a 960×540 WebP of the same cut
for the in-app patch notes. The board cuts between four presets on the beat while the type rises
out of its baseline: "neuron", then "0.2.0" sliding in until its 0 takes the name's last n as one
shared stroke (white running into mint), so the lockup reads "neuron 2.0"; then "beyond Razer.",
"try it with" and three brands, "fewer bugs. go play." Before the
seam every line sinks back, and the last frame runs into the first: the camera's drift closes on
itself, the score is a seamless loop, and two things never leave, the `n.` and a ribbon along the
foot running the share code of the look on screen. On each cut the ribbon flips, left to right,
from the last look's code to the next one's: a look is a code you can pass on.

## What is real and what is staged

- **Every LED colour is Neuron's own output.** `make_frames.py` runs `../pattern-export`, which links
  neuron-core and renders `aurora`, `fire`, `colorwheel` and `tidepool` through `pattern::Compositor`.
  Each preset is rendered on its own and warmed for 3 s first; the teaser cuts between them every
  two beats (`timeline.CUTS`). The cuts are edits. Inside a cut, every frame is the engine's,
  unchanged, at the clip's own clock.
- **No key is pressed.** Key reads are scripted all up (`capture::script_key_reads`).
- **The keyboard is a stylised model**, the generic 6×22 fixture from the ignored `.local/showcase`
  harness, built from Neuron's core key map. It is not a scan of a real board.
- **The brands are type.** They do not show a Logitech device, a Keychron or a QMK board. Each word
  is set in neuron's provisional amber with "early" under it (learned from the wire, not yet run on
  a real device; docs/STATUS.md, device adoption). Keychron stands for its QMK boards with VIA, the
  family neuron reads them through.
- **The ribbon's codes are real.** `gen_codes.py` makes each preset a saved effect in a scratch run
  root and runs `neuron share effect`; the ribbon shows those exact strings. Each decodes to the
  look on screen.
- **Staging lives in the scene and the compose step:** the camera's closed drift and the small push
  on each cut, the focus, the fixture's floor and lights, a soft glow, and a dark falloff behind
  the type. `--led-power` sets
  the fixture's optical output and never changes an RGB value.
- **The score** is a chip sting composed in Harmonia (`gen_music.py`) on the picture's 120 BPM grid.
  Each hit has a cause on screen: a kick per preset cut, a chime as the version locks on, a rising plink
  per brand. The tag resolves A minor to C major, which falls back as the loop comes round. It is
  written three times and the middle pass kept, with its first 30 ms blended from what follows its
  end, so the loop point steps 0.007 (the music's own steps run to 0.05 at the 99th percentile). It
  was measured, never listened to: per-beat RMS runs about -22 to -17 dB; peak -1.5 dBFS.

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
