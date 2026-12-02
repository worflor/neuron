# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""Set the teaser's type over the rendered frames, then cut the MP4 (with the score) and the WebP.

    python compose.py

Reads render/teaser_####.png, codes.json and music.wav from PROMO_OUT; writes composed/, then
neuron-0.2.0-teaser.mp4 (1920x1080, sound) and neuron-0.2.0-teaser.webp (960x540, looping, silent,
for the patch notes).

The type is built to loop. Lines rise out of a mask on the beat and sink back into it before the
seam, so frame 0 follows the last frame with nothing popping. Two things never leave: the `n.` and
the ribbon at the foot, which runs the real share code of the look on screen (gen_codes.py) and,
on every cut, flips from the last look's code to the next one's. Colour is carried by the words
themselves, in neuron's signal grammar: Logitech, Keychron and QMK
in provisional amber (early, not yet on a real device).

The room is after closing: the version is a sign whose "2.0" burns and whose "0." is a dead tube
that only strikes on timeline.FLICKER, so the lockup mostly reads "neuron 2.0". The supply sags
while it tries, and grade() and finish() put grain, halation and a sick fluorescent lift on the room.
"""
import json
import math
import os
import subprocess
import sys

import numpy as np
from PIL import Image, ImageChops, ImageDraw, ImageFilter, ImageFont

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import timeline as tl  # noqa: E402

W, H = 1920, 1080
TEXT = (232, 236, 241)
MID = (154, 161, 172)
DIM = (93, 100, 111)
FAINT = (53, 59, 68)
LIVE = (74, 242, 176)
WARN = (242, 179, 74)

FONTS = "C:/Windows/Fonts"
X = 132                     # the type's left edge
BASE = 8                    # baseline grid


def face(size, weight, width=100):
    f = ImageFont.truetype(f"{FONTS}/bahnschrift.ttf", size)
    try:
        f.set_variation_by_axes([weight, width])
    except (OSError, ValueError):
        pass
    return f


MONO = ImageFont.truetype(f"{FONTS}/CascadiaMono.ttf", 24)
MONO_NOTE = ImageFont.truetype(f"{FONTS}/CascadiaMono.ttf", 20)
WORD_FACE = face(196, 700, 75)
LINE_FACE = face(72, 350)
BRAND_FACE = face(64, 600)
TAG_FACE = face(50, 400)
MARK_FACE = face(64, 700)


def ease_out(t):
    t = min(1.0, max(0.0, t))
    return 1 - (1 - t) ** 3


def ease_in(t):
    t = min(1.0, max(0.0, t))
    return t ** 3


def rise(now, at, leave, dur=0.22):
    """How far a line has risen out of its mask: 0 hidden below the baseline, 1 set."""
    if now < at:
        return 0.0
    if now >= leave:
        return 1.0 - ease_in((now - leave) / dur)
    return ease_out((now - at) / dur)


def masked_text(img, xy, text, font, fill, amount, anchor="ls"):
    """Draw `text` whose glyphs rise out of a mask at its baseline: `amount` 0..1."""
    if amount <= 0.0:
        return
    x, y = round(xy[0]), round(xy[1])
    asc, desc = font.getmetrics()
    # the mask's edge: the baseline, or the descender line for text that hangs below it, so nothing
    # peeks out under a line that has no descenders
    hang = desc if any(c in "gjpqy,;()[]{}|/@$" for c in text) else 0
    box = (x - 4, y - asc - 4, x + int(font.getlength(text)) + 8, y + hang)
    layer = Image.new("RGBA", (box[2] - box[0], box[3] - box[1]), (0, 0, 0, 0))
    drop = round((1.0 - amount) * (asc + hang + 4))
    ImageDraw.Draw(layer).text((x - box[0], y - box[1] + drop), text, font=font, fill=fill + (255,), anchor=anchor)
    img.alpha_composite(layer, (box[0], box[1]))


def staggered(img, xy, text, font, fill, now, at, leave, step=0.045):
    """Per-character rise: each glyph lands a beat-fraction after the last."""
    x, y = xy
    for i, ch in enumerate(text):
        masked_text(img, (x, y), ch, font, fill, rise(now, at + i * step, leave + i * step * 0.6))
        x += font.getlength(ch)


def keyline(text, font, fill, width):
    """`text` with a void keyline round each glyph: what crosses it is cut, as in an interlock."""
    asc, desc = font.getmetrics()
    w = int(font.getlength(text)) + 2 * width + 8
    layer = Image.new("RGBA", (w, asc + desc + 2 * width + 8), (0, 0, 0, 0))
    ImageDraw.Draw(layer).text((width + 4, asc + width + 4), text, font=font, fill=fill + (255,),
                               anchor="ls", stroke_width=width, stroke_fill=(4, 5, 6, 255))
    return layer, width + 4, asc + width + 4


def glow(layer, colour, passes=((5, 0.85), (16, 0.55), (44, 0.32))):
    """A neon halo for `layer`'s shape: blurred copies in `colour`, stacked widest first."""
    halo = Image.new("RGBA", layer.size, (0, 0, 0, 0))
    alpha = layer.getchannel("A")
    for radius, strength in reversed(passes):
        a = alpha.filter(ImageFilter.GaussianBlur(radius)).point(lambda v, k=strength: round(min(255, v * k * 1.6)))
        tint = Image.new("RGBA", layer.size, colour + (0,))
        tint.putalpha(a)
        halo.alpha_composite(tint)
    return halo


def scaled_alpha(layer, k):
    out = layer.copy()
    out.putalpha(layer.getchannel("A").point(lambda v: round(v * max(0.0, min(1.0, k)))))
    return out


TUBE_LIT = (206, 255, 232)       # a lit tube's core: mint run nearly white
TUBE_DEAD = (20, 37, 31)         # dead glass: the mint only as a tint in the dark
TUBE_EDGE = (44, 66, 57)


def sag(now):
    """The supply under the sign: it browns out while the dead tube tries to strike."""
    return 1.0 - 0.24 * tl.tube(now)


def shimmer(now, depth=0.035):
    """A steady tube is never quite steady: a small per-frame wobble, the same every loop."""
    i = round(now * tl.FPS)
    return 1.0 - depth * (((i * 2654435761) >> 7) % 997) / 997.0


def lockup(img, now, leave):
    """The name, and the version as a sign that slides in until its 0 crosses the name's last n.
    The "2.0" burns; the "0." is a dead tube that only strikes on `timeline.FLICKER`, so most of the
    time the lockup reads "neuron 2.0". When it does strike, the shared stroke runs white into mint."""
    rise_amt = rise(now, tl.VERSION, leave + 0.12)
    if rise_amt <= 0.0:
        return
    x, y = X - 6, 452
    word = "neuron"
    n_at = x + WORD_FACE.getlength("neuro")
    n_w = WORD_FACE.getlength("n")
    lock_x = n_at + n_w * 0.5                   # the 0 takes the n's right half; both stay legible
    slide = ease_out((now - tl.LOCK) / 0.26) if now >= tl.LOCK else 0.0
    if now >= leave:
        slide = 1.0
    vx = lock_x + (1.0 - slide) * 420
    asc, desc = WORD_FACE.getmetrics()
    band = Image.new("RGBA", (W, asc + desc + 320), (0, 0, 0, 0))   # room for the halo on every side
    top = y - asc - 160
    by = y - top
    power = sag(now)
    lit = tl.tube(now)

    # the name: backlit letters, steady but on the same supply
    name = Image.new("RGBA", band.size, (0, 0, 0, 0))
    staggered_into(name, (x, by), word, WORD_FACE, TEXT, now, tl.VERSION, leave + 0.12)
    name_k = power * shimmer(now, 0.02)
    layers = [scaled_alpha(glow(name, (255, 244, 226), ((6, 0.22), (24, 0.1))), name_k)]
    tubes = []
    if slide > 0.0:
        a = min(1.0, slide * 1.6) * rise_amt
        zero_w = WORD_FACE.getlength("0.")
        dead = Image.new("RGBA", band.size, (0, 0, 0, 0))
        ImageDraw.Draw(dead).text((round(vx), by), "0.", font=WORD_FACE, fill=TUBE_DEAD + (255,), anchor="ls",
                                  stroke_width=2, stroke_fill=TUBE_EDGE + (255,))
        burning = Image.new("RGBA", band.size, (0, 0, 0, 0))
        ImageDraw.Draw(burning).text((round(vx + zero_w), by), "2.0", font=WORD_FACE, fill=TUBE_LIT + (255,), anchor="ls")
        two_k = a * power * shimmer(now)
        layers.append(scaled_alpha(glow(burning, LIVE), two_k))
        tubes.append(scaled_alpha(dead, a))
        tubes.append(scaled_alpha(burning, a * (0.82 + 0.18 * two_k)))
        if lit > 0.0:
            struck = Image.new("RGBA", band.size, (0, 0, 0, 0))
            ImageDraw.Draw(struck).text((round(vx), by), "0.", font=WORD_FACE, fill=TUBE_LIT + (255,), anchor="ls")
            # a weak strike lights the gas unevenly: more halo than core
            layers.append(scaled_alpha(glow(struck, LIVE), a * lit))
            tubes.append(scaled_alpha(struck, a * lit * lit))
    for layer in layers:
        band.alpha_composite(layer)
    for layer in tubes[:1]:
        band.alpha_composite(layer)
    band.alpha_composite(scaled_alpha(name, 0.9 + 0.1 * name_k))
    for layer in tubes[1:]:
        band.alpha_composite(layer)
    if slide > 0.0 and lit > 0.0:
        # the shared stroke, while the 0 is lit: the n's white running into the tube's mint
        zero = Image.new("L", band.size, 0)
        ImageDraw.Draw(zero).text((round(vx), by), "0", font=WORD_FACE, fill=255, anchor="ls")
        overlap = ImageChops.multiply(name.getchannel("A"), zero)
        bbox = overlap.getbbox()
        if bbox:
            ramp = Image.new("RGBA", (1, bbox[3] - bbox[1]))
            for yy in range(ramp.size[1]):
                k = yy / max(1, ramp.size[1] - 1)
                ramp.putpixel((0, yy), tuple(round(t + (l - t) * k) for t, l in zip(TEXT, TUBE_LIT)) + (255,))
            shared = Image.new("RGBA", band.size, (0, 0, 0, 0))
            shared.paste(ramp.resize((bbox[2] - bbox[0], bbox[3] - bbox[1])), (bbox[0], bbox[1]))
            shared.putalpha(overlap.point(lambda v: round(v * lit)))
            band.alpha_composite(shared)
    # glyphs sit under one baseline mask; their halo is light, so it may spill below
    letters = Image.composite(band, Image.new("RGBA", band.size, (0, 0, 0, 0)), _rows_above(band.size, by + 2))
    spill = Image.new("RGBA", band.size, (0, 0, 0, 0))
    for layer in layers:
        spill.alpha_composite(layer)
    below = Image.composite(Image.new("RGBA", band.size, (0, 0, 0, 0)), spill, _rows_above(band.size, by + 2))
    letters.alpha_composite(scaled_alpha(below, rise_amt))
    img.alpha_composite(letters, (0, top))


def _rows_above(size, edge):
    m = Image.new("L", size, 0)
    ImageDraw.Draw(m).rectangle((0, 0, size[0], edge), fill=255)
    return m


def staggered_into(img, xy, text, font, fill, now, at, leave, step=0.045):
    """Per-glyph rise into an existing layer, each glyph a beat-fraction after the last."""
    x, y = xy
    asc, _ = font.getmetrics()
    for i, ch in enumerate(text):
        a = rise(now, at + i * step, leave + i * step * 0.6)
        if a > 0.0:
            d = round((1.0 - a) * (asc + 4))
            ImageDraw.Draw(img).text((round(x), y + d), ch, font=font, fill=fill + (255,), anchor="ls")
        x += font.getlength(ch)


def shade():
    g = Image.new("L", (W, 1))
    for x in range(W):
        g.putpixel((x, 0), round(238 * max(0.0, 1 - x / (W * 0.6)) ** 1.25))
    g = g.resize((W, H))
    layer = Image.new("RGBA", (W, H), (4, 5, 6, 0))
    layer.putalpha(g)
    foot = Image.new("L", (1, H))
    for y in range(H):
        foot.putpixel((0, y), round(200 * max(0.0, (y - H * 0.80) / (H * 0.20)) ** 1.4))
    band = Image.new("RGBA", (W, H), (4, 5, 6, 0))
    band.putalpha(foot.resize((W, H)))
    layer.alpha_composite(band)
    return layer


SHADE = shade()
LUMA = np.array([0.2126, 0.7152, 0.0722], dtype=np.float32)


def vignette():
    yy, xx = np.mgrid[0:H, 0:W].astype(np.float32)
    r = np.sqrt(((xx - W * 0.6) / (W * 0.6)) ** 2 + ((yy - H * 0.5) / (H * 0.62)) ** 2)
    return np.clip(1.0 - 0.62 * np.clip(r - 0.42, 0.0, None) ** 1.5, 0.3, 1.0)[..., None]


VIGNETTE = vignette()


def grade(src, now):
    """The room after closing. Bright LEDs halate into the air around them, the whole room rides the
    sagging supply, colour drains a little, the shadows lift towards a fluorescent green-grey, and
    the corners fall away. Staging, and it touches the whole frame, LEDs included: the engine's frames
    are rendered unchanged, then everything on screen is graded together."""
    a = np.asarray(src.convert("RGB"), dtype=np.float32) / 255.0
    luma = a @ LUMA
    hot = (np.clip((luma - 0.42) / 0.58, 0.0, 1.0)[..., None] * a * 255.0).astype(np.uint8)
    halo = np.asarray(Image.fromarray(hot).filter(ImageFilter.GaussianBlur(20)), dtype=np.float32) / 255.0
    a = a + halo * np.array([0.5, 0.45, 0.4], dtype=np.float32)
    a *= sag(now)
    luma = a @ LUMA
    a = luma[..., None] + (a - luma[..., None]) * 0.88
    a += ((1.0 - np.clip(luma, 0.0, 1.0)) ** 3)[..., None] * np.array([0.018, 0.028, 0.022], dtype=np.float32)
    a *= VIGNETTE
    return Image.fromarray(np.clip(a * 255.0, 0, 255).astype(np.uint8)).convert("RGBA")


def finish(img, now):
    """Film over the whole frame: grain that changes every frame, faint scan rows, and, while the
    dead tube strikes, the red pulling a pixel off true, as a cheap camera does on a power spike."""
    a = np.asarray(img.convert("RGB"), dtype=np.float32)
    rng = np.random.default_rng(20261201 + round(now * tl.FPS))
    a += rng.normal(0.0, 4.2, (H, W, 1)).astype(np.float32)
    a[::3] *= 0.972
    if tl.tube(now) > 0.0:
        a[:, 2:, 0] = a[:, :-2, 0]
    return Image.fromarray(np.clip(a, 0, 255).astype(np.uint8))
CODES = {}
ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"


def cut_at(now):
    """(index of the cut on screen, seconds since it began)."""
    idx = 0
    for i, (t, _) in enumerate(tl.CUTS):
        if now >= t:
            idx = i
    return idx, now - tl.CUTS[idx][0]


def ribbon(img, now):
    """The share code of the look on screen, running left along the foot of the frame. On a cut it
    flips, left to right, from the last look's code to this one's."""
    idx, since = cut_at(now)
    code = CODES[tl.CUTS[idx][1]]
    prev = CODES[tl.CUTS[idx - 1][1]]          # idx 0 wraps to the last cut: the loop's seam
    prefix = "neuron-share:v1:"
    body, old = code[len(prefix):], prev[len(prefix):]
    flip = min(1.0, since / 0.42)
    n = len(body)
    shown = []
    for i in range(n):
        edge = i / max(1, n - 1)
        if edge < flip * 1.15 - 0.15:
            shown.append((body[i], MID))
        elif edge < flip * 1.15:
            k = (i * 31 + int(now * tl.FPS) * 7) % len(ALPHABET)
            shown.append((ALPHABET[k], TEXT))
        else:
            shown.append((old[i] if i < len(old) else " ", FAINT))
    y = H - 54
    speed = 90.0
    x = X
    d = ImageDraw.Draw(img)
    d.text((x, y), prefix, font=MONO, fill=LIVE + (230,), anchor="ls")
    x += MONO.getlength(prefix)
    scroll = (now * speed)
    clip_left = x
    layer = Image.new("RGBA", (W, 40), (0, 0, 0, 0))
    ld = ImageDraw.Draw(layer)
    char_w = MONO.getlength("A")
    period = char_w * (n + 6)
    start = clip_left - (scroll % period) - period
    xx = start
    while xx < W:
        for ch, col in shown:
            if xx + char_w > clip_left - 2 and xx < W - X:
                ld.text((xx, 30), ch, font=MONO, fill=col + (255,), anchor="ls")
            xx += char_w
        xx += char_w * 6
    # fade the ribbon in from the prefix and out at the right margin
    ramp = Image.new("L", (W, 1))
    for px in range(W):
        a = 1.0
        if px < clip_left + 60:
            a = max(0.0, (px - clip_left) / 60)
        if px > W - X - 260:
            a = min(a, max(0.0, (W - X - px) / 260))
        ramp.putpixel((px, 0), round(255 * a))
    alpha = layer.getchannel("A")
    alpha = Image.composite(alpha, Image.new("L", alpha.size, 0), ramp.resize(alpha.size))
    layer.putalpha(alpha)
    img.alpha_composite(layer, (0, y - 30))


def overlay(now):
    img = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    img.alpha_composite(SHADE)
    d = ImageDraw.Draw(img)
    # the mark: constant, so the loop has an anchor
    d.text((X, 104), "n", font=MARK_FACE, fill=TEXT + (255,), anchor="ls")
    # its dot is the room's pilot light: always on, riding the same supply as the sign
    dot = Image.new("RGBA", (W, 160), (0, 0, 0, 0))
    ImageDraw.Draw(dot).text((X + MARK_FACE.getlength("n") + 1, 104), ".", font=MARK_FACE, fill=LIVE + (255,), anchor="ls")
    img.alpha_composite(scaled_alpha(glow(dot, LIVE, ((3, 0.6), (10, 0.3))), sag(now) * shimmer(now)), (0, 0))
    img.alpha_composite(dot, (0, 0))

    leave = tl.EXIT
    lockup(img, now, leave)
    masked_text(img, (X, 548), "beyond Razer.", LINE_FACE, MID, rise(now, tl.BEYOND, leave + 0.05))

    # what "beyond" means, typeset: the brands to try it with, each in its signal colour (amber: early,
    # not yet run on real hardware), a mono note under each saying so
    masked_text(img, (X + 2, 604), "try it with", MONO_NOTE, MID, rise(now, tl.BEYOND + 0.25, leave + 0.08))
    bx = X
    for at, (word, hue, note) in zip(tl.CHIPS, (("Logitech", WARN, "early"),
                                               ("Keychron", WARN, "early"),
                                               ("QMK", WARN, "early"))):
        a = rise(now, at, leave + 0.10)
        # a marquee's warm bulbs: the word and a little light around it, on the same supply
        lit = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        masked_text(lit, (bx, 684), word, BRAND_FACE, hue, a)
        img.alpha_composite(scaled_alpha(glow(lit, hue, ((4, 0.4), (14, 0.2))), sag(now)))
        img.alpha_composite(lit)
        masked_text(img, (bx + 2, 722), note, MONO_NOTE, tuple(round(c * 0.72) for c in hue), rise(now, at + 0.08, leave + 0.10))
        bx += BRAND_FACE.getlength(word) + 38

    masked_text(img, (X, 860), "fewer bugs. go play.", TAG_FACE, TEXT, rise(now, tl.TAG, leave + 0.15))
    ribbon(img, now)
    return img


def main():
    global CODES
    CODES = json.load(open(os.path.join(tl.OUT, "codes.json")))
    render = os.path.join(tl.OUT, "render")
    out = os.path.join(tl.OUT, "composed")
    os.makedirs(out, exist_ok=True)
    for i in range(tl.FRAMES):
        now = i / tl.FPS
        src = Image.open(os.path.join(render, f"teaser_{i:04d}.png")).convert("RGBA").resize((W, H), Image.LANCZOS)
        frame = grade(src, now)
        frame.alpha_composite(overlay(now))
        finish(frame, now).save(os.path.join(out, f"c_{i:04d}.png"))
    mp4 = os.path.join(tl.OUT, "neuron-0.2.0-teaser.mp4")
    music = os.path.join(tl.OUT, "music.wav")
    cmd = ["ffmpeg", "-y", "-loglevel", "error", "-framerate", str(tl.FPS), "-i", os.path.join(out, "c_%04d.png")]
    if os.path.exists(music):
        cmd += ["-i", music, "-shortest", "-c:a", "aac", "-b:a", "192k"]
    # grain changes every frame, so it is the bitrate: CRF 22 on the slow preset keeps it as grain
    cmd += ["-c:v", "libx264", "-preset", "slow", "-crf", "22", "-pix_fmt", "yuv420p", "-movflags", "+faststart", mp4]
    subprocess.run(cmd, check=True)
    webp = os.path.join(tl.OUT, "neuron-0.2.0-teaser.webp")
    subprocess.run(["ffmpeg", "-y", "-loglevel", "error", "-framerate", str(tl.FPS), "-i", os.path.join(out, "c_%04d.png"),
                    "-vf", "scale=960:540:flags=lanczos", "-c:v", "libwebp", "-lossless", "0", "-q:v", "78",
                    "-compression_level", "6", "-loop", "0", webp], check=True)
    print("wrote", mp4, "and", webp, f"({os.path.getsize(webp) / 1048576:.2f} MiB)")


if __name__ == "__main__":
    main()
