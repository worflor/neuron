# Reddit collage

Five 1600×2000 (4:5) stills for a casual Reddit post: neuron overall, the hardware it already
has notes on, sharing a look by link, the device check with its report, and how it got here. They are laid out like a
collage on a dark desk, set in Common Sans, and read as a thread: each opens with its step (`1/5`
to `5/5`) and labels its pieces in pen, so someone who has never heard of neuron can follow it.

## What is real and what is staged

- **App pieces are the real UI**, rendered by the README harness
  (`crates/neuron-app/src/readme_shots.rs`) at 2x in Common Sans. The state is demo data on phantom
  devices: the share names and notes ("neon diner" from Mira, "last train" from Jun), the check's lamps
  and the device readouts. The BlackWidow V4 X row uses its real atlas PID (0293).
- **The radial** is a frame from the real overlay renderer (`readme_shots::overlay_radial`).
- **Keyboard LEDs are Neuron's own output**: `make_frames.py` renders Tidepool, and Tidepool
  wearing Jun's "last train" palette, through `artifacts/promo/pattern-export`, with no keys pressed.
  The split board in image 3 is one render: keys left of centre take the first frame, keys right of
  it the second. The keyboard is the generic fixture from `.local/showcase`, not a scan.
- **The 258 names** are every entry in `protocol/razer-keyboards.toml` and `razer-mice.toml`,
  lowercased. The two marked "mine" are the owner's devices.
- **The link** was made by `neuron share palette tidepool --link` in a scratch run root. It is a
  real link, but for the Tidepool palette, not "last train".
- **Getting here** (image 5) is every release heading in `CHANGELOG.md`, with one or two of its
  entries in short; the first stop is the first day of commits, its line that day's commit subject,
  and the last is the `unreleased` section. Its three prints are the README's own `docs/media`.
- **Monika** at the first commit is her `Mon1.png` sprite from the DDLC Fandom wiki, cropped to head
  and shoulders and saved as `PROMO_OUT\monica.png`. It is Team Salvato's art, so it is not in the repo;
  without the file the image renders with the pen note only.
- **Staging:** the desk, tape, paper notes, the pen asides, the hand-drawn ring and arrows, the
  photo borders, and the Cheems print, which is the README backdrop.

## Build

Output goes to `D:\build-cache\promo\reddit` (`PROMO_OUT`).

```powershell
$env:CARGO_TARGET_DIR = "D:\build-cache\promo\target"
cargo build --release --manifest-path ..\pattern-export\Cargo.toml
python make_frames.py
$py = "C:\Users\Micha\AppData\Local\Programs\Python\Python311\python.exe"
$r = 'D:\build-cache\promo\reddit'
& $py ..\..\..\.local\showcase\tools\run_bpy.py --script keyboard_still.py `
    --frames $r\tidepool-frame.json --output $r\kb-tidepool.png --samples 128 --width 2800 --fstop 5.6
& $py ..\..\..\.local\showcase\tools\run_bpy.py --script keyboard_still.py --view front --lens 36 `
    --frames $r\tidepool-frame.json --right-frames $r\last-train-frame.json --output $r\kb-split.png --samples 128 --width 2800 --fstop 5.6
# app frames: build the neuron-app tests, then
.\shots.ps1 -Exe <D:\...\deps\neuron_app-*.exe>
# the radial: readme_shots::overlay_radial with NEURON_SHOT_OUT=D:\build-cache\promo\reddit\overlay\overlay_radial
python compose.py
foreach ($i in 1..5) { ffmpeg -y -i out\neuron-reddit-$i.png -q:v 2 -pix_fmt yuvj444p out\neuron-reddit-$i.jpg }
```
