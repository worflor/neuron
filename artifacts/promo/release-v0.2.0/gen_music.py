# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""Score the 0.2.0 teaser: a 4.5 s chip sting on the picture's 120 BPM grid, compiled by Harmonia.

    <Harmonia>\\.venv\\Scripts\\python.exe gen_music.py

Every hit has a cause on screen: a kick on each preset cut, a chime as "0.2.0" lands, three plinks
rising with the three brand words, and the tag resolves from A minor to C major (the pat on the
shoulder), which falls back to A minor as the loop comes round. Writes music.wav, one seamless loop.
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


bass, arp, pad, kick, hat, chime, plink = (Line() for _ in range(7))

AM = (57, 60, 64)
C = (60, 64, 67)
TAG = b(tl.TAG)

# the board wakes: A minor under the first cut
for p in AM:
    pad.note(0, TAG, p, 0.32)
bass.note(0, TAG, 45, 0.7)
for p in C:
    pad.note(TAG, TOTAL - TAG, p, 0.36)
bass.note(TAG, TOTAL - TAG, 48, 0.75)

# a soft pulse arp across the whole clip, the chord under it
s = F(0)
while s < TOTAL:
    tri = C if s >= TAG else AM
    arp.note(s, 0.2, tri[int(s * 4) % 3] + 12, 0.32)
    s += F(0.25)

# a kick on every cut, light hats between
for t, _ in tl.CUTS:
    kick.note(b(t), 0.3, 36, 0.9)
s = F(0.5)
while s < TAG:
    hat.note(s, 0.08, 96, 0.35)
    s += F(1)

# "neuron" rises on the cut; the chime is for the lock, when "0.2.0" takes the n
chime.note(b(tl.LOCK), 3, 81, 0.6)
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
    "pulse": InstrumentDef("pulse", "poly_synth", chip("square", cutoff_hz=2600.0, decay_s=0.1, sustain=0.3)),
    "tri": InstrumentDef("tri", "poly_synth", chip("triangle", sustain=0.8, release_s=0.2)),
    "pad": InstrumentDef("pad", "poly_synth", chip("saw", voices=3, detune_cents=9.0, width=0.6, cutoff_hz=1300.0,
                                                   attack_s=0.12, sustain=0.9, release_s=0.8, level=0.3)),
    "kick": InstrumentDef("kick", "poly_synth", chip("triangle", pitch_env_semitones=30.0, pitch_env_s=0.035,
                                                     decay_s=0.14, sustain=0.0, release_s=0.02, level=0.9)),
    "noise": InstrumentDef("noise", "poly_synth", chip("square", noise=1.0, cutoff_hz=9000.0, decay_s=0.04,
                                                       sustain=0.0, release_s=0.02, level=0.35)),
    "chime": InstrumentDef("chime", "music_box", dict(ring_s=2.0, brightness=0.6)),
}

CHANNELS = [
    TrackChannel("bass", "tri", bass.events("bass"), volume_db=4.0),
    TrackChannel("arp", "pulse", arp.events("arp"), sends={"room": 0.2}, volume_db=-20.0, pan=0.2),
    TrackChannel("pad", "pad", pad.events("pad"), sends={"room": 0.35}, volume_db=-12.0),
    TrackChannel("kick", "kick", kick.events("kick"), volume_db=6.0),
    TrackChannel("hat", "noise", hat.events("hat"), volume_db=-16.0, pan=-0.15),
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
            "room": SendBusDef("room", [FXDef("reverb", {"decay_time_s": 1.2, "damp_hz": 5200}, 1)]),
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
    print("wrote", os.path.join(tl.OUT, "music.wav"))


if __name__ == "__main__":
    main()
