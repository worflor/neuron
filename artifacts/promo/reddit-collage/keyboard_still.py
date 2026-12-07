# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
"""One still of the keyboard fixture lit by a frame from make_frames.py, for the collage.

    python .local/showcase/tools/run_bpy.py --script artifacts/promo/reddit-collage/keyboard_still.py \
        --frames D:/build-cache/promo/reddit/aurora-frame.json --output D:/build-cache/promo/reddit/kb-aurora.png

The board, its key map, materials and studio come from `.local/showcase/tools/render_showcase.py`;
every LED colour is the frame's RGB, unchanged. With --right-frames, keys right of the board's
centre take their colour from that second frame instead. Staging only: a perspective camera with shallow
focus and a soft glow.
"""
import argparse
import json
import os
import sys

import bpy
from mathutils import Vector

SHOWCASE_TOOLS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", ".local", "showcase", "tools")
sys.path.insert(0, os.path.abspath(SHOWCASE_TOOLS))
import render_showcase as fixture  # noqa: E402

VIEWS = {
    # eye offset and look offset, in board widths from the board's centre
    "three-quarter": ((0.10, -1.30, 0.95), (0.0, 0.03, 0.0)),
    "low-left": ((-0.55, -0.62, 0.22), (-0.18, 0.04, 0.0)),
    "front": ((0.0, -1.12, 0.72), (0.0, 0.02, 0.0)),
}


def arguments():
    argv = sys.argv[sys.argv.index("--") + 1:] if "--" in sys.argv else []
    p = argparse.ArgumentParser()
    p.add_argument("--frames", required=True)
    p.add_argument("--right-frames", help="a second frame file for the keys right of the board's centre")
    p.add_argument("--output", required=True)
    p.add_argument("--view", default="three-quarter", choices=sorted(VIEWS))
    p.add_argument("--samples", type=int, default=96)
    p.add_argument("--width", type=int, default=2400)
    p.add_argument("--aspect", type=float, default=1.5, help="width / height")
    p.add_argument("--lens", type=float, default=50)
    p.add_argument("--fstop", type=float, default=3.2)
    p.add_argument("--led-power", type=float, default=3.4, help="fixture optical output; never changes the RGB")
    return p.parse_args(argv)


def main():
    args = arguments()
    data = json.load(open(args.frames, encoding="utf-8"))
    fixture.clear_scene()
    scene = bpy.context.scene
    scene["showcase_led_power"] = args.led_power
    scene["showcase_camera"] = "hero"
    scene["showcase_upper_transmission"] = 0.10
    keys, _ = fixture.build_keyboard(scene, data)
    fixture.configure_scene(scene, data["fps"], args.output, args.samples, args.width, "OPTIX")
    scene.render.resolution_y = round(args.width / args.aspect)

    points = [key["object"].matrix_world @ Vector(c) for key in keys for c in key["object"].bound_box]
    lo = Vector((min(p.x for p in points), min(p.y for p in points), min(p.z for p in points)))
    hi = Vector((max(p.x for p in points), max(p.y for p in points), max(p.z for p in points)))
    centre, width = (lo + hi) / 2, hi.x - lo.x

    cam_data = bpy.data.cameras.new("Still")
    cam_data.lens = args.lens
    cam_data.dof.use_dof = True
    cam_data.dof.aperture_fstop = args.fstop
    camera = bpy.data.objects.new("Still camera", cam_data)
    scene.collection.objects.link(camera)
    scene.camera = camera
    eye_off, look_off = VIEWS[args.view]
    eye = centre + Vector(eye_off) * width
    look = centre + Vector(look_off) * width
    camera.location = eye
    camera.rotation_euler = (look - eye).to_track_quat("-Z", "Y").to_euler()
    focus = bpy.data.objects.new("Focus", None)
    scene.collection.objects.link(focus)
    focus.location = look
    cam_data.dof.focus_object = focus

    tree = scene.node_tree
    tree.nodes.clear()
    layers = tree.nodes.new("CompositorNodeRLayers")
    glare = tree.nodes.new("CompositorNodeGlare")
    glare.glare_type = "FOG_GLOW"
    glare.quality = "HIGH"
    glare.threshold = 0.35
    glare.size = 7
    glare.mix = -0.55
    out = tree.nodes.new("CompositorNodeComposite")
    tree.links.new(layers.outputs["Image"], glare.inputs["Image"])
    tree.links.new(glare.outputs["Image"], out.inputs["Image"])
    scene.view_settings.view_transform = "AgX"
    scene.view_settings.look = "AgX - Medium High Contrast"

    cells = data["frames"][0]["rgb"]
    right = json.load(open(args.right_frames, encoding="utf-8"))["frames"][0]["rgb"] if args.right_frames else cells
    for key in keys:
        mid = sum((key["object"].matrix_world @ Vector(c)).x for c in key["object"].bound_box) / 8
        source = right if mid > centre.x else cells
        color = tuple(fixture.srgb_to_linear(c) for c in source[key["index"]]) + (1.0,)
        key["gap_object"].color = color
        key["object"].color = color
        if key["text"] is not None:
            key["text"].color = color
    scene.render.filepath = args.output
    bpy.ops.render.render(write_still=True)
    print("still ->", args.output, flush=True)


if __name__ == "__main__":
    main()
