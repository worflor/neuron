# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""The share code of each look the teaser shows, made by the real `neuron share` in a scratch run root.

    python gen_codes.py [path\\to\\neuron.exe]

For every preset in timeline.CUTS: a profile with that preset as its one layer, saved as an effect,
then `neuron share effect`. Writes codes.json beside the frames; compose.py runs these exact strings
along the foot of the frame. Nothing touches the real run root or a device.
"""
import json
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import timeline as tl  # noqa: E402

ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
EXE = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target", "debug", "neuron.exe")


def neuron(run_dir, *args):
    env = dict(os.environ, NEURON_RUN_DIR=run_dir)
    out = subprocess.run([EXE, "--no-live", "--json", *args], env=env, capture_output=True, text=True, check=True)
    return json.loads(out.stdout) if out.stdout.strip() else {}


def main():
    codes = {}
    with tempfile.TemporaryDirectory(prefix="neuron-teaser-codes-") as run_dir:
        for _, preset in tl.CUTS:
            neuron(run_dir, "profile", "new", preset)
            neuron(run_dir, "lighting", "stack", "add", "--profile", preset, "--preset", preset)
            neuron(run_dir, "lighting", "saved", "save", preset, "--profile", preset)
            codes[preset] = neuron(run_dir, "share", "effect", preset)["code"]
    os.makedirs(tl.OUT, exist_ok=True)
    dst = os.path.join(tl.OUT, "codes.json")
    json.dump(codes, open(dst, "w"), indent=1)
    for p, c in codes.items():
        print(p, len(c), c[:48] + "...")


if __name__ == "__main__":
    main()
