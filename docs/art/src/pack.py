"""Makes PNGs of flat pictures small: pack.py <a.png> ...

Each keeps its size and gets a palette of 256 colors: the ones it has most of, exactly, and for the
rest (edges of letters, small pictures) colors no pixel is far from. Needs Pillow and numpy.
"""

import sys
from pathlib import Path

import numpy as np
from PIL import Image

EXACT = 72


def nearest(colors, palette):
    """For every color the number of the nearest of the palette, and how far it is (squared)."""
    index, far = np.empty(len(colors), np.uint8), np.empty(len(colors), np.float32)
    for i in range(0, len(colors), 8192):
        part = colors[i : i + 8192]
        d = ((part[:, None, :] - palette[None, :, :]) ** 2).sum(2)
        index[i : i + 8192], far[i : i + 8192] = d.argmin(1), d.min(1)
    return index, far


def colors_of(image):
    """Its different colors, for every pixel which one it has, and how often each is there."""
    pixels = np.frombuffer(image.convert("RGBA").tobytes(), np.uint32)
    packed, back, count = np.unique(pixels, return_inverse=True, return_counts=True)
    return packed.view(np.uint8).reshape(-1, 4).astype(np.float32), back.reshape(-1), count


def palette_of(colors, count, size=256):
    if len(colors) <= size:
        return colors
    palette = colors[np.argsort(-count)[:EXACT]]
    # Always the color that is worst off so far, then a few rounds to the middle of who uses it.
    far = nearest(colors, palette)[1]
    while len(palette) < size:
        new = colors[far.argmax()]
        palette = np.vstack([palette, new])
        far = np.minimum(far, ((colors - new) ** 2).sum(1))
    weight = np.sqrt(count)[:, None]
    for _ in range(6):
        index = nearest(colors, palette)[0]
        for k in range(EXACT, size):
            mine = index == k
            if mine.any():
                palette[k] = (colors[mine] * weight[mine]).sum(0) / weight[mine].sum()
    return palette.round()


def pack(path):
    image = Image.open(path)
    colors, back, count = colors_of(image)
    palette = palette_of(colors, count)
    index, far = nearest(colors, palette)
    out = Image.frombytes("P", image.size, index[back].tobytes())
    out.putpalette(palette[:, :3].astype(np.uint8).tobytes())
    alpha = palette[:, 3].astype(np.uint8)
    before = Path(path).stat().st_size
    out.save(path, optimize=True, **({"transparency": alpha.tobytes()} if (alpha < 255).any() else {}))
    print(f"{Path(path).name}: {before // 1024} KB, now {Path(path).stat().st_size // 1024} KB; no color is off by more than {np.sqrt(far.max()):.0f}")


if __name__ == "__main__":
    for name in sys.argv[1:]:
        pack(name)
