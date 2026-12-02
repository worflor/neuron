# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""One clock for the 0.2.0 teaser: picture cuts, type cues and the score all read this.

4.5 s at 30 fps on a 120 BPM grid (a beat is 0.5 s). The board cuts between four presets every two
beats; the type lands on beats; the last beat fades out so the clip loops in the patch notes.
"""
import os

FPS = 30
BPM = 120
BEAT = 60.0 / BPM
DURATION = 4.5
FRAMES = round(DURATION * FPS)
OUT = os.environ.get("PROMO_OUT", "D:/build-cache/promo/release-v0.2.0")

# (start second, preset): each preset rendered warm (see make_frames.py), cut on the beat.
CUTS = [(0.0, "aurora"), (1.0, "fire"), (2.0, "colorwheel"), (3.0, "tidepool")]

# Type cues, in seconds.
MARK = 0.25          # "n." settles in
VERSION = 1.0        # "neuron" rises with the first cut
LOCK = 1.5           # "0.2.0" slides in and its 0 locks onto the n: neuro(n/0).2.0, "neuron 2.0"
BEYOND = 2.0         # "beyond Razer."
CHIPS = (2.5, 2.75, 3.0)   # "try it with" Logitech, Keychron, QMK, on eighth notes
TAG = 3.5            # the pat on the shoulder
EXIT = 4.02          # every line sinks back into its mask before the seam; nothing fades


def frame(seconds):
    return round(seconds * FPS)
