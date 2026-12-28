#!/usr/bin/env python3
"""Regenerate assets/icon/AppIcon.iconset (the ten PNG files iconutil needs).

Run by hand when the logo changes; builds do not need it. They only run
`iconutil` on the PNG files kept in the project.

The logo comes from LOGO_LARGE and LOGO_SMALL in Enoia Workflow's icons.rs;
logo-large.svg and logo-small.svg in this folder are copies (ink #0f0f0f on
white). Needs Pillow and the built-in macOS `sips`.

Every size is drawn on its own, never by shrinking the 1024 px image.

usage: generate_icon.py [iconset_dir]   (default: assets/icon/AppIcon.iconset)
"""
from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

ICON_DIR = Path(__file__).resolve().parent.parent / "assets" / "icon"

# canvas px: (tile, corner radius, logo, which SVG, files in the iconset)
SIZES = {
    16: (14, 3, 12, "small", ["icon_16x16"]),
    32: (28, 5, 24, "small", ["icon_16x16@2x", "icon_32x32"]),
    64: (52, 11.7, 40, "large", ["icon_32x32@2x"]),
    128: (104, 23.4, 66, "large", ["icon_128x128"]),
    256: (206, 46.3, 132, "large", ["icon_128x128@2x", "icon_256x256"]),
    512: (412, 92.5, 264, "large", ["icon_256x256@2x", "icon_512x512"]),
    1024: (824, 185, 528, "large", ["icon_512x512@2x"]),
}
SS = 8  # the tile mask is drawn at 8x and reduced with BOX


def render_svg(svg: Path, tmp: Path) -> Image.Image:
    png = tmp / (svg.stem + ".png")
    subprocess.run(["sips", "-s", "format", "png", str(svg), "--out", str(png)],
                   check=True, capture_output=True)
    return Image.open(png).convert("L")


def tile_mask(tile: int, radius: float) -> Image.Image:
    big = Image.new("L", (tile * SS, tile * SS), 0)
    ImageDraw.Draw(big).rounded_rectangle(
        [0, 0, tile * SS - 1, tile * SS - 1], radius=radius * SS, fill=255)
    return big.resize((tile, tile), Image.BOX)


def draw(px: int, logos: dict[str, Image.Image]) -> Image.Image:
    tile, radius, logo, src, _ = SIZES[px]
    img = Image.new("RGBA", (px, px), (255, 255, 255, 0))  # white, fully transparent
    white = Image.new("L", (tile, tile), 255)
    # the mask goes into the alpha channel; pasting with a mask would darken the edge
    img.paste(Image.merge("RGBA", (white, white, white, tile_mask(tile, radius))),
              ((px - tile) // 2, (px - tile) // 2))
    src_img = logos[src]
    if src == "small":
        g = src_img.resize((logo, logo), Image.BOX)
    else:
        g = src_img.resize((logo, logo), Image.LANCZOS)
    if px == 16:
        # half-pixel lines come out grey; darken the ink by 1.5x
        g = g.point(lambda v: int(max(15, 255 - (255 - v) * 1.5)))
    o = (px - logo) // 2
    img.paste(g.convert("RGBA"), (o, o))
    # colour of fully transparent pixels = 0, as iconutil stores it (unpacked files stay identical)
    r, gr, b, a = img.split()
    keep = a.point(lambda v: 255 if v else 0)
    return Image.merge("RGBA", [ImageChops.multiply(c, keep) for c in (r, gr, b)] + [a])


def main() -> None:
    out = Path(sys.argv[1]) if len(sys.argv) > 1 else ICON_DIR / "AppIcon.iconset"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        logos = {
            "large": render_svg(ICON_DIR / "logo-large.svg", tmp),
            "small": render_svg(ICON_DIR / "logo-small.svg", tmp),
        }
        for px, (_, _, _, _, names) in SIZES.items():
            img = draw(px, logos)
            for n in names:
                img.save(out / f"{n}.png")
                print(f"{n}.png  {px}px")


if __name__ == "__main__":
    main()
