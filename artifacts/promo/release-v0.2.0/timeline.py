# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""One clock for the 0.2.0 teaser: picture cuts, the sign's supply and the score all read this.

12 s at 30 fps on an 80 BPM grid (a beat is 3/4 s, sixteen to the loop). The board shows four
presets, 3 s each. Every line of type is on screen in every frame; nothing rises or sinks.

The mood is a room after closing: a sign whose "0." is a dead tube, and a supply that sags whenever
that tube tries to strike. The board only changes looks inside a brownout (BROWNOUT): the tube
catches, the room drops nearly to black for a few frames, and when the light comes back the board
is on its next look. The loop's seam sits inside one too.
"""
import os

FPS = 30
WEBP_STEP = 2        # the WebP keeps every other frame: 15 fps, so 12 s fits the notes' 4 MiB
BPM = 80
BEAT = 60.0 / BPM
DURATION = 12.0
FRAMES = round(DURATION * FPS)
OUT = os.environ.get("PROMO_OUT", "D:/build-cache/promo/release-v0.2.0")


def frame(seconds):
    return round(seconds * FPS)


# (start second, preset): each preset rendered warm (see make_frames.py). The first starts at the
# loop's seam.
CUTS = [(0.0, "starlight"), (3.0, "fire"), (6.0, "cascade"), (9.0, "tidepool")]

# The supply's deep sag around each cut: (frames before the cut, frames from it on). The cut lands in
# the darkest frame.
BROWNOUT = (1, 2)
DIP = 0.55           # how far the room falls in a brownout, on top of the tube's own sag

# The dead "0." tube trying to strike: (start frame, frames, how bright it gets 0..1), at 30 fps.
# Around every cut it blinks, catches through the brownout and stutters once after; between cuts it
# twitches on an uneven count, and once holds before it gives out. Every strike starts on an even
# frame, so the 15 fps WebP (every other frame) keeps them all.
_AROUND = [(-12, 1, 0.5), (-6, 2, 0.9), (-2, 4, 1.0), (6, 1, 0.45)]
_BETWEEN = [(48, 1, 0.45), (132, 2, 0.7), (216, 9, 0.85), (228, 1, 0.4), (314, 1, 0.55)]


def _flicker():
    out = [(f / FPS, n / FPS, level) for f, n, level in _BETWEEN]
    for cut, _ in CUTS:
        for f, n, level in _AROUND:
            out.append(((frame(cut) + f) % FRAMES / FPS, n / FPS, level))
    return sorted(out)


FLICKER = _flicker()


def tube(seconds):
    """How lit the dead tube is at `seconds`: 0 dark, up to 1. Wraps at the loop."""
    s = seconds % DURATION
    for at, length, level in FLICKER:
        # a strike that starts before the seam runs on past it
        if any(at - 1e-6 <= x < at + length - 1e-6 for x in (s, s + DURATION)):
            return level
    return 0.0


def brownout(seconds):
    """1 inside a cut's deep sag, else 0. Wraps at the loop."""
    i = frame(seconds % DURATION)
    for cut, _ in CUTS:
        d = (i - frame(cut)) % FRAMES
        if d < BROWNOUT[1] or FRAMES - d <= BROWNOUT[0]:
            return 1.0
    return 0.0
