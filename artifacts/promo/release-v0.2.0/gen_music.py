# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""Score the 0.2.0 teaser: 4.5 s for a room after closing, on the picture's 120 BPM grid, compiled by
Harmonia, then wired into the room's mains.

    <Harmonia>\\.venv\\Scripts\\python.exe gen_music.py

A slow chord for each cut (Am add9, Fmaj7, Dm9, Esus4) and a Cmaj9 tag that leans back into the A
minor as the loop comes round, under a music box that follows the chords and rests where the type
speaks. Each hit has a cause on screen: a soft thud on each cut, a chime as "0.2.0" locks, three
notes rising with the brand words. Under it all the sign's supply hums on A; each time the dead
"0." tries to strike (timeline.FLICKER) the hum buzzes, the starter ticks, and the music dips with
the room. Writes music.wav, one seamless loop.
"""
import os
import sys
from fractions import Fraction

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import timeline as tl  # noqa: E402

HARMONIA = os.environ.get("HARMONIA_ROOT", r"C:\Users\Micha\Documents\Projects\Harmonia")
sys.path.insert(0, HARMONIA)
from harmonia.generative.compiler import HarmoniaCompiler  # noqa: E402
from harmonia.ir.phrase import Phrase, Tone  # noqa: E402
from harmonia.ir.schema import (ChordDef, FXDef, InstrumentDef, MacroBlock, MasteringConfig,  # noqa: E402
                                MixerDef, Score, SendBusDef, TrackChannel, VoicePocketConfig)
from harmonia.tools.workbench import lint  # noqa: E402


def b(seconds):
    return Fraction(seconds / tl.BEAT).limit_denominator(64)


def F(x):
    return Fraction(x).limit_denominator(64)


TOTAL = b(tl.DURATION)
# The clip loops, so the score is written three times back to back and the middle pass is kept: both
# its edges then sit inside the music, carrying the neighbouring tails exactly as the loop will.
PASSES = 3


class Line:
    def __init__(self):
        self.tones = []

    def note(self, at_beat, dur, pitch, vel=0.8):
        for k in range(PASSES):
            self.tones.append(Tone(F(at_beat) + k * TOTAL, F(dur), int(pitch), float(vel)))

    def events(self, ns):
        tones = tuple(sorted(self.tones, key=lambda t: (t.start, t.pitch)))
        return Phrase(PASSES * TOTAL + 4, tones).place(0, namespace=ns)


bass, arp, pad, air, kick, chime, plink = (Line() for _ in range(7))

TAG = b(tl.TAG)
# One chord per cut, then the tag: (bass, pad voicing). A minor opens with the ninth in it; the tag's
# C major seventh shares its C and E with A minor, so the loop leans back into the start.
CHORDS = [
    (45, (57, 60, 64, 71)),        # Am(add9)   the dark board
    (41, (53, 57, 60, 64)),        # Fmaj7      the power comes up
    (38, (50, 53, 57, 64)),        # Dm9        green rain
    (40, (52, 57, 59, 62)),        # Esus4(7)   cold water
    (36, (55, 59, 64, 74)),        # Cmaj9      the tag
]
spans = [b(t) for t, _ in tl.CUTS] + [TAG, TOTAL]
for (root, voicing), at, until in zip(CHORDS, spans, spans[1:]):
    bass.note(at, until - at, root, 0.5)
    for p, v in zip(voicing, (0.26, 0.24, 0.24, 0.18)):
        pad.note(at, until - at, p, v)
    # air: the top two notes an octave up, barely there
    for p in voicing[-2:]:
        air.note(at, until - at, p + 12, 0.14)

# a music box left running: one note a beat, following the chords, resting where the type speaks
MELODY = [(0, 76), (1, 72), (1.5, 71), (2, 69), (3, 72), (4, 69), (4.5, 72), (5, 76), (6, 71), (6.5, 69),
          (7, 71), (8, 76)]
for at, p in MELODY:
    arp.note(at, 1, p, 0.3)            # the box's own ring carries it on

# a soft thud on every cut, like a door closing somewhere else in the building
for t, _ in tl.CUTS:
    kick.note(b(t), 0.6, 33, 0.55)

# the chime is for the lock, when "0.2.0" takes the n: the major seventh of the F chord under it
chime.note(b(tl.LOCK), 3, 76, 0.45)
# the three brand words, rising through the chord under them
for t, p in zip(tl.CHIPS, (74, 76, 81)):
    plink.note(b(t), 1.5, p, 0.42)
# the tag: the chime rings into the loop's first cut
chime.note(TAG, 2.5, 83, 0.4)
# Every rendered line is listed for the loop check in main(): each hit lands on a picture cue.


def chip(wave, **kw):
    base = dict(wave=wave, voices=1, detune_cents=0.0, width=0.0, cutoff_hz=6000.0, resonance=0.5,
                env_amount=0.0, keytrack=0.0, drive=0.0, attack_s=0.002, decay_s=0.15, sustain=0.6,
                release_s=0.05, level=0.5)
    base.update(kw)
    return base


INSTRUMENTS = {
    "tri": InstrumentDef("tri", "poly_synth", chip("triangle", sustain=0.8, release_s=0.2)),
    "pad": InstrumentDef("pad", "poly_synth", chip("saw", voices=3, detune_cents=11.0, width=0.8, cutoff_hz=760.0,
                                                   attack_s=0.45, sustain=0.95, release_s=1.4, level=0.3)),
    "air": InstrumentDef("air", "poly_synth", chip("triangle", voices=2, detune_cents=6.0, width=0.9,
                                                   attack_s=0.8, sustain=1.0, release_s=1.6, level=0.25)),
    "kick": InstrumentDef("kick", "poly_synth", chip("triangle", pitch_env_semitones=12.0, pitch_env_s=0.08,
                                                     cutoff_hz=500.0, decay_s=0.45, sustain=0.0, release_s=0.1, level=0.8)),
    "chime": InstrumentDef("chime", "music_box", dict(ring_s=2.0, brightness=0.6)),
    "box": InstrumentDef("box", "music_box", dict(ring_s=2.2, brightness=0.4)),
}

CHANNELS = [
    TrackChannel("bass", "tri", bass.events("bass"), volume_db=1.0),
    TrackChannel("arp", "box", arp.events("arp"), sends={"room": 0.6}, volume_db=-13.0, pan=0.25),
    TrackChannel("pad", "pad", pad.events("pad"), sends={"room": 0.55}, volume_db=-11.0),
    TrackChannel("air", "air", air.events("air"), sends={"room": 0.7}, volume_db=-19.0, pan=-0.2),
    TrackChannel("kick", "kick", kick.events("kick"), sends={"room": 0.4}, volume_db=1.0),
    TrackChannel("chime", "chime", chime.events("chime"), sends={"room": 0.35}, volume_db=-12.0),
    TrackChannel("plink", "chime", plink.events("plink"), sends={"room": 0.3}, volume_db=-13.0, pan=0.1),
]


def compose():
    return Score(
        title="neuron 0.2.0 teaser", seed=20261201, bpm=tl.BPM, key_root="A", scale_type="natural_minor",
        swing_ratio=0.5, chords={"Am": [ChordDef("Am", 45, [], [], [], [])]},
        timeline=[MacroBlock("teaser", "Am", int(-(-(PASSES * TOTAL) // 4)) + 2, has_drums=False, has_bass=False, has_pad=False,
                             has_stabs=False, has_bells=False)],
        instruments=INSTRUMENTS, track_channels=CHANNELS,
        mixer=MixerDef(send_busses={
            "room": SendBusDef("room", [FXDef("reverb", {"decay_time_s": 3.6, "damp_hz": 3200}, 1)]),
        }),
        mastering=MasteringConfig(target_lufs=-16.0, peak_ceiling_db=-1.5, tape_warmth_enabled=True,
                                  sidechain_duck_db=0.0, voice_pocket=VoicePocketConfig(enabled=False)),
        metadata={"artist": "neuron", "comment": "Sting for the 0.2.0 teaser; every hit follows the picture."},
    )


def loop_seam(raw, dst, fade_s=0.03):
    """Keep the middle pass, sample-exact, and blend its first `fade_s` from what follows its end
    into its own start. Noise hits and free-running oscillators never repeat exactly, so without
    this the jump from the last sample to the first is a click; with it, the last sample runs into
    the music that really came after it."""
    import wave
    import numpy as np
    with wave.open(raw) as w:
        sr, ch, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        pcm = np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16).reshape(-1, ch).astype(np.float64)
    n = round(tl.DURATION * sr)
    start = n
    loop = pcm[start:start + n].copy()
    after = pcm[start + n:start + n + round(fade_s * sr)]
    k = len(after)
    ramp = (0.5 - 0.5 * np.cos(np.linspace(0.0, np.pi, k)))[:, None]
    loop[:k] = after * (1 - ramp) + loop[:k] * ramp
    with wave.open(dst, "wb") as w:
        w.setnchannels(ch)
        w.setsampwidth(width)
        w.setframerate(sr)
        w.writeframes(np.clip(np.round(loop), -32768, 32767).astype(np.int16).tobytes())


def mains(path, sr_peak_db=-1.5):
    """Wire the loop into the sign's supply, in place. The supply hums on A, a drone in the score's
    own key (110 Hz fits the loop a whole number of times, so it never clicks at the seam). While the dead tube strikes, the hum turns to a buzz, the starter ticks as it catches,
    and the music sags with the room's light. Peak-normalised to `sr_peak_db`."""
    import wave
    import numpy as np
    with wave.open(path) as w:
        sr, ch, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        pcm = np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16).reshape(-1, ch).astype(np.float64) / 32768.0
    n = len(pcm)
    t = np.arange(n) / sr
    hum = sum(a * np.sin(2 * np.pi * 110.0 * h * t + h) for h, a in ((1, 1.0), (2, 0.4), (3, 0.18), (4, 0.08)))
    hum *= 10 ** (-40 / 20) / 1.3
    # how lit the tube is, per sample, with a 4 ms edge so a strike doesn't click
    level = np.array([tl.tube(i / tl.FPS) for i in range(int(np.ceil(n / sr * tl.FPS)) + 1)])
    lit = np.repeat(level, int(np.ceil(sr / tl.FPS)))[:n]
    edge = max(1, int(0.004 * sr))
    lit = np.convolve(lit, np.ones(edge) / edge, mode="same")
    rng = np.random.default_rng(20261201)
    buzz = np.tanh(2.5 * np.sin(2 * np.pi * 110.0 * t)) * 0.5 + np.clip(rng.normal(0.0, 0.12, n), -0.5, 0.5) * (np.sin(2 * np.pi * 110.0 * t) > 0.7)
    buzz *= 10 ** (-24 / 20)
    tick = np.zeros(n)
    for at, _, strength in tl.FLICKER:
        i = int(at * sr)
        m = min(n - i, int(0.012 * sr))
        tick[i:i + m] += np.clip(rng.normal(0.0, 1.0, m), -2.5, 2.5) * np.exp(-np.arange(m) / (0.0025 * sr)) * 0.05 * strength
    room = 1.0 - 0.18 * lit
    out = pcm * room[:, None] + (hum * (1.0 - lit) + buzz * lit + tick)[:, None]
    out *= 10 ** (sr_peak_db / 20) / np.max(np.abs(out))
    with wave.open(path, "wb") as w:
        w.setnchannels(ch)
        w.setsampwidth(width)
        w.setframerate(sr)
        w.writeframes(np.clip(np.round(out * 32767), -32768, 32767).astype(np.int16).tobytes())


def main():
    os.makedirs(tl.OUT, exist_ok=True)
    score = compose()
    report = lint(score)
    for d in report.get("diagnostics", []):
        print(f"[{d.get('severity')}] {d.get('path')}: {d.get('message')}")
    if any(d.get("severity") == "error" for d in report.get("diagnostics", [])):
        raise SystemExit("score does not lint")
    raw = os.path.join(tl.OUT, "music-raw.wav")
    HarmoniaCompiler(score).compile(raw, export_mp3=False)
    # trim to the picture and fade the tail with it, so the loop and the cut end together
    loop_seam(raw, os.path.join(tl.OUT, "music.wav"))
    mains(os.path.join(tl.OUT, "music.wav"))
    print("wrote", os.path.join(tl.OUT, "music.wav"))


if __name__ == "__main__":
    main()
