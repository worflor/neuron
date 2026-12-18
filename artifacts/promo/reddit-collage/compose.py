# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""The Reddit collage: five 4:5 stills cut from real neuron frames, laid on a dark desk.

Inputs (all under PROMO_OUT, default D:/build-cache/promo/reddit):
  app/*.png            real app frames from shots.ps1 (the README harness, 2x)
  overlay/overlay_radial/frame_0009.png   the real radial overlay renderer
  kb-*.png             keyboard_still.py renders lit by the real pattern engine
  D:/build-cache/readme/wallpaper.png     the README backdrop (the owner's wallpaper)
Real data printed in the images: the 258 names in protocol/razer-*.toml, and a share link made by
`neuron share palette tidepool --link` (passed as LINK below).

    python compose.py            # writes out/neuron-reddit-1..5.png
"""
import math
import os
import random
import tomllib

from PIL import Image, ImageChops, ImageDraw, ImageFilter, ImageFont

ROOT = "C:/Users/Micha/Documents/Projects/neuron"
SRC = os.environ.get("PROMO_OUT", "D:/build-cache/promo/reddit")
OUT = os.path.join(SRC, "out")
WALLPAPER = "D:/build-cache/readme/wallpaper.png"
W, H = 1600, 2000
FONTS = f"{ROOT}/crates/neuron-app/ui/fonts"
EMOJI = "C:/Windows/Fonts/seguiemj.ttf"
ACCENT = (74, 242, 176)
INK = (232, 236, 241)
DIM = (93, 100, 111)
PAPER = (236, 232, 222)
PEN = (228, 222, 206)
PEN_DIM = (150, 146, 136)
PEN_ON_PAPER = (44, 46, 52)
MONICA = (184, 132, 255)
LINK = ("https://woflo.dev/neuron/share/#neuron-share:v1:TlNIUgEBAQCmAAAAhgAAADX8YnBkzKjVWjzg74vID3-cMvLwA7cKRDhxTcTVnlSV"
        "-ydhkU0dZIim_2jkbpmidz2MOw6DMBBEr2JtTQEEBYvOIvElohQWXgsr_slsighx9ywN3ei9mdlhqWg9wQRGuOoxWWjA5RoNs66Bj2cy"
        "wVZwofqNLFMmZMIdQSuKYAjFtnpH7Ir5hWx4sEMy8ayRt1hyDiyvj-kF7b2Tt55hKwc1Kg5dr-Q8cxilHp6n0q1-aA3v4_gD")


def font(size, weight="SemiBold"):
    return ImageFont.truetype(f"{FONTS}/CommonSans-{weight}.ttf", size)


def load(name):
    return Image.open(os.path.join(SRC, name)).convert("RGB")


# ── the desk ────────────────────────────────────────────────────────────────

def desk(seed, glow=None):
    """Near-black felt with a little warmth, a soft pool of light, grain and a vignette."""
    rnd = random.Random(seed)
    base = Image.new("RGB", (W, H), (11, 12, 14))
    light = Image.new("L", (W, H), 0)
    d = ImageDraw.Draw(light)
    cx, cy = W * 0.5 + rnd.uniform(-120, 120), H * 0.42
    d.ellipse((cx - 900, cy - 900, cx + 900, cy + 900), fill=40)
    light = light.filter(ImageFilter.GaussianBlur(320))
    base = Image.composite(Image.new("RGB", (W, H), (30, 30, 33)), base, light)
    if glow:
        gl = Image.new("L", (W, H), 0)
        x, y, r, a = glow[0]
        ImageDraw.Draw(gl).ellipse((x - r, y - r, x + r, y + r), fill=a)
        gl = gl.filter(ImageFilter.GaussianBlur(r * 0.55))
        base = Image.composite(Image.new("RGB", (W, H), glow[1]), base, gl)
    return base


def finish(img):
    """Grain and a vignette over the whole sheet, as one photograph of the desk."""
    noise = Image.effect_noise((W, H), 22).convert("L")
    noise = noise.point(lambda v: 128 + (v - 128) * 0.35)
    grain = Image.merge("RGB", (noise, noise, noise))
    img = ImageChops.overlay(img, grain)
    vig = Image.new("L", (W, H), 0)
    ImageDraw.Draw(vig).ellipse((-W * 0.25, -H * 0.2, W * 1.25, H * 1.2), fill=255)
    vig = vig.filter(ImageFilter.GaussianBlur(260))
    return Image.composite(img, Image.new("RGB", (W, H), (4, 5, 6)), vig)


# ── pieces ──────────────────────────────────────────────────────────────────

def rounded(img, radius, outline=None):
    mask = Image.new("L", img.size, 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, img.width - 1, img.height - 1), radius, fill=255)
    out = img.convert("RGBA")
    out.putalpha(mask)
    if outline:
        ImageDraw.Draw(out).rounded_rectangle((0, 0, img.width - 1, img.height - 1), radius, outline=outline, width=2)
    return out


def card(img, box, width, radius=18):
    """A cut-out of a real frame, scaled to `width`, with neuron's own hairline round it."""
    piece = img.crop(box) if box else img
    piece = piece.resize((width, round(piece.height * width / piece.width)), Image.LANCZOS)
    return rounded(piece, radius, outline=(36, 40, 47, 255))


def paperize(img, seed=0):
    """Paper is never one flat colour: a little fibre noise and light falling off across it."""
    w, h = img.size
    fibre = Image.effect_noise((w, h), 30).convert("L").filter(ImageFilter.GaussianBlur(0.7))
    fall = Image.linear_gradient("L").resize((w, h))
    # 0.95 to 1.0 of the paper's own colour: lit from the top, a few percent of fibre
    shade = ImageChops.subtract(fall.point(lambda v: 255 - v * 10 // 255), fibre.point(lambda v: max(0, (v - 128) // 10 + 3)))
    rgb = ImageChops.multiply(img.convert("RGB"), Image.merge("RGB", (shade, shade, shade)))
    out = rgb.convert("RGBA")
    out.putalpha(img.getchannel("A"))
    return out


def print_photo(img, box, width, border=26, foot=26):
    """A photographic print: the frame on paper with a thin white border."""
    piece = img.crop(box)
    piece = piece.resize((width, round(piece.height * width / piece.width)), Image.LANCZOS)
    sheet = paperize(Image.new("RGBA", (piece.width + border * 2, piece.height + border + foot), PAPER + (255,)))
    sheet.paste(piece, (border, border))
    return rounded(sheet, 4)


def place(canvas, piece, x, y, angle=0.0, shadow=0.62, lift=22):
    """Lay a piece on the desk: rotated about its centre, with a soft shadow under it."""
    rot = piece.rotate(angle, resample=Image.BICUBIC, expand=True)
    alpha = rot.getchannel("A")
    pad = 90
    sh = Image.new("L", (rot.width + pad * 2, rot.height + pad * 2), 0)
    sh.paste(alpha, (pad, pad))
    soft = sh.filter(ImageFilter.GaussianBlur(26)).point(lambda v: int(v * shadow))
    contact = sh.filter(ImageFilter.GaussianBlur(4)).point(lambda v: int(v * 0.45))
    cx, cy = x - rot.width // 2, y - rot.height // 2
    canvas.paste((0, 0, 0), (cx - pad + lift // 3, cy - pad + lift), soft)
    canvas.paste((0, 0, 0), (cx - pad + 1, cy - pad + 3), contact)
    canvas.paste(rot, (cx, cy), rot)
    return (cx, cy, rot.width, rot.height)


def tape(canvas, x, y, length, angle, seed=0):
    """A strip of masking tape with torn ends."""
    rnd = random.Random(seed)
    h = 46
    strip = Image.new("RGBA", (length, h), (0, 0, 0, 0))
    top = [(i, rnd.uniform(0, 2)) for i in range(0, length + 1, 14)]
    right = [(length - rnd.uniform(0, 7), j) for j in range(0, h + 1, 5)]
    bottom = [(i, h - rnd.uniform(0, 2)) for i in range(length, -1, -14)]
    left = [(rnd.uniform(0, 7), j) for j in range(h, -1, -5)]
    pts = top + right + bottom + left
    d = ImageDraw.Draw(strip)
    d.polygon(pts, fill=(222, 212, 186, 128))
    # a brighter edge where it catches the light
    d.line((8, 2, length - 8, 2), fill=(246, 240, 222, 150), width=2)
    noise = Image.effect_noise((length, h), 18).convert("L").point(lambda v: 128 + (v - 128) // 3)
    strip.putalpha(ImageChops.multiply(strip.getchannel("A"), noise.point(lambda v: min(255, v + 110))))
    rot = strip.rotate(angle, resample=Image.BICUBIC, expand=True)
    canvas.paste(rot, (int(x - rot.width / 2), int(y - rot.height / 2)), rot)


def screen(canvas, light, x, y, scale=1.0, floor=26):
    """Lay light over the desk (an overlay frame rendered on near-black), adding only what glows."""
    if scale != 1.0:
        light = light.resize((round(light.width * scale), round(light.height * scale)), Image.LANCZOS)
    lifted = light.point(lambda v: max(0, v - floor) * 255 // (255 - floor))
    region = canvas.crop((x, y, x + lifted.width, y + lifted.height))
    canvas.paste(ImageChops.screen(region, lifted), (x, y))


def text(canvas, xy, s, size, fill=INK, weight="SemiBold", track=0.0, anchor="la"):
    d = ImageDraw.Draw(canvas)
    f = font(size, weight)
    if not track:
        d.text(xy, s, font=f, fill=fill, anchor=anchor)
        return d.textbbox(xy, s, font=f, anchor=anchor)
    x, y = xy
    for ch in s:
        d.text((x, y), ch, font=f, fill=fill, anchor=anchor)
        x += f.getlength(ch) + track
    return (xy[0], y, x, y + size)


def note(s, size=40, pad=(34, 26), weight="SemiBold", emoji=None):
    """A small paper note."""
    f = font(size, weight)
    w = int(f.getlength(s)) + pad[0] * 2 + (int(size * 1.25) if emoji else 0)
    h = int(size * 1.45) + pad[1] * 2
    n = paperize(Image.new("RGBA", (w, h), PAPER + (255,)))
    d = ImageDraw.Draw(n)
    d.text((pad[0], h / 2), s, font=f, fill=(26, 27, 30), anchor="lm")
    if emoji:
        ef = ImageFont.truetype(EMOJI, size)
        d.text((pad[0] + f.getlength(s) + size * 0.25, h / 2), emoji, font=ef, embedded_color=True, anchor="lm")
    return rounded(n, 3)


def arrow(canvas, points, colour=PAPER, width=5):
    """A hand-drawn arrow along a quadratic curve through three points."""
    (x0, y0), (cx, cy), (x1, y1) = points
    d = ImageDraw.Draw(canvas)
    pts = []
    for i in range(41):
        t = i / 40
        x = (1 - t) ** 2 * x0 + 2 * (1 - t) * t * cx + t * t * x1
        y = (1 - t) ** 2 * y0 + 2 * (1 - t) * t * cy + t * t * y1
        pts.append((x, y))
    d.line(pts, fill=colour, width=width, joint="curve")
    for p in (pts[0], pts[-1]):
        d.ellipse((p[0] - width / 2, p[1] - width / 2, p[0] + width / 2, p[1] + width / 2), fill=colour)
    ang = math.atan2(pts[-1][1] - pts[-4][1], pts[-1][0] - pts[-4][0])
    for da in (2.6, -2.6):
        hx = x1 + 30 * math.cos(ang + da)
        hy = y1 + 30 * math.sin(ang + da)
        d.line((x1, y1, hx, hy), fill=colour, width=width)
        d.ellipse((hx - width / 2, hy - width / 2, hx + width / 2, hy + width / 2), fill=colour)


def onto(size, point, at, angle):
    """Where a point of a piece lands on the desk once `place` has rotated it about its centre."""
    px, py = point[0] - size[0] / 2, point[1] - size[1] / 2
    a = math.radians(angle)
    return (at[0] + px * math.cos(a) + py * math.sin(a), at[1] - px * math.sin(a) + py * math.cos(a))


def aside(canvas, xy, line, small=None, anchor="lm"):
    """The one voice across the set: a line in pen on the desk, and maybe a smaller one under it."""
    text(canvas, xy, line, 36, fill=PEN, anchor=anchor)
    if small:
        text(canvas, (xy[0], xy[1] + 46), small, 28, fill=PEN_DIM, anchor=anchor)


def rich(canvas, xy, parts, align="l"):
    """One baseline of mixed runs: (text, size, fill, weight). Emphasis by weight and colour, sparingly."""
    d = ImageDraw.Draw(canvas)
    runs = [(t, font(sz, w), fill) for t, sz, fill, w in parts]
    width = sum(f.getlength(t) for t, f, _ in runs)
    x = xy[0] - {"l": 0, "m": width / 2, "r": width}[align]
    for t, f, fill in runs:
        d.text((x, xy[1]), t, font=f, fill=fill, anchor="ls")
        x += f.getlength(t)


def thread(canvas, n, line, small=None):
    """The step this image is in the thread, top left: its number, what it shows, maybe one more line."""
    text(canvas, (70, 84), f"{n}/5", 34, fill=PEN_DIM, anchor="ls")
    x = 70 + font(34).getlength(f"{n}/5") + 20
    text(canvas, (x, 84), line, 48, fill=PEN, weight="Bold", anchor="ls")
    if isinstance(small, list):
        rich(canvas, (x, 132), small)
    elif small:
        text(canvas, (x, 132), small, 30, fill=PEN_DIM, anchor="ls")


def caption(photo, s, foot, x=None, anchor="mm"):
    """Pen on a print's bottom border."""
    d = ImageDraw.Draw(photo)
    d.text((photo.width / 2 if x is None else x, photo.height - foot / 2 - 4), s, font=font(36), fill=PEN_ON_PAPER, anchor=anchor)


def ring(canvas, centre, rx, ry, angle, colour=PAPER, width=5, seed=0):
    """A loose hand-drawn ring: a little more than one turn, its radius wandering."""
    rnd = random.Random(seed)
    a0 = rnd.uniform(0, math.tau)
    tilt = math.radians(-angle)
    pts = []
    for i in range(121):
        t = a0 + i / 120 * math.tau * 1.12
        wob = 1 + 0.04 * math.sin(t * 2.3 + 1) + i / 120 * 0.06
        x, y = rx * wob * math.cos(t), ry * wob * math.sin(t)
        pts.append((centre[0] + x * math.cos(tilt) - y * math.sin(tilt), centre[1] + x * math.sin(tilt) + y * math.cos(tilt)))
    d = ImageDraw.Draw(canvas)
    d.line(pts, fill=colour, width=width, joint="curve")
    for p in (pts[0], pts[-1]):
        d.ellipse((p[0] - width / 2, p[1] - width / 2, p[0] + width / 2, p[1] + width / 2), fill=colour)


def signature(canvas, shade=False):
    """neuron's mark in the corner: the word and its accent full stop; `shade` darkens the desk
    under it where something busy runs beneath."""
    f = font(46, "Bold")
    x, y = 70, H - 92
    if shade:
        s = Image.new("L", (W, H), 0)
        ImageDraw.Draw(s).rounded_rectangle((x - 40, y - 70, x + 260, y + 34), 40, fill=235)
        canvas.paste((9, 10, 12), (0, 0), s.filter(ImageFilter.GaussianBlur(24)))
    ImageDraw.Draw(canvas).text((x, y), "neuron", font=f, fill=INK, anchor="ls")
    dx = f.getlength("neuron") + 3
    ImageDraw.Draw(canvas).text((x + dx, y), ".", font=f, fill=ACCENT, anchor="ls")


# Catalog tiles from a tall render of the lighting page (shots.ps1's `lighting-tall`), cut at their
# own borders: Fire and Cascade from the clock effects, Ripple from the keys row, Ambient from live data.
CATALOG_TILES = [(469, 1469, 875, 1809), (1318, 2242, 1724, 2582), (893, 3015, 1300, 3354), (893, 1469, 1300, 1809)]


def catalog_pick():
    """Four real catalog tiles side by side, spaced as the catalog spaces them."""
    page = load("app/lighting-tall.png")
    tiles = [page.crop(b) for b in CATALOG_TILES]
    gap, pad = 18, 14
    w = sum(t.width for t in tiles) + gap * (len(tiles) - 1) + pad * 2
    h = max(t.height for t in tiles) + pad * 2
    strip = Image.new("RGB", (w, h), (4, 5, 6))
    x = pad
    for t in tiles:
        strip.paste(t, (x, pad))
        x += t.width + gap
    return strip


# ── the five images ─────────────────────────────────────────────────────────

def one():
    """neuron, all of it: the board lit by Tidepool, the lighting page, the radial, hello."""
    dy = 60
    c = desk(1, glow=((760, 980 + dy, 640, 64), (18, 84, 104)))
    thread(c, 1, "this is neuron", [("it runs your Razer gear. ", 30, PEN_DIM, "SemiBold"),
                                     ("Synapse not required", 34, ACCENT, "Bold")])
    radial = Image.open(os.path.join(SRC, "overlay/overlay_radial/frame_0009.png")).convert("RGB")
    radial = Image.blend(radial, radial.convert("L").convert("RGB"), 0.6)
    screen(c, radial.crop((250, 250, 650, 650)), 40, 70 + dy, scale=1.45)

    wall = Image.open(WALLPAPER).convert("RGB")
    post = print_photo(wall, (780, 0, 3524, 1599), 700, border=18, foot=62)
    caption(post, "creative director", 62)
    place(c, post, 1110, 320 + dy, angle=5.5)
    tape(c, 1060, 72 + dy, 200, -6, seed=3)

    kb = load("kb-tidepool.png")
    foot = 70
    photo = print_photo(kb, (int(kb.width * 0.02), int(kb.height * 0.26), int(kb.width * 0.98), int(kb.height * 0.86)), 1300, foot=foot)
    caption(photo, "neuron does the lights", foot, x=photo.width - 36, anchor="rm")
    place(c, photo, 790, 950 + dy, angle=-2.6)
    tape(c, 150, 720 + dy, 200, -40, seed=5)

    hi = note("hi", 50, emoji="\U0001F63C")
    place(c, hi, 1290, 660 + dy, angle=-8, shadow=0.5, lift=10)

    app = load("app/lighting.png")
    board = card(app, (520, 236, 1960, 832), 900, radius=18)
    place(c, board, 560, 1440 + dy, angle=1.8)
    tiles = card(catalog_pick(), None, 980, radius=18)
    place(c, tiles, 930, 1680 + dy, angle=-1.4)
    tape(c, 1360, 1480 + dy, 170, 38, seed=8)

    aside(c, (508, 504 + dy), "hold a button,")
    aside(c, (508, 546 + dy), "flick to pick")
    aside(c, (1050, 1360 + dy), "the app", "pick a look, watch every key live")
    arrow(c, ((1040, 1340 + dy), (990, 1310 + dy), (960, 1356 + dy)), colour=PEN, width=4)

    text(c, (W - 70, H - 92), "free · local · no account", 34, fill=(150, 156, 166), anchor="rs")
    signature(c)
    return finish(c)


def two():
    """It learns your hardware: every Razer id it has protocol data for, and the device page."""
    c = desk(2, glow=((420, 380, 520, 50), (16, 70, 56)))
    names = []
    for f, k in (("razer-keyboards.toml", "keyboard"), ("razer-mice.toml", "mouse")):
        names += [(e["pid"], e["name"]) for e in tomllib.load(open(f"{ROOT}/crates/neuron-core/protocol/{f}", "rb"))[k]]
    names.sort(key=lambda p: p[1].lower())
    mine = {0x0221, 0x00A8}

    sw, sh = 1500, 1380
    sheet = Image.new("RGBA", (sw, sh), (17, 18, 21, 255))
    d = ImageDraw.Draw(sheet)
    f, fp = font(16), font(14)
    cols = 4
    rows = math.ceil(len(names) / cols)
    colw, top, step = (sw - 90) / cols, 48, (sh - 96) / rows
    marks = []
    for i, (pid, name) in enumerate(names):
        col, row = divmod(i, rows)
        x, y = 46 + col * colw, top + row * step
        hit = pid in mine
        d.text((x, y + 1), f"{pid:04x}", font=fp, fill=ACCENT if hit else (48, 53, 61))
        label = name.lower()
        while f.getlength(label) > colw - 64:
            label = label[:-2] + "…"
        d.text((x + 46, y), label, font=f, fill=INK if hit else (72, 78, 88))
        if hit:
            marks.append((x + 46 + f.getlength(label) + 12, y + 9))
    for mx, my in marks:
        d.text((mx, my), "\u2190 mine", font=font(16), fill=ACCENT, anchor="lm")
    sheet = rounded(sheet, 8, outline=(32, 35, 41, 255))
    place(c, sheet, W // 2 + 30, 1290, angle=-1.6, shadow=0.75)

    text(c, (70, 470), "258", 440, fill=INK, weight="Bold", anchor="ls")
    text(c, (86, 540), "razer device ids it has notes on", 40, fill=(165, 171, 181), anchor="ls")

    for label, x, y, a in (("logitech", 1240, 210, 5), ("qmk", 1360, 360, -6)):
        n = note(label, 40)
        place(c, n, x, y, angle=a, shadow=0.55, lift=10)
    rich(c, (1300, 470), [("both experimental. ", 28, PEN_DIM, "SemiBold"), ("be gentle", 28, PEN, "Bold")], align="m")
    aside(c, (1110, 216), "not only Razer", anchor="rm")
    aside(c, (880, 594), "wow, that's a lot")
    arrow(c, ((1186, 600), (1236, 598), (1240, 634)), colour=PEN, width=4)

    dev = load("app/device.png")
    rowscard = card(dev, (36, 228, 1572, 800), 960, radius=16)
    place(c, rowscard, 990, 1700, angle=2.0)
    tape(c, 570, 1480, 180, -26, seed=11)
    # the label sits over the dim list, so the desk is darkened under it first
    s = Image.new("L", (W, H), 0)
    ImageDraw.Draw(s).rounded_rectangle((1066, 1402, 1534, 1504), 34, fill=255)
    c.paste((15, 16, 19), (0, 0), s.filter(ImageFilter.GaussianBlur(10)))
    aside(c, (1480, 1454), "read straight off your gear", anchor="rm")
    thread(c, 2, "it already knows a lot of hardware")
    signature(c, shade=True)
    return finish(c)


def three():
    """Looks travel: a link, a friend's look arriving, and the board it lights."""
    c = desk(3, glow=((780, 1250, 720, 80), (70, 30, 104)))
    thread(c, 3, "send your lighting to a friend as a link")
    share = load("app/share.png")
    arrive = card(share, (40, 975, 1730, 1340), 1260, radius=18)
    place(c, arrive, 790, 330, angle=-2.2)
    tape(c, 190, 190, 170, -34, seed=21)
    tape(c, 1400, 200, 170, 30, seed=22)

    pal = load("app/share-palette.png")
    palette = card(pal, (40, 975, 1730, 1295), 1000, radius=16)
    place(c, palette, 1000, 690, angle=3.2)
    aside(c, (170, 548), "what your friend sees", "try it, or keep it")
    arrow(c, ((494, 528), (600, 506), (636, 474)), colour=PEN, width=4)
    aside(c, (150, 760), "or just their colours")
    arrow(c, ((300, 790), (360, 850), (500, 790)), colour=PEN, width=4)

    # one board, two looks: Tidepool as it was, and Tidepool wearing Jun's palette from the card above
    kb = load("kb-split.png")
    foot = 104
    photo = print_photo(kb, (int(kb.width * 0.06), int(kb.height * 0.27), int(kb.width * 0.94), int(kb.height * 0.67)), 1300, foot=foot)
    d = ImageDraw.Draw(photo)
    fy = photo.height - foot / 2 - 4
    # the seam is the board's centre, which the camera looks straight at
    d.text((photo.width * 0.5 - 40, fy), "← old", font=font(40), fill=PEN_ON_PAPER, anchor="rm")
    d.text((photo.width * 0.5 + 40, fy), "shared →", font=font(40), fill=PEN_ON_PAPER, anchor="lm")
    d.line((photo.width / 2, fy - 22, photo.width / 2, fy + 22), fill=PEN_ON_PAPER, width=3)
    place(c, photo, 790, 1220, angle=-2.0)

    strip_h = 78
    f = font(30)
    strip = Image.new("RGBA", (2900, strip_h), PAPER + (255,))
    ImageDraw.Draw(strip).text((48, strip_h / 2), LINK, font=f, fill=(38, 40, 44), anchor="lm")
    strip = paperize(strip)
    place(c, strip, 1490, 1730, angle=-4.0, shadow=0.6, lift=12)
    # the link carries the whole look, so it is long; the strip runs off the page to say so
    arrow(c, ((1150, 1872), (1470, 1905), (1548, 1806)), colour=PEN, width=4)
    aside(c, (1128, 1872), "it keeps going.", "the whole look is in the link", anchor="rm")
    text(c, (1128, 1956), "opens in a browser too, no install", 28, fill=ACCENT, anchor="rm")
    signature(c)
    return finish(c)


def four():
    """When it doesn't work: the check, the report, and a thank you."""
    c = desk(4, glow=((760, 760, 640, 60), (20, 70, 60)))
    thread(c, 4, "and a device it's never met", [("it pokes at it until it learns it", 30, PEN_DIM, "SemiBold"),
                                                  ("   (demo readouts)", 26, (112, 109, 102), "SemiBold")])
    chk = load("app/check.png")
    rest = load("app/check-rest.png")
    row = card(rest, (36, 222, 1100, 410), 980, radius=16)
    place(c, row, 650, 440, angle=2.4, shadow=0.6)
    tape(c, 1090, 310, 170, 34, seed=33)
    aside(c, (960, 250), "figuring this one out itself", anchor="rm")
    arrow(c, ((900, 280), (930, 340), (880, 410)), colour=PEN, width=4)

    crop = (36, 228, 1110, 820)
    width, angle, at = 1380, -1.6, (810, 1060)
    ui = card(chk, crop, width, radius=20)
    place(c, ui, *at, angle=angle)
    tape(c, 160, 700, 190, -32, seed=31)
    # the report key, in the frame's own pixels, ringed by hand
    k = width / (crop[2] - crop[0])
    x0, y0, x1, y1 = ((v - o) * k for v, o in zip((208, 572, 334, 632), (crop[0], crop[1], crop[0], crop[1])))
    size = (width, round((crop[3] - crop[1]) * k))
    centre = onto(size, ((x0 + x1) / 2, (y0 + y1) / 2), at, angle)
    ring(c, centre, (x1 - x0) / 2 + 24, (y1 - y0) / 2 + 12, angle)
    aside(c, (900, 966), "the check", "what answers, what doesn't")
    arrow(c, ((886, 972), (840, 990), (800, 972)), colour=PEN, width=4)
    aside(c, (150, 1620), "if something breaks", "it's early. it might")
    arrow(c, ((260, 1584), (215, 1400), (centre[0] - 80, centre[1] + 64)), colour=PEN, width=4)

    thanks = note("thank you  :)", 64)
    place(c, thanks, 1140, 1520, angle=4.5, shadow=0.6, lift=14)
    signature(c)
    return finish(c)


# Every release in CHANGELOG.md, with one or two of its things; the first stop is the first day of
# commits (its line is that day's commit subject), the last is the `unreleased` section.
STOPS = [
    ("first commit", "jun 21", ["a brain in a jar that only", "speaks trigger → action"]),
    ("0.1.0", "sep 19", ["beta mk1. no account, no cloud", "does what you tell it, then fricks off"]),
    ("0.1.1", "sep 20", ["a day later: the Windows beta", "please close Synapse first"]),
    ("0.1.2", "sep 26", ["sips less CPU sitting in the tray", "a safe mode that touches nothing"]),
    ("0.1.3", "sep 29", ["x-rays how a game lights your keys", "and puts its colours on any device"]),
    ("0.1.4", "oct 4", ["gamepads, and a CLI for everything"]),
    ("0.1.5", "oct 13", ["lighting in layers, with blend modes", "a gradient from real soap-film physics"]),
    ("0.1.6", "oct 16", ["ooo it's a ghost", "tagged, but i forgor to publish"]),
    ("0.1.7", "nov 8", ["i spent a release trying to break it", "BlackWidow V3/V4 X lighting fixes"]),
    ("0.1.8", "nov 14", ["Luma-T: embedded colour intelligence", "signed self-updates, with rollback"]),
    ("0.1.9", "nov 18", ["new devices learned on plug-in", "Logitech and QMK too, experimental"]),
    ("0.2.0", "dec 2", ["share a look as a link", "MORE bug fixes. i'm like a daily", "app update in here, but in bulk"]),
    ("0.2.1", "next", ["lots more hardening", "Common Sans, the font you're reading"]),
]
# the quieter releases are written a shade fainter; the quietest gets a look
QUIET = {"0.1.1", "0.1.2", "0.1.6"}
QUIETEST = "0.1.6"


def pen_path(canvas, pts, width=4, seed=0):
    """One continuous pen line through `pts`, rounded at the corners and wandering a little."""
    rnd = random.Random(seed)
    # chaikin corner cutting turns the polyline into a hand-drawn curve
    for _ in range(4):
        out = [pts[0]]
        for (x0, y0), (x1, y1) in zip(pts, pts[1:]):
            out += [(0.75 * x0 + 0.25 * x1, 0.75 * y0 + 0.25 * y1), (0.25 * x0 + 0.75 * x1, 0.25 * y0 + 0.75 * y1)]
        pts = out + [pts[-1]]
    dense = []
    for (x0, y0), (x1, y1) in zip(pts, pts[1:]):
        n = max(1, int(math.hypot(x1 - x0, y1 - y0) / 6))
        dense += [(x0 + (x1 - x0) * i / n, y0 + (y1 - y0) * i / n) for i in range(n)]
    dense.append(pts[-1])
    ph = rnd.uniform(0, math.tau)
    wob = [(x + 2.2 * math.sin(i / 37 + ph), y + 2.2 * math.cos(i / 53 + ph)) for i, (x, y) in enumerate(dense)]
    ImageDraw.Draw(canvas).line(wob, fill=PEN, width=width, joint="curve")
    return wob


def five():
    """Getting here: every release so far on one pen line, down the left, back up, down the right."""
    c = desk(5, glow=((800, 1000, 760, 50), (24, 62, 80)))
    thread(c, 5, "getting here", "from the first commit to now")
    top, bottom = 250, 1770
    lx, mx, rx = 110, 812, 1490
    left, right = STOPS[:7], STOPS[7:]
    wob = pen_path(c, [(lx, top - 40), (lx, bottom), (lx, 1810), (lx + 60, 1856), (mx - 60, 1856), (mx, 1810), (mx, bottom),
                       (mx + 24, 1300), (mx - 24, 700), (mx, 220), (mx + 70, 156), (rx - 70, 156), (rx, 200), (rx, 250),
                       (rx, 1830)], seed=5)
    # the line ends going down, so it ends in an arrowhead
    ex, ey = wob[-1]
    d = ImageDraw.Draw(c)
    for da in (0.55, -0.55):
        d.line((ex, ey, ex + 28 * math.sin(da), ey - 28 * math.cos(da)), fill=PEN, width=4)

    def stop(x, y, name, date, lines, side):
        hollow = date == "next"
        quiet = name in QUIET
        ink, ink_dim, ink_line = ((168, 164, 154), (112, 109, 102), (140, 136, 127)) if quiet else (PEN, PEN_DIM, (196, 191, 178))
        d.ellipse((x - 10, y - 10, x + 10, y + 10), fill=(16, 17, 20) if hollow else ink, outline=ink, width=4)
        tx, anchor = (x + 40, "l") if side == "l" else (x - 40, "r")
        f, fd = font(40, "Bold"), font(28)
        head = name if not date else f"{name}  "
        if side == "l":
            d.text((tx, y), name, font=f, fill=ink, anchor="lm")
            if date:
                d.text((tx + f.getlength(head), y + 2), date, font=fd, fill=ink_dim, anchor="lm")
        else:
            w = f.getlength(head) + (fd.getlength(date) if date else 0)
            d.text((tx - w, y), name, font=f, fill=ink, anchor="lm")
            if date:
                d.text((tx, y + 2), date, font=fd, fill=ink_dim, anchor="rm")
            if name == "0.2.0":
                d.text((tx - w - 18, y + 2), "you are here →", font=fd, fill=ACCENT, anchor="rm")
        for i, line in enumerate(lines):
            d.text((tx, y + 50 + i * 38), line, font=font(30), fill=ink_line, anchor=anchor + "m")
        if name == QUIETEST:
            # a flushed face beside the quietest one, pointing at it
            width_ = max(font(30).getlength(l) for l in lines)
            ex_, ey_ = tx - width_ - 150 if side == "r" else tx + width_ + 150, y + 66
            d.text((ex_, ey_), "😳", font=ImageFont.truetype(EMOJI, 46), embedded_color=True, anchor="mm")
            sx = ex_ + 38 if side == "r" else ex_ - 38
            ox = tx - width_ - 16 if side == "r" else tx + width_ + 16
            arrow(c, ((sx, ey_ + 4), ((sx + ox) / 2, ey_ + 26), (ox, ey_ - 4)), colour=PEN_DIM, width=3)

    for i, (name, date, lines) in enumerate(left):
        stop(lx, top + i * (bottom - top - 60) / (len(left) - 1), name, date, lines, "l")
    for i, (name, date, lines) in enumerate(right):
        stop(rx, top + 60 + i * (bottom - top - 80) / (len(right) - 1), name, date, lines, "r")

    # three small prints from the README's own media, laid over the line where it climbs back up
    media = f"{ROOT}/docs/media"
    for src, box, label, y, angle, seed in (
        ("release-v0.1.4-wildlife.webp", (40, 60, 1240, 690), "0.1.4 · wildlife", 760, 4.0, 51),
        ("picker-v2-suggest.webp", (40, 40, 740, 520), "0.1.8 · Luma-T", 1090, -3.5, 52),
        ("effect-fire-aurora.webp", (0, 0, 420, 236), "0.1.5 · gradients", 1640, 3.0, 53),
    ):
        img = Image.open(f"{media}/{src}").convert("RGB")
        foot = 50
        p = print_photo(img, box, 250, border=12, foot=foot)
        ImageDraw.Draw(p).text((p.width / 2, p.height - foot / 2 - 2), label, font=font(24), fill=PEN_ON_PAPER, anchor="mm")
        place(c, p, mx, y, angle=angle, shadow=0.6, lift=12)
        tape(c, mx + 4, y - p.height / 2 + 4, 110, angle * 3 - 8, seed=seed)

    # the first commit, before anyone else was here: just monica, and her picture if PROMO_OUT has one
    text(c, (560, 304), "just me...", 32, fill=MONICA, anchor="lm")
    text(c, (560, 344), "and monica", 32, fill=MONICA, anchor="lm")
    arrow(c, ((552, 310), (520, 330), (496, 316)), colour=MONICA, width=3)
    stare = os.path.join(SRC, "monica.png")
    if os.path.exists(stare):
        img = Image.open(stare).convert("RGBA")
        img = img.resize((round(img.width * 140 / img.height), 140), Image.LANCZOS)
        place(c, img, 700, 206, angle=-5, shadow=0.45, lift=8)
    signature(c)
    return finish(c)


if __name__ == "__main__":
    os.makedirs(OUT, exist_ok=True)
    one().save(os.path.join(OUT, "neuron-reddit-1.png"))
    two().save(os.path.join(OUT, "neuron-reddit-2.png"))
    three().save(os.path.join(OUT, "neuron-reddit-3.png"))
    four().save(os.path.join(OUT, "neuron-reddit-4.png"))
    five().save(os.path.join(OUT, "neuron-reddit-5.png"))
    print("written to", OUT)
