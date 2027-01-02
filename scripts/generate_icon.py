#!/usr/bin/env python3
"""Regenerate assets/icon/AppIcon.iconset (the ten PNG files iconutil needs).

Run by hand when the icon changes; builds do not need it. They only run
`iconutil` on the PNG files kept in the project.

The icon is the square frame of the Enoia logo without the letters: ink #0f0f0f
on a white tile. The line is 34 of 512 wide, half as thick again as in the logo, and
rounded to whole pixels so that it is sharp in every size. Needs Pillow.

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
SS = 8  # the tile mask is drawn at 8x and reduced with BOX


def tile_mask(tile: int, radius: float) -> Image.Image:
    big = Image.new("L", (tile * SS, tile * SS), 0)
    ImageDraw.Draw(big).rounded_rectangle(
        [0, 0, tile * SS - 1, tile * SS - 1], radius=radius * SS, fill=255)
    return big.resize((tile, tile), Image.BOX)


def draw(px: int) -> Image.Image:
    tile, radius, frame, _ = SIZES[px]
    img = Image.new("RGBA", (px, px), (255, 255, 255, 0))  # white, fully transparent
    white = Image.new("L", (tile, tile), 255)
    # the mask goes into the alpha channel; pasting with a mask would darken the edge
    img.paste(Image.merge("RGBA", (white, white, white, tile_mask(tile, radius))),
              ((px - tile) // 2, (px - tile) // 2))
    o = (px - frame) // 2
    ImageDraw.Draw(img).rectangle([o, o, o + frame - 1, o + frame - 1],
                                  outline=INK, width=max(1, round(frame * 34 / 512)))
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
