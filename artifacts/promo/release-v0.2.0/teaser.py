# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""The 0.2.0 teaser's picture: a quick push along the keyboard fixture, lit by Neuron's own frames.

Run through the showcase harness's bpy runner, which supplies the keyboard fixture:

    python .local/showcase/tools/run_bpy.py --script artifacts/promo/release-v0.2.0/teaser.py \
        --frames <teaser-frames.json> --output D:/build-cache/promo/release-v0.2.0/render

Same staging as the Tidepool cinematic (fixture floor and lights, shallow focus, a soft glow). The
camera drifts on a closed path and kicks in a little on every cut, so the last frame flows into the
first and the clip loops without a seam. Every LED colour is the frame file's RGB, unchanged.
"""
import argparse
import json
import math
import os
import sys

import bpy
from mathutils import Vector

SHOWCASE_TOOLS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", ".local", "showcase", "tools")
sys.path.insert(0, os.path.abspath(SHOWCASE_TOOLS))
import render_showcase as fixture  # noqa: E402


def arguments():
    argv = sys.argv[sys.argv.index("--") + 1:] if "--" in sys.argv else []
    p = argparse.ArgumentParser()
    p.add_argument("--frames", required=True)
    p.add_argument("--output", required=True)
    p.add_argument("--samples", type=int, default=32)
    p.add_argument("--width", type=int, default=1920)
    p.add_argument("--scale", type=float, default=1.0)
    p.add_argument("--only", default="", help="comma-separated frame indices to render")
    p.add_argument("--led-power", type=float, default=3.4, help="fixture optical output; never changes the RGB")
    p.add_argument("--resume", action="store_true")
    return p.parse_args(argv)


def kick(seconds, cuts, period):
    """A slow lean in after each cut, swelling over about half a second and easing off; periodic
    over the loop."""
    total = 0.0
    for c in cuts:
        dt = (seconds - c) % period
        total += (dt / 0.55) * math.exp(1.0 - dt / 0.55)
    return total


def main():
    args = arguments()
    data = json.load(open(args.frames, encoding="utf-8"))
    os.makedirs(args.output, exist_ok=True)
    fixture.clear_scene()
    scene = bpy.context.scene
    scene["showcase_led_power"] = args.led_power
    scene["showcase_camera"] = "hero"
    scene["showcase_upper_transmission"] = 0.10
    keys, _ = fixture.build_keyboard(scene, data)
    fixture.configure_scene(scene, data["fps"], args.output, args.samples, round(args.width * args.scale), "OPTIX")

    points = [key["object"].matrix_world @ Vector(c) for key in keys for c in key["object"].bound_box]
    lo = Vector((min(p.x for p in points), min(p.y for p in points), min(p.z for p in points)))
    hi = Vector((max(p.x for p in points), max(p.y for p in points), max(p.z for p in points)))
    centre, width = (lo + hi) / 2, hi.x - lo.x

    cam_data = bpy.data.cameras.new("Teaser")
    cam_data.lens = 42
    cam_data.dof.use_dof = True
    cam_data.dof.aperture_fstop = 3.2
    camera = bpy.data.objects.new("Teaser camera", cam_data)
    scene.collection.objects.link(camera)
    scene.camera = camera
    focus = bpy.data.objects.new("Focus", None)
    scene.collection.objects.link(focus)
    cam_data.dof.focus_object = focus
    # a three-quarter view with the left of the frame dark for the type, drifting on an ellipse
    # that closes after exactly one loop
    base_eye = centre + Vector((-width * 0.10, -width * 1.30, width * 0.70))
    base_look = centre + Vector((-width * 0.46, width * 0.02, 0.0))
    fps = data["fps"]
    period = len(data["frames"]) / fps
    cuts = [c["t"] for c in data.get("cuts", [{"t": 0.0}])]

    def place(i, n):
        t = i / fps
        a = 2 * math.pi * t / period
        drift = Vector((math.sin(a) * width * 0.10, math.cos(a) * width * 0.05, math.sin(2 * a) * width * 0.02))
        push = kick(t, cuts, period)
        eye = base_eye + drift
        look = base_look + Vector((math.sin(a) * width * 0.03, 0.0, 0.0))
        eye = eye.lerp(look, 0.022 * push)
        camera.location = eye
        camera.rotation_euler = (look - eye).to_track_quat("-Z", "Y").to_euler()
        focus.location = look

    scene.use_nodes = True
    tree = scene.node_tree
    tree.nodes.clear()
    layers = tree.nodes.new("CompositorNodeRLayers")
    glare = tree.nodes.new("CompositorNodeGlare")
    glare.glare_type = "FOG_GLOW"
    glare.quality = "HIGH"
    glare.threshold = 0.35
    glare.size = 7
    glare.mix = -0.5
    out = tree.nodes.new("CompositorNodeComposite")
    tree.links.new(layers.outputs["Image"], glare.inputs["Image"])
    tree.links.new(glare.outputs["Image"], out.inputs["Image"])
    scene.view_settings.view_transform = "AgX"
    scene.view_settings.look = "AgX - Medium High Contrast"

    total = len(data["frames"])
    frames = [int(x) for x in args.only.split(",")] if args.only else list(range(total))

    def paint(index):
        cells = data["frames"][index]["rgb"]
        for key in keys:
            color = tuple(fixture.srgb_to_linear(c) for c in cells[key["index"]]) + (1.0,)
            key["gap_object"].color = color
            key["object"].color = color
            if key["text"] is not None:
                key["text"].color = color

    for i in frames:
        path = os.path.join(args.output, f"teaser_{i:04d}.png")
        if args.resume and os.path.exists(path):
            continue
        paint(i)
        place(i, total)
        scene.render.filepath = path
        bpy.ops.render.render(write_still=True)
        print(f"frame {i} -> {path}", flush=True)


if __name__ == "__main__":
    main()
