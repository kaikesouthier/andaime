"""Joins numbered PNGs into one looping WebP: film.py <folder> <out.webp> <frames per second>

The last frames fade into the first ones, so the loop has no jump. All frames share a palette of 192
colors and are packed without loss: on a dark panel that is smaller than lossy, and leaves no traces of
the frame before. Needs Pillow and numpy.
"""

import sys
from pathlib import Path

import numpy as np
from PIL import Image

from pack import colors_of, nearest, palette_of

folder, out, fps = Path(sys.argv[1]), sys.argv[2], int(sys.argv[3])
FADE = fps * 2 // 3

frames = [Image.open(p).convert("RGB") for p in sorted(folder.glob("*.png"))]
head, body = frames[:FADE], frames[FADE:]
for i, new in enumerate(head):
    k = (i + 1) / (FADE + 1)
    at = len(body) - FADE + i
    body[at] = Image.blend(body[at], new, k * k * (3 - 2 * k))

width, height = body[0].size
# The palette knows every color of the film, and how much there is of it.
seen = {}
for frame in body:
    colors, _, count = colors_of(frame)
    for color, n in zip(map(tuple, colors), count):
        seen[color] = seen.get(color, 0) + int(n)
palette = palette_of(np.array(list(seen), np.float32), np.array(list(seen.values())), 192)


def flat(frame):
    mine, back, _ = colors_of(frame)
    return Image.frombytes("RGBA", frame.size, palette[nearest(mine, palette)[0]].astype(np.uint8)[back].tobytes()).convert("RGB")


body = [flat(frame) for frame in body]
# No frame is a whole one but the first: each holds only what changed.
body[0].save(out, save_all=True, append_images=body[1:], duration=round(1000 / fps), loop=0, lossless=True, quality=60, method=4, kmin=len(body) + 1, kmax=len(body) + 2)
print(f"{len(body)} frames, {width} x {height}, {Path(out).stat().st_size / 1e6:.1f} MB")
