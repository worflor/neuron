# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""LED frames for the 0.2.0 teaser, from Neuron's own engine via artifacts/promo/pattern-export.

Each preset is rendered on its own, warmed for 3 s so it has settled as it would on a board that
has been running, then the teaser cuts between them on the beat (timeline.CUTS). The cut is an edit;
every frame inside a cut is the engine's output unchanged. No keys are pressed.
"""
import hashlib
import json
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import timeline as tl  # noqa: E402

ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
EXPORTER = "D:/build-cache/promo/target/release/promo-pattern-export.exe"
WARMUP = 3
ROWS, COLS = 6, 22
CELLS = ROWS * COLS


def render(preset, frames):
    """`frames` engine frames of `preset` after the warm-up, as lists of [r, g, b]."""
    total = WARMUP * tl.FPS + frames
    work = os.path.join(tl.OUT, "engine", preset)
    os.makedirs(work, exist_ok=True)
    script = {"fps": tl.FPS, "frames": total, "grids": [{"name": "kb", "rows": ROWS, "cols": COLS}],
              "segments": [{"frame": 0, "preset": preset}], "keys": []}
    path = os.path.join(work, "pattern-script.json")
    json.dump(script, open(path, "w"), indent=1)
    exe = EXPORTER if os.path.exists(EXPORTER) else EXPORTER.replace("promo-pattern-export", "pattern-export")
    subprocess.run([exe, path, work], check=True)
    raw = open(os.path.join(work, "kb.bin"), "rb").read()
    assert len(raw) == total * CELLS * 3, (preset, len(raw), total)
    out = []
    for i in range(WARMUP * tl.FPS, total):
        base = i * CELLS * 3
        out.append([list(raw[base + c * 3: base + c * 3 + 3]) for c in range(CELLS)])
    return out, hashlib.sha256(raw).hexdigest()


def main():
    os.makedirs(tl.OUT, exist_ok=True)
    bounds = [tl.frame(t) for t, _ in tl.CUTS] + [tl.FRAMES]
    frames, hashes = [], {}
    for (start, preset), lo, hi in zip(tl.CUTS, bounds, bounds[1:]):
        # the cut shows the preset from where the clip's clock stands, not from its own first frame
        run, digest = render(preset, hi)
        hashes[preset] = digest
        for i in range(lo, hi):
            frames.append({"t": i / tl.FPS, "preset": preset, "rgb": run[i]})
    key_map = json.load(open(os.path.join(ROOT, ".local/showcase/frames/wildlife-live-v0.1.4-32-40s.json")))["key_map"]
    doc = {
        "schema": "neuron.showcase.frames.v1", "source_preset": "+".join(p for _, p in tl.CUTS),
        "rows": ROWS, "cols": COLS, "fps": tl.FPS, "duration_seconds": tl.DURATION,
        "key_map_source": "neuron::lighting::razer_key_cell", "key_map": key_map,
        "source": "neuron-core pattern::Compositor via artifacts/promo/pattern-export (offline, no device)",
        "live_input": "none: no keys pressed (capture::script_key_reads, all up)",
        "cuts": [{"t": t, "preset": p} for t, p in tl.CUTS], "engine_sha256": hashes,
        "playback_speed": 1, "frames": frames,
    }
    dst = os.path.join(tl.OUT, "teaser-frames.json")
    json.dump(doc, open(dst, "w"))
    means = {p: round(sum(sum(px) for f in frames if f["preset"] == p for px in f["rgb"]) /
                      max(1, sum(1 for f in frames if f["preset"] == p)) / CELLS / 3, 1) for _, p in tl.CUTS}
    print("frames", len(frames), "->", dst, "mean level per cut", means)


if __name__ == "__main__":
    main()
