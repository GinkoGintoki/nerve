"""Makes nerve.ico out of assets/icon.svg: `pip install resvg-py pillow`, then `python make-icon.py`.

Large sizes are that drawing, made small. Up to 32 pixels it's a simpler drawing,
whose bars begin and end exactly where a pixel does: otherwise they blur.
"""

import io
import struct
from pathlib import Path

import resvg_py
from PIL import Image

HERE = Path(__file__).resolve().parent
ICON = HERE.parents[2] / "assets/icon.svg"
LARGE = [40, 48, 64, 96, 128, 256]
# Size: where the moon's middle is, its radius, and the bars' left edges,
# width, tops and heights, all in pixels.
SMALL = {
    16: ((8.5, 7), 5.5, [6, 8, 10], 1, [6, 4, 5], [3, 6, 4]),
    20: ((10, 9), 7, [6, 9, 12], 2, [7, 5, 6], [4, 8, 6]),
    24: ((12, 11), 8.5, [7, 11, 15], 2, [9, 6, 8], [4, 10, 6]),
    32: ((16.5, 14.5), 11, [9, 15, 21], 3, [12, 8, 10], [5, 13, 9]),
}


def small(size):
    (x, y), r, lefts, width, tops, heights = SMALL[size]
    s = size / 16
    sky = ICON.read_text().split("<linearGradient")[1].split("</linearGradient>")[0]
    bars = "".join(
        f'<rect x="{left}" y="{top}" width="{width}" height="{height}" rx="{0 if width < 2 else width / 2}"/>'
        for left, top, height in zip(lefts, tops, heights)
    )
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}">
<defs><linearGradient{sky}</linearGradient><clipPath id="tile"><rect width="{size}" height="{size}" rx="{3.6 * s}"/></clipPath></defs>
<g clip-path="url(#tile)"><rect width="{size}" height="{size}" fill="url(#sky)"/>
<path transform="scale({s})" d="M0 13.200Q5 11.800 16 12.400V16H0Z" fill="#2f2c5c"/>
<g fill="#fde7c6"><circle cx="{x}" cy="{y}" r="{r}"/>
<path d="M{x - r * 0.95} {y + r * 0.25}Q{x - r * 0.75} {y + r * 0.95} {x - r} {y + r * 1.2}Q{x - r * 0.5} {y + r * 1.2} {x} {y + r * 0.9}Z"/></g>
<g fill="#4a3f78">{bars}</g></g></svg>"""


def draw(size):
    svg = small(size) if size in SMALL else ICON.read_text()
    png = resvg_py.svg_to_bytes(svg_string=svg, width=size, height=size)
    return Image.open(io.BytesIO(bytes(png))).convert("RGBA")


def entry(image):
    """The way each size is kept: PNG for the large ones, else plain pixels."""
    size = image.width
    if size >= 96:
        png = io.BytesIO()
        image.save(png, "PNG", optimize=True)
        return png.getvalue()
    pixels = image.transpose(Image.Transpose.FLIP_TOP_BOTTOM).tobytes("raw", "BGRA")
    row = (size + 31) // 32 * 4
    mask = b"".join(
        int("".join("0" if image.getpixel((x, y))[3] else "1" for x in range(size)).ljust(row * 8, "0"), 2)
        .to_bytes(row, "big")
        for y in reversed(range(size))
    )
    return struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, len(pixels) + len(mask), 0, 0, 0, 0) + pixels + mask


if __name__ == "__main__":
    sizes = sorted([*SMALL, *LARGE])
    entries = [entry(draw(size)) for size in sizes]
    at = 6 + 16 * len(sizes)
    head = struct.pack("<HHH", 0, 1, len(sizes))
    for size, data in zip(sizes, entries):
        head += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), at)
        at += len(data)
    (HERE / "nerve.ico").write_bytes(head + b"".join(entries))
