# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""Set the teaser's type over the rendered frames, then cut the MP4 (with the score) and the WebP.

    python compose.py

Reads render/teaser_####.png, codes.json and music.wav from PROMO_OUT; writes composed/, then
neuron-0.2.0-teaser.mp4 (1920x1080, sound) and neuron-0.2.0-teaser.webp (960x540 at 15 fps, looping, silent,
for the patch notes).

The type is signage in the room: every line is on screen in every frame, so the loop has nothing to
pop. What moves is the room's light. The ribbon at the foot runs the real share code of the look on
screen (gen_codes.py) and, on every cut, flips from the last look's code to the next one's: the
"looks travel." above it, shown rather than said.

The room is after closing: the version is a sign whose "2.0" burns and whose "0." is a dead tube
that only strikes on timeline.FLICKER, so the lockup mostly reads "neuron 2.0". The supply sags
while it tries and nearly fails in each cut's brownout, and grade() and finish() put grain,
halation and a sick fluorescent lift on the room.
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
TAG_FACE = face(50, 400)
MARK_FACE = face(64, 700)


def line(img, xy, text, font, fill, alpha=1.0):
    """A line of type on the baseline at `xy`."""
    ImageDraw.Draw(img).text((round(xy[0]), round(xy[1])), text, font=font, fill=fill + (round(255 * alpha),), anchor="ls")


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
    """The supply under the sign: it browns out while the dead tube tries to strike, and nearly
    fails in a cut's brownout."""
    return 1.0 - 0.24 * tl.tube(now) - tl.DIP * tl.brownout(now)


def shimmer(now, depth=0.035):
    """A steady tube is never quite steady: a small per-frame wobble, the same every loop."""
    i = round(now * tl.FPS)
    return 1.0 - depth * (((i * 2654435761) >> 7) % 997) / 997.0


def lockup(img, now):
    """The name, and the version as a sign whose 0 crosses the name's last n. The "2.0" burns; the
    "0." is a dead tube that only strikes on `timeline.FLICKER`, so most of the time the lockup reads
    "neuron 2.0". When it does strike, the shared stroke runs white into mint."""
    x, y = X - 6, 452
    vx = x + WORD_FACE.getlength("neuro") + WORD_FACE.getlength("n") * 0.5   # the 0 takes the n's right half
    asc, desc = WORD_FACE.getmetrics()
    band = Image.new("RGBA", (W, asc + desc + 320), (0, 0, 0, 0))   # room for the halo on every side
    top = y - asc - 160
    by = y - top
    power = sag(now)
    lit = tl.tube(now)

    def sign(text, at, fill, **kw):
        layer = Image.new("RGBA", band.size, (0, 0, 0, 0))
        ImageDraw.Draw(layer).text((round(at), by), text, font=WORD_FACE, fill=fill + (255,), anchor="ls", **kw)
        return layer

    # the name: backlit letters, steady but on the same supply
    name = sign("neuron", x, TEXT)
    name_k = power * shimmer(now, 0.02)
    dead = sign("0.", vx, TUBE_DEAD, stroke_width=2, stroke_fill=TUBE_EDGE + (255,))
    burning = sign("2.0", vx + WORD_FACE.getlength("0."), TUBE_LIT)
    two_k = power * shimmer(now)
    halos = [scaled_alpha(glow(name, (255, 244, 226), ((6, 0.22), (24, 0.1))), name_k),
             scaled_alpha(glow(burning, LIVE), two_k)]
    tubes = [scaled_alpha(burning, 0.82 + 0.18 * two_k)]
    if lit > 0.0:
        struck = sign("0.", vx, TUBE_LIT)
        # a weak strike lights the gas unevenly: more halo than core
        halos.append(scaled_alpha(glow(struck, LIVE), lit))
        tubes.append(scaled_alpha(struck, lit * lit))
    for layer in halos + [dead, scaled_alpha(name, 0.9 + 0.1 * name_k)] + tubes:
        band.alpha_composite(layer)
    if lit > 0.0:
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
    img.alpha_composite(band, (0, top))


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


def cut_at(now):
    """(index of the cut on screen, seconds since it began)."""
    idx = 0
    for i, (t, _) in enumerate(tl.CUTS):
        if now >= t:
            idx = i
    return idx, now - tl.CUTS[idx][0]


RIBBON_SCALE = 4             # the ribbon is drawn this many times over, then scaled down: smooth subpixel scroll
RIBBON_SPEED = 24.0          # px a second
RIBBON_EDGE = 48.0           # how softly each code meets the light that wipes one into the next
RIBBON_WIPE = 1.4            # seconds the wipe takes, from the cut
_STRIPS = {}


def _ribbon_font():
    return ImageFont.truetype(f"{FONTS}/CascadiaMono.ttf", 24 * RIBBON_SCALE)


def _ribbon_unit(body):
    """One repeat of a code's body: padded to the longest code, so every look scrolls the same."""
    longest = max(len(c) for c in CODES.values()) - len("neuron-share:v1:")
    return body.ljust(longest) + " " * 6


def _ribbon_period():
    return _ribbon_font().getlength(_ribbon_unit("")) / RIBBON_SCALE


def _ribbon_strip(body, colour):
    """`body` repeated, drawn as one line in a single pass so its glyphs keep their spacing."""
    key = (body, colour)
    if key not in _STRIPS:
        s = RIBBON_SCALE
        unit = _ribbon_unit(body)
        reps = int(W / _ribbon_period()) + 3
        strip = Image.new("RGBA", (int((reps * _ribbon_period() + 8) * s), 40 * s), (0, 0, 0, 0))
        ImageDraw.Draw(strip).text((0, 30 * s), unit * reps, font=_ribbon_font(), fill=colour + (255,), anchor="ls")
        _STRIPS[key] = strip
    return _STRIPS[key]


def ribbon(img, now):
    """The share code of the look on screen, running left along the foot of the frame. Each look's code
    starts from its beginning on its cut, behind a soft light that wipes left to right while the last
    look's code drifts on ahead of it; so every cut starts the scroll afresh and the loop closes."""
    idx, since = cut_at(now)
    prefix = "neuron-share:v1:"
    body = CODES[tl.CUTS[idx][1]][len(prefix):]
    old = CODES[tl.CUTS[idx - 1][1]][len(prefix):]   # idx 0 wraps to the last cut: the loop's seam
    y = H - 54
    d = ImageDraw.Draw(img)
    d.text((X, y), prefix, font=MONO, fill=LIVE + (230,), anchor="ls")
    left = int(X + MONO.getlength(prefix) + 6)
    width = W - X - left
    held = (tl.CUTS[idx][0] - tl.CUTS[idx - 1][0]) % tl.DURATION   # how long the last look was up

    def window(body, colour, seconds):
        at = round(RIBBON_SPEED * seconds * RIBBON_SCALE)
        strip = _ribbon_strip(body, colour)
        return strip.crop((at, 0, at + width * RIBBON_SCALE, 40 * RIBBON_SCALE)).resize((width, 40), Image.LANCZOS)

    xs = np.arange(width, dtype=np.float32)
    t = min(1.0, since / RIBBON_WIPE)
    eased = t * t * (3 - 2 * t)
    front = -4 * RIBBON_EDGE + eased * (width + 8 * RIBBON_EDGE)
    # the old code gives way just ahead of the light and the new one is written just behind it, so the
    # two never overlap; the newest glyphs are briefly brighter
    old_share = np.clip((xs - front - 0.5 * RIBBON_EDGE) / RIBBON_EDGE, 0.0, 1.0)
    new_share = np.clip((front - 0.5 * RIBBON_EDGE - xs) / RIBBON_EDGE, 0.0, 1.0)
    glow_k = np.exp(-((xs - front + 2.0 * RIBBON_EDGE) / (1.6 * RIBBON_EDGE)) ** 2) * new_share * 0.8
    # fade in from the prefix and out at the right margin
    fade = np.clip(xs / 60.0, 0.0, 1.0) * np.clip((width - xs) / 260.0, 0.0, 1.0)

    def alpha(layer, k):
        a = np.asarray(layer.getchannel("A"), dtype=np.float32) * (k * fade)[None, :]
        layer.putalpha(Image.fromarray(np.clip(a, 0, 255).astype(np.uint8)))
        return layer

    strip = Image.new("RGBA", (width, 40), (0, 0, 0, 0))
    if t < 1.0:
        strip.alpha_composite(alpha(window(old, MID, held + since), old_share))
    strip.alpha_composite(alpha(window(body, MID, since), new_share if t < 1.0 else np.ones_like(xs)))
    if t < 1.0:
        strip.alpha_composite(alpha(window(body, TEXT, since), glow_k))
    img.alpha_composite(strip, (left, y - 30))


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

    lockup(img, now)
    line(img, (X, 548), "looks travel.", LINE_FACE, MID)
    line(img, (X, 840), "sharing, compatibility, bug fixes.", TAG_FACE, MID)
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
    # every other frame, at 15 fps: an animated WebP stores each frame whole, so its size goes with the count
    subprocess.run(["ffmpeg", "-y", "-loglevel", "error", "-framerate", str(tl.FPS), "-i", os.path.join(out, "c_%04d.png"),
                    "-vf", f"select=not(mod(n\\,{tl.WEBP_STEP})),setpts=N/({tl.FPS // tl.WEBP_STEP}*TB),scale=960:540:flags=lanczos",
                    "-r", str(tl.FPS // tl.WEBP_STEP), "-c:v", "libwebp", "-lossless", "0", "-q:v", "78",
                    "-compression_level", "6", "-loop", "0", webp], check=True)
    print("wrote", mp4, "and", webp, f"({os.path.getsize(webp) / 1048576:.2f} MiB)")


if __name__ == "__main__":
    main()
