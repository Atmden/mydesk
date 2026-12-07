#!/usr/bin/env python3
"""Draws the MyDesk icon and writes crates/mydesk/assets/{mydesk.ico,icon.png,icon-64.rgba}.

    python3 tools/make_icon.py
"""
from pathlib import Path

from PIL import Image, ImageDraw

OUT = Path(__file__).resolve().parent.parent / "crates" / "mydesk" / "assets"
S = 1024  # drawn large, downsampled for quality


def draw() -> Image.Image:
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    # Rounded square with a vertical blue -> teal gradient.
    grad = Image.new("RGBA", (S, S))
    top, bottom = (37, 99, 235), (13, 148, 136)
    gd = ImageDraw.Draw(grad)
    for y in range(S):
        t = y / (S - 1)
        gd.line([(0, y), (S, y)], fill=tuple(int(a + (b - a) * t) for a, b in zip(top, bottom)) + (255,))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle([40, 40, S - 40, S - 40], radius=210, fill=255)
    img.paste(grad, (0, 0), mask)

    d = ImageDraw.Draw(img)
    white = (255, 255, 255, 255)
    # Monitor.
    d.rounded_rectangle([190, 230, 834, 650], radius=48, outline=white, width=56)
    d.rectangle([462, 650, 562, 760], fill=white)
    d.rounded_rectangle([330, 740, 694, 800], radius=30, fill=white)
    # Cursor arrow on the screen.
    arrow = [(470, 330), (470, 590), (530, 535), (575, 625), (620, 603), (575, 515), (650, 510)]
    d.polygon(arrow, fill=white)
    return img


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    big = draw()
    big.resize((256, 256), Image.LANCZOS).save(OUT / "icon.png")
    big.save(OUT / "mydesk.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
    (OUT / "icon-64.rgba").write_bytes(big.resize((64, 64), Image.LANCZOS).tobytes())


if __name__ == "__main__":
    main()
