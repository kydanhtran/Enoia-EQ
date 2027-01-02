#!/usr/bin/env python3
"""Regenerate assets/icon/AppIcon.iconset (the ten PNG files iconutil needs).

Run by hand when the icon changes; builds do not need it. They only run
`iconutil` on the PNG files kept in the project.

The icon is the square frame of the Enoia logo with EQ in it, all in one line
width: ink #0f0f0f on a white tile. It is drawn on a grid of 32, the same one
as createTrayIconImage in macos/shim.m. The two smallest sizes are placed pixel
by pixel, because lines between pixels come out grey. Needs Pillow.

usage: generate_icon.py [iconset_dir]   (default: assets/icon/AppIcon.iconset)
"""
from __future__ import annotations

import sys
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

ICON_DIR = Path(__file__).resolve().parent.parent / "assets" / "icon"

INK = (15, 15, 15, 255)

# canvas px: (tile, corner radius, frame, files in the iconset)
SIZES = {
    16: (14, 3, 12, ["icon_16x16"]),
    32: (28, 5, 24, ["icon_16x16@2x", "icon_32x32"]),
    64: (52, 11.7, 40, ["icon_32x32@2x"]),
    128: (104, 23.4, 66, ["icon_128x128"]),
    256: (206, 46.3, 132, ["icon_128x128@2x", "icon_256x256"]),
    512: (412, 92.5, 264, ["icon_256x256@2x", "icon_512x512"]),
    1024: (824, 185, 528, ["icon_512x512@2x"]),
}
# the two smallest sizes, in pixels of the frame: (x, y, width, height) of each piece of ink
PIXELS = {
    16: [(0, 0, 12, 1), (0, 11, 12, 1), (0, 0, 1, 12), (11, 0, 1, 12),
         (2, 3, 1, 5), (2, 3, 3, 1), (2, 5, 3, 1), (2, 7, 3, 1),
         (6, 3, 4, 1), (6, 7, 4, 1), (6, 3, 1, 5), (9, 3, 1, 6)],
    32: [(0, 0, 24, 2), (0, 22, 24, 2), (0, 0, 2, 24), (22, 0, 2, 24),
         (4, 7, 2, 10), (4, 7, 6, 2), (4, 11, 6, 2), (4, 15, 6, 2),
         (13, 7, 6, 2), (13, 15, 6, 2), (12, 8, 2, 8), (18, 8, 2, 8), (17, 14, 2, 2), (18, 16, 2, 2)],
}
SS = 8  # everything else is drawn at 8x and reduced with BOX


def tile_mask(tile: int, radius: float) -> Image.Image:
    big = Image.new("L", (tile * SS, tile * SS), 0)
    ImageDraw.Draw(big).rounded_rectangle(
        [0, 0, tile * SS - 1, tile * SS - 1], radius=radius * SS, fill=255)
    return big.resize((tile, tile), Image.BOX)


def frame_mask(px: int, frame: int) -> Image.Image:
    if px in PIXELS:
        mask = Image.new("L", (frame, frame), 0)
        for x, y, w, h in PIXELS[px]:
            mask.paste(255, (x, y, x + w, y + h))
        return mask
    u = frame * SS / 32
    big = Image.new("L", (frame * SS, frame * SS), 0)
    d = ImageDraw.Draw(big)

    def rect(x: float, y: float, w: float, h: float) -> None:
        d.rectangle([x * u, y * u, (x + w) * u - 1, (y + h) * u - 1], fill=255)

    d.rectangle([0, 0, frame * SS - 1, frame * SS - 1], outline=255, width=round(frame / 16) * SS)
    for piece in [(6, 8, 2, 16), (6, 8, 7, 2), (6, 15, 7, 2), (6, 22, 7, 2)]:  # E
        rect(*piece)
    d.rounded_rectangle([16 * u, 8 * u, 26 * u - 1, 24 * u - 1], radius=5 * u, outline=255, width=round(2 * u))  # Q
    d.polygon([(x * u, y * u) for x, y in [(20.4, 19.1), (22, 17.9), (27.1, 24.9), (25.5, 26.1)]], fill=255)
    return big.resize((frame, frame), Image.BOX)


def draw(px: int) -> Image.Image:
    tile, radius, frame, _ = SIZES[px]
    img = Image.new("RGBA", (px, px), (255, 255, 255, 0))  # white, fully transparent
    white = Image.new("L", (tile, tile), 255)
    # the mask goes into the alpha channel; pasting with a mask would darken the edge
    img.paste(Image.merge("RGBA", (white, white, white, tile_mask(tile, radius))),
              ((px - tile) // 2, (px - tile) // 2))
    o = (px - frame) // 2
    img.paste(INK, (o, o), frame_mask(px, frame))
    # colour of fully transparent pixels = 0, as iconutil stores it (unpacked files stay identical)
    r, gr, b, a = img.split()
    keep = a.point(lambda v: 255 if v else 0)
    return Image.merge("RGBA", [ImageChops.multiply(c, keep) for c in (r, gr, b)] + [a])


def main() -> None:
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else ICON_DIR / "AppIcon.iconset"
    out.mkdir(parents=True, exist_ok=True)
    for px, (_, _, _, names) in SIZES.items():
        img = draw(px)
        for n in names:
            img.save(out / f"{n}.png")
            print(f"{n}.png  {px}px")


if __name__ == "__main__":
    main()
