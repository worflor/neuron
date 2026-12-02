# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""One clock for the 0.2.0 teaser: picture cuts, type cues and the score all read this.

8 s at 30 fps on a 90 BPM grid (a beat is 2/3 s, twelve to the loop). The board cuts between four
presets every three beats, 2 s each; the type lands on beats and takes its time; the last beat is
empty, so the clip settles before it loops in the patch notes.

The mood is a room after closing: a board that wakes out of the dark, a sign whose first "0." is a
dead tube, and a supply that sags whenever that tube tries to strike. FLICKER is that tube, and the
picture's power dip and the score's buzz both read it.
"""
import os

FPS = 30
BPM = 90
BEAT = 60.0 / BPM
DURATION = 8.0
FRAMES = round(DURATION * FPS)
OUT = os.environ.get("PROMO_OUT", "D:/build-cache/promo/release-v0.2.0")

# (start second, preset): each preset rendered warm (see make_frames.py), cut on the beat.
# Dark first (a few cold specks), the power comes up on the lock, then green rain, then cold water;
# the loop drops back into the dark.
CUTS = [(0.0, "starlight"), (2.0, "fire"), (4.0, "cascade"), (6.0, "tidepool")]

# Type cues, in seconds.
MARK = 0.25          # "n." settles in
VERSION = 2.0        # "neuron" rises as the power comes up (beat 3)
LOCK = 4 * BEAT      # "0.2.0" slides in and its 0 locks onto the n (beat 4, 2.67 s)
BEYOND = 4.0         # "beyond Razer." with the green rain (beat 6)
CHIPS = (7 * BEAT, 7.5 * BEAT, 8 * BEAT)   # "try it with" Logitech, Keychron, QMK (beats 7, 7.5, 8)
TAG = 6.0            # the pat on the shoulder, with the cold water (beat 9)
EXIT = 7.05          # every line sinks back into its mask, leaving the last beat dark before the seam
RISE = 0.42          # how long a line takes to rise out of its mask, or sink back

# The dead "0." tube trying to strike: (start s, length s, how bright it gets 0..1). A starter's
# rhythm: two blinks, a hold that gives out, a long quiet, one twitch, then a last real try that
# carries the lockup out. Frame-exact at 30 fps.
FLICKER = [
    (3.30, 1 / 30, 1.0), (3.47, 2 / 30, 0.65), (3.67, 7 / 30, 1.0),
    (5.17, 1 / 30, 0.45),
    (6.50, 2 / 30, 1.0), (6.70, 12 / 30, 0.9),
]


def tube(seconds):
    """How lit the dead tube is at `seconds`: 0 dark, up to 1."""
    for at, length, level in FLICKER:
        if at - 1e-6 <= seconds < at + length - 1e-6:
            return level
    return 0.0


def frame(seconds):
    return round(seconds * FPS)
