# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""One clock for the 0.2.0 teaser: picture cuts, type cues and the score all read this.

4.5 s at 30 fps on a 120 BPM grid (a beat is 0.5 s). The board cuts between four presets every two
beats; the type lands on beats; the last beat fades out so the clip loops in the patch notes.

The mood is a room after closing: a board that wakes out of the dark, a sign whose first "0." is a
dead tube, and a supply that sags whenever that tube tries to strike. FLICKER is that tube, and the
picture's power dip and the score's buzz both read it.
"""
import os

FPS = 30
BPM = 120
BEAT = 60.0 / BPM
DURATION = 4.5
FRAMES = round(DURATION * FPS)
OUT = os.environ.get("PROMO_OUT", "D:/build-cache/promo/release-v0.2.0")

# (start second, preset): each preset rendered warm (see make_frames.py), cut on the beat.
# Dark first (a few cold specks), the power comes up on the lock, then green rain, then cold water;
# the loop drops back into the dark.
CUTS = [(0.0, "starlight"), (1.0, "fire"), (2.0, "cascade"), (3.0, "tidepool")]

# Type cues, in seconds.
MARK = 0.25          # "n." settles in
VERSION = 1.0        # "neuron" rises with the first cut
LOCK = 1.5           # "0.2.0" slides in and its 0 locks onto the n: neuro(n/0).2.0, "neuron 2.0"
BEYOND = 2.0         # "beyond Razer."
CHIPS = (2.5, 2.75, 3.0)   # "try it with" Logitech, Keychron, QMK, on eighth notes
TAG = 3.5            # the pat on the shoulder
EXIT = 4.02          # every line sinks back into its mask before the seam; nothing fades

# The dead "0." tube trying to strike: (start s, length s, how bright it gets 0..1). A starter's
# rhythm: two blinks, a hold that gives out, a long quiet, one twitch, then a last real try that
# carries the lockup out. Frame-exact at 30 fps.
FLICKER = [
    (1.80, 1 / 30, 1.0), (1.90, 2 / 30, 0.65), (2.03, 6 / 30, 1.0),
    (2.93, 1 / 30, 0.45),
    (3.63, 2 / 30, 1.0), (3.77, 10 / 30, 0.9),
]


def tube(seconds):
    """How lit the dead tube is at `seconds`: 0 dark, up to 1."""
    for at, length, level in FLICKER:
        if at - 1e-6 <= seconds < at + length - 1e-6:
            return level
    return 0.0


def frame(seconds):
    return round(seconds * FPS)
