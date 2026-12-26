"""Derive the Value Lens application icon assets from the supplied design.

The supplied artwork is a dark rounded-square tile with a white V / lens
mark on an opaque white canvas.  Windows draws app icons on both light and
dark surfaces, so the white canvas is converted to real transparency and the
tile is cropped to its own bounds.  The transparent pixels keep the tile's
dark RGB so Lanczos downsampling cannot introduce a light fringe.

Run from the repository root with Pillow installed:
    python tools/build_icon_assets.py path/to/design.webp
"""
from __future__ import annotations

import sys
from collections import deque
from pathlib import Path

import numpy as np
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)
TILE_RGB = (18, 20, 22)


def derive_tile(source: Path) -> Image.Image:
    rgb = np.asarray(Image.open(source).convert("RGB")).astype(np.float32)
    height, width = rgb.shape[:2]
    luminance = rgb.mean(axis=2)
    # The canvas is near-white; the tile is dark.  Only near-white pixels
    # connected to the canvas border are background, so the white mark inside
    # the dark tile stays fully opaque.
    near_white = rgb.min(axis=2) >= 230.0
    outside = np.zeros((height, width), dtype=bool)
    queue: deque[tuple[int, int]] = deque()
    for x in range(width):
        for y in (0, height - 1):
            if near_white[y, x] and not outside[y, x]:
                outside[y, x] = True
                queue.append((y, x))
    for y in range(height):
        for x in (0, width - 1):
            if near_white[y, x] and not outside[y, x]:
                outside[y, x] = True
                queue.append((y, x))
    while queue:
        y, x = queue.popleft()
        if y > 0 and near_white[y - 1, x] and not outside[y - 1, x]:
            outside[y - 1, x] = True
            queue.append((y - 1, x))
        if y + 1 < height and near_white[y + 1, x] and not outside[y + 1, x]:
            outside[y + 1, x] = True
            queue.append((y + 1, x))
        if x > 0 and near_white[y, x - 1] and not outside[y, x - 1]:
            outside[y, x - 1] = True
            queue.append((y, x - 1))
        if x + 1 < width and near_white[y, x + 1] and not outside[y, x + 1]:
            outside[y, x + 1] = True
            queue.append((y, x + 1))

    alpha = np.where(outside, 0.0, 1.0).astype(np.float32)
    # Pixels on the dark-tile side of the boundary are anti-aliased blends
    # between the tile fill and the white canvas.  Recover coverage so the
    # rounded corners stay smooth on a transparent background.
    touches_outside = np.zeros_like(outside)
    touches_outside[1:, :] |= outside[:-1, :]
    touches_outside[:-1, :] |= outside[1:, :]
    touches_outside[:, 1:] |= outside[:, :-1]
    touches_outside[:, :-1] |= outside[:, 1:]
    ring = (~outside) & touches_outside
    foreground = float(TILE_RGB[0] + TILE_RGB[1] + TILE_RGB[2]) / 3.0
    coverage = (255.0 - luminance) / (255.0 - foreground)
    alpha[ring] = np.clip(coverage[ring], 0.0, 1.0)

    out = np.empty((height, width, 4), dtype=np.uint8)
    out[..., 0] = TILE_RGB[0]
    out[..., 1] = TILE_RGB[1]
    out[..., 2] = TILE_RGB[2]
    opaque = alpha >= 0.5
    out[..., :3][opaque] = np.clip(rgb[opaque], 0, 255).astype(np.uint8)
    out[..., 3] = np.round(alpha * 255.0).astype(np.uint8)

    ys, xs = np.where(out[..., 3] > 0)
    return Image.fromarray(out[ys.min():ys.max() + 1, xs.min():xs.max() + 1], "RGBA")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: python tools/build_icon_assets.py <design.webp>")
    source = Path(sys.argv[1]).resolve()
    assets = ASSETS
    assets.mkdir(exist_ok=True)
    tile = derive_tile(source)
    print("tile", tile.size)
    # Keep the design's master artwork RGBA alongside generated assets.
    tile.save(assets / "value-lens-icon-master.png")
    frames = {}
    for size in SIZES:
        frame = tile.resize((size, size), Image.Resampling.LANCZOS)
        frames[size] = frame
        frame.save(assets / f"value-lens-{size}.png")
    largest = frames[max(SIZES)]
    largest.save(assets / "value-lens.ico", format="ICO", sizes=[(s, s) for s in SIZES])
    print("wrote", ", ".join(p.name for p in sorted(assets.iterdir())))


if __name__ == "__main__":
    main()
