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
"""
import json
import math
import os
import subprocess
import sys

from PIL import Image, ImageChops, ImageDraw, ImageFont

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


def lockup(img, now, leave):
    """neuron's name, and the version sliding in until its 0 takes the name's last n: the two
    glyphs interlock (the 0 over the n's arch, under its left stem), so it reads "neuron 2.0"."""
    rise_amt = rise(now, tl.VERSION, leave + 0.12)
    if rise_amt <= 0.0:
        return
    x, y = X - 6, 452
    word = "neuron"
    n_at = x + WORD_FACE.getlength("neuro")
    n_w = WORD_FACE.getlength("n")
    zero_w = WORD_FACE.getlength("0")
    lock_x = n_at + n_w * 0.5                   # the 0 takes the n's right half; both stay legible
    slide = ease_out((now - tl.LOCK) / 0.26) if now >= tl.LOCK else 0.0
    if now >= leave:
        slide = 1.0
    vx = lock_x + (1.0 - slide) * 420
    asc, desc = WORD_FACE.getmetrics()
    band = Image.new("RGBA", (W, asc + desc + 80), (0, 0, 0, 0))
    top = y - asc - 40
    # the name, rising out of its baseline
    name = Image.new("RGBA", band.size, (0, 0, 0, 0))
    staggered_into(name, (x, y - top), word, WORD_FACE, TEXT, now, tl.VERSION, leave + 0.12)
    band.alpha_composite(name)
    if slide > 0.0:
        # a ligature: the n's right stem and the 0's left wall are one stroke, drawn once, running
        # from the name's white at the top into the version's mint at the foot
        ver = Image.new("RGBA", band.size, (0, 0, 0, 0))
        ImageDraw.Draw(ver).text((round(vx), y - top), "0.2.0", font=WORD_FACE, fill=LIVE + (255,), anchor="ls")
        a = min(1.0, slide * 1.6) * rise_amt
        ver.putalpha(ver.getchannel("A").point(lambda v: round(v * a)))
        overlap = ImageChops.multiply(name.getchannel("A"), ver.getchannel("A"))
        band.alpha_composite(ver)
        shared = Image.new("RGBA", band.size, (0, 0, 0, 0))
        bbox = overlap.getbbox()
        if bbox:
            ramp = Image.new("RGBA", (1, bbox[3] - bbox[1]))
            for yy in range(ramp.size[1]):
                k = yy / max(1, ramp.size[1] - 1)
                ramp.putpixel((0, yy), tuple(round(t + (l - t) * k) for t, l in zip(TEXT, LIVE)) + (255,))
            shared.paste(ramp.resize((bbox[2] - bbox[0], bbox[3] - bbox[1])), (bbox[0], bbox[1]))
            shared.putalpha(overlap)
            band.alpha_composite(shared)
    # the whole lockup sits under one baseline mask
    mask_edge = y - top
    band.putalpha(Image.composite(band.getchannel("A"), Image.new("L", band.size, 0), _rows_above(band.size, mask_edge)))
    img.alpha_composite(band, (0, top))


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
    d.text((X + MARK_FACE.getlength("n") + 1, 104), ".", font=MARK_FACE, fill=LIVE + (255,), anchor="ls")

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
        masked_text(img, (bx, 684), word, BRAND_FACE, hue, a)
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
        src.alpha_composite(overlay(now))
        src.convert("RGB").save(os.path.join(out, f"c_{i:04d}.png"))
    mp4 = os.path.join(tl.OUT, "neuron-0.2.0-teaser.mp4")
    music = os.path.join(tl.OUT, "music.wav")
    cmd = ["ffmpeg", "-y", "-loglevel", "error", "-framerate", str(tl.FPS), "-i", os.path.join(out, "c_%04d.png")]
    if os.path.exists(music):
        cmd += ["-i", music, "-shortest", "-c:a", "aac", "-b:a", "192k"]
    cmd += ["-c:v", "libx264", "-crf", "16", "-pix_fmt", "yuv420p", "-movflags", "+faststart", mp4]
    subprocess.run(cmd, check=True)
    webp = os.path.join(tl.OUT, "neuron-0.2.0-teaser.webp")
    subprocess.run(["ffmpeg", "-y", "-loglevel", "error", "-framerate", str(tl.FPS), "-i", os.path.join(out, "c_%04d.png"),
                    "-vf", "scale=960:540:flags=lanczos", "-c:v", "libwebp", "-lossless", "0", "-q:v", "78",
                    "-compression_level", "6", "-loop", "0", webp], check=True)
    print("wrote", mp4, "and", webp, f"({os.path.getsize(webp) / 1048576:.2f} MiB)")


if __name__ == "__main__":
    main()
