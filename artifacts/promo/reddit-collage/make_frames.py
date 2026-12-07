# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""LED stills for the Reddit collage, from Neuron's own engine via artifacts/promo/pattern-export.

One frame file per entry in LOOKS, each a single moment some seconds into its preset so it has
settled. No keys are pressed. "last-train" is Tidepool wearing the palette the share scene in
readme_shots.rs sends (Jun's "last train"), applied as a palette is: the layer's spectrum swapped.
Output: <PROMO_OUT>/<look>-frame.json, a neuron.showcase.frames.v1 file for keyboard_still.py.
"""
import hashlib
import json
import os
import subprocess

ROOT = "C:/Users/Micha/Documents/Projects/neuron"
OUT = os.environ.get("PROMO_OUT", "D:/build-cache/promo/reddit")
EXPORTER = "D:/build-cache/promo/target/release/promo-pattern-export.exe"
FPS = 30
LAST_TRAIN = [[20, 24, 90], [120, 40, 160], [250, 120, 60]]
LOOKS = {"tidepool": ("tidepool", 6.0, None), "last-train": ("tidepool", 6.0, LAST_TRAIN)}

key_map = json.load(open(f"{ROOT}/.local/showcase/frames/wildlife-live-v0.1.4-32-40s.json"))["key_map"]
os.makedirs(OUT, exist_ok=True)
cells = 6 * 22
for look, (preset, at, spectrum) in LOOKS.items():
    total = int(at * FPS) + 1
    script = {"fps": FPS, "frames": total, "grids": [{"name": "kb", "rows": 6, "cols": 22}],
              "segments": [{"frame": 0, "preset": preset} | ({"spectrum": spectrum} if spectrum else {})], "keys": []}
    work = os.path.join(OUT, "engine", look)
    os.makedirs(work, exist_ok=True)
    script_path = os.path.join(work, "pattern-script.json")
    json.dump(script, open(script_path, "w"), indent=1)
    subprocess.run([EXPORTER, script_path, work], check=True)
    raw = open(os.path.join(work, "kb.bin"), "rb").read()
    assert len(raw) == total * cells * 3, (preset, len(raw))
    base = (total - 1) * cells * 3
    rgb = [list(raw[base + c * 3: base + c * 3 + 3]) for c in range(cells)]
    doc = {
        "schema": "neuron.showcase.frames.v1", "source_preset": preset, "spectrum": spectrum, "rows": 6, "cols": 22, "fps": FPS,
        "duration_seconds": 1.0 / FPS, "key_map_source": "neuron::lighting::razer_key_cell", "key_map": key_map,
        "source": "neuron-core pattern::Compositor via artifacts/promo/pattern-export (offline, no device)",
        "live_input": "none: no keys pressed", "playback_speed": 1,
        "engine_sha256": hashlib.sha256(raw).hexdigest(),
        "frames": [{"t": 0.0, "rgb": rgb}],
    }
    dst = os.path.join(OUT, f"{look}-frame.json")
    json.dump(doc, open(dst, "w"))
    lit = sum(1 for c in rgb if max(c) > 20)
    print(look, "at", at, "s:", lit, "of", cells, "cells lit ->", dst)
