"""Draws the pdbtop icon: a small flame graph on a dark tile.

Writes icon.png (256 px, used for the window) and icon.ico (16 to 256 px,
embedded in pdbtop.exe). Needs Pillow:  python make_icon.py
"""

from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).parent
SCALE = 8  # draw large, then shrink, for smooth edges

TILE_TOP = (36, 48, 64)
TILE_BOTTOM = (18, 24, 33)
EDGE = (64, 80, 100)
# Bottom row to top row: deep orange to yellow, like a flame graph.
ROWS = [(222, 88, 44), (232, 128, 48), (240, 168, 52), (250, 208, 80)]

# Bars per row as (start, end) on a 0..1 width, bottom row first.
FULL = [
    [(0.00, 1.00)],
    [(0.00, 0.62), (0.66, 1.00)],
    [(0.00, 0.40), (0.44, 0.60), (0.66, 0.88)],
    [(0.08, 0.32), (0.66, 0.78)],
]
# Fewer, wider bars so the small sizes stay readable.
SMALL = [
    [(0.00, 1.00)],
    [(0.00, 0.58), (0.68, 1.00)],
    [(0.10, 0.48)],
]


def draw(size: int) -> Image.Image:
    big = size * SCALE
    image = Image.new("RGBA", (big, big), (0, 0, 0, 0))

    # Tile with a vertical gradient, cut to a rounded square.
    gradient = Image.new("RGBA", (big, big))
    pixels = ImageDraw.Draw(gradient)
    for y in range(big):
        t = y / (big - 1)
        color = tuple(round(a + (b - a) * t) for a, b in zip(TILE_TOP, TILE_BOTTOM))
        pixels.line([(0, y), (big, y)], fill=color + (255,))
    mask = Image.new("L", (big, big), 0)
    radius = big * 0.22
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, big - 1, big - 1], radius, fill=255)
    image.paste(gradient, (0, 0), mask)
    pen = ImageDraw.Draw(image)
    if size >= 48:
        pen.rounded_rectangle(
            [0, 0, big - 1, big - 1], radius, outline=EDGE + (255,), width=big // 128
        )

    rows = SMALL if size <= 24 else FULL
    margin = big * (0.12 if size <= 24 else 0.19)
    bottom = big - margin
    width = big - 2 * margin
    row_height = (big - 2 * margin) / (len(rows) + 0.5)
    gap = max(big * 0.025, SCALE)
    for level, bars in enumerate(rows):
        y1 = bottom - level * row_height
        y0 = y1 - row_height + gap
        color = ROWS[min(level, len(ROWS) - 1)] + (255,)
        for start, end in bars:
            x0 = margin + start * width
            x1 = margin + end * width
            pen.rounded_rectangle([x0, y0, x1, y1], big * 0.02, fill=color)

    return image.resize((size, size), Image.LANCZOS)


def main() -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    images = [draw(size) for size in sizes]
    images[-1].save(HERE / "icon.png")
    images[-1].save(HERE / "icon.ico", sizes=[(s, s) for s in sizes], append_images=images[:-1])


if __name__ == "__main__":
    main()
