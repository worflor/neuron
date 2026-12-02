# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""Score the 0.2.0 teaser: 4.5 s for a room after closing, on the picture's 120 BPM grid, compiled by
Harmonia, then wired into the room's mains.

    <Harmonia>\\.venv\\Scripts\\python.exe gen_music.py

Every hit has a cause on screen: a low thud on each preset cut, a music-box line over a pad that
rubs a semitone, a chime as "0.2.0" locks, three music-box notes rising with the brand words, and a
tag that lifts to C major and falls back to the rub as the loop comes round. Under it all runs the
sign's mains hum; each time the dead "0." tries to strike (timeline.FLICKER) the hum buzzes, the
starter ticks, and the music browns out with the room. Writes music.wav, one seamless loop.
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


bass, arp, pad, kick, chime, plink = (Line() for _ in range(6))

AM_RUB = (57, 60, 64, 65)   # A minor with the F leaning on the E: a chord that won't sit still
C = (60, 64, 67)
TAG = b(tl.TAG)

# the room: A minor, the rub quiet under it
for p, v in zip(AM_RUB, (0.3, 0.3, 0.3, 0.16)):
    pad.note(0, TAG, p, v)
bass.note(0, TAG, 45, 0.6)
for p in C:
    pad.note(TAG, TOTAL - TAG, p, 0.3)
bass.note(TAG, TOTAL - TAG, 48, 0.62)

# a music-box line on eighth notes, the kind left running after everyone went home
MOTIF = (81, 84, 88, 89, 88, 84, 81, 76)
MOTIF_C = (79, 84, 88, 91, 88, 84, 79, 76)
s = F(0)
k = 0
while s < TOTAL:
    line = MOTIF_C if s >= TAG else MOTIF
    arp.note(s, 0.45, line[k % len(line)], 0.28 if k % 2 else 0.36)
    s += F(0.5)
    k += 1

# a low thud on every cut, like a heavy door somewhere else in the building
for t, _ in tl.CUTS:
    kick.note(b(t), 0.5, 31, 0.85)

# "neuron" rises on the cut; the chime is for the lock, when "0.2.0" takes the n
chime.note(b(tl.LOCK), 3, 76, 0.55)
# the three chips, rising
for t, p in zip(tl.CHIPS, (76, 79, 84)):
    plink.note(b(t), 1.5, p, 0.55)
# the tag: one last downbeat; the chime rings into the loop's first cut
kick.note(TAG, 0.4, 36, 0.8)
chime.note(TAG, 2, 84, 0.5)
# Every rendered line is listed for the loop check in main(): each hit lands on a picture cue.


def chip(wave, **kw):
    base = dict(wave=wave, voices=1, detune_cents=0.0, width=0.0, cutoff_hz=6000.0, resonance=0.5,
                env_amount=0.0, keytrack=0.0, drive=0.0, attack_s=0.002, decay_s=0.15, sustain=0.6,
                release_s=0.05, level=0.5)
    base.update(kw)
    return base


INSTRUMENTS = {
    "tri": InstrumentDef("tri", "poly_synth", chip("triangle", sustain=0.8, release_s=0.2)),
    "pad": InstrumentDef("pad", "poly_synth", chip("saw", voices=3, detune_cents=21.0, width=0.7, cutoff_hz=900.0,
                                                   attack_s=0.3, sustain=0.9, release_s=0.9, level=0.3)),
    "kick": InstrumentDef("kick", "poly_synth", chip("triangle", pitch_env_semitones=18.0, pitch_env_s=0.06,
                                                     cutoff_hz=900.0, decay_s=0.3, sustain=0.0, release_s=0.05, level=0.9)),
    "chime": InstrumentDef("chime", "music_box", dict(ring_s=2.0, brightness=0.6)),
    "box": InstrumentDef("box", "music_box", dict(ring_s=1.2, brightness=0.45)),
}

CHANNELS = [
    TrackChannel("bass", "tri", bass.events("bass"), volume_db=4.0),
    TrackChannel("arp", "box", arp.events("arp"), sends={"room": 0.45}, volume_db=-15.0, pan=0.25),
    TrackChannel("pad", "pad", pad.events("pad"), sends={"room": 0.35}, volume_db=-12.0),
    TrackChannel("kick", "kick", kick.events("kick"), sends={"room": 0.25}, volume_db=5.0),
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
            "room": SendBusDef("room", [FXDef("reverb", {"decay_time_s": 2.4, "damp_hz": 3800}, 1)]),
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
    """Wire the loop into the sign's supply, in place. A hum at the mains' second harmonic runs
    under everything (120 Hz fits the loop a whole number of times, so it never clicks at the
    seam). While the dead tube strikes, the hum turns to a buzz, the starter ticks as it catches,
    and the music sags with the room's light. Peak-normalised to `sr_peak_db`."""
    import wave
    import numpy as np
    with wave.open(path) as w:
        sr, ch, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        pcm = np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16).reshape(-1, ch).astype(np.float64) / 32768.0
    n = len(pcm)
    t = np.arange(n) / sr
    hum = sum(a * np.sin(2 * np.pi * 120.0 * h * t + h) for h, a in ((1, 1.0), (2, 0.45), (3, 0.3), (4, 0.12), (6, 0.06)))
    hum *= 10 ** (-38 / 20) / 1.4
    # how lit the tube is, per sample, with a 4 ms edge so a strike doesn't click
    level = np.array([tl.tube(i / tl.FPS) for i in range(int(np.ceil(n / sr * tl.FPS)) + 1)])
    lit = np.repeat(level, int(np.ceil(sr / tl.FPS)))[:n]
    edge = max(1, int(0.004 * sr))
    lit = np.convolve(lit, np.ones(edge) / edge, mode="same")
    rng = np.random.default_rng(20261201)
    buzz = np.tanh(6.0 * np.sin(2 * np.pi * 120.0 * t)) * 0.5 + np.clip(rng.normal(0.0, 0.35, n), -1.0, 1.0) * (np.sin(2 * np.pi * 120.0 * t) > 0.6)
    buzz *= 10 ** (-17 / 20)
    tick = np.zeros(n)
    for at, _, strength in tl.FLICKER:
        i = int(at * sr)
        m = min(n - i, int(0.012 * sr))
        tick[i:i + m] += np.clip(rng.normal(0.0, 1.0, m), -2.5, 2.5) * np.exp(-np.arange(m) / (0.0025 * sr)) * 0.08 * strength
    room = 1.0 - 0.3 * lit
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
