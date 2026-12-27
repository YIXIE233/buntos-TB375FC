# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Makes the icon theme "buntOS-buttons": the colored window buttons for Electron apps (theme/electron-buttons).
Uses the standard library only.

Usage: generate.py <output directory>
Output: <output directory>/index.theme, <output directory>/16x16[@<scale>]/ui/window-<name>-symbolic.png

The icons are PNG files, because GTK gives a symbolic SVG one color and leaves a PNG as it is. The colors, the size of
14 px and the dark edge of 0.5 px are those of theme/gtk4-apps.css.
"""

import os
import struct
import sys
import zlib

COLORS = {
    "close": (0xFF, 0x5F, 0x57),
    "minimize": (0xFE, 0xBC, 0x2E),
    "maximize": (0x28, 0xC8, 0x40),
    "restore": (0x28, 0xC8, 0x40),
}
ICON = 16  # the size that Electron asks for
DIAMETER = 14
EDGE = 0.5
EDGE_SHADE = 0.12  # how much black the edge has
SCALES = (1, 2, 3, 4)
SAMPLES = 8  # per pixel and direction, for a smooth edge


def circle(scale):
    """For each pixel of the icon: how much of it the circle covers, and how much of that is the edge (0 to 1)."""
    steps = [(i + 0.5) / SAMPLES / scale for i in range(ICON * scale * SAMPLES)]
    size = ICON * scale
    for y in range(size):
        for x in range(size):
            inside = edge = 0
            for sy in steps[y * SAMPLES : (y + 1) * SAMPLES]:
                for sx in steps[x * SAMPLES : (x + 1) * SAMPLES]:
                    distance = ((sx - ICON / 2) ** 2 + (sy - ICON / 2) ** 2) ** 0.5
                    inside += distance <= DIAMETER / 2
                    edge += DIAMETER / 2 - EDGE < distance <= DIAMETER / 2
            yield inside / SAMPLES**2, edge / inside if inside else 0


def png(size, pixels):
    """An RGBA picture as the bytes of a PNG file."""

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    rows = b"".join(b"\0" + b"".join(pixels[y * size : (y + 1) * size]) for y in range(size))
    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b"")


def main():
    out = sys.argv[1]
    directories = {scale: f"{ICON}x{ICON}{f'@{scale}' if scale > 1 else ''}/ui" for scale in SCALES}
    for scale, directory in directories.items():
        os.makedirs(os.path.join(out, directory), exist_ok=True)
        mask = list(circle(scale))
        for name, color in COLORS.items():
            pixels = [
                bytes([round(c * (1 - EDGE_SHADE * edge)) for c in color] + [round(255 * alpha)]) for alpha, edge in mask
            ]
            with open(os.path.join(out, directory, f"window-{name}-symbolic.png"), "wb") as f:
                f.write(png(ICON * scale, pixels))
    with open(os.path.join(out, "index.theme"), "w", encoding="utf-8") as f:
        f.write("[Icon Theme]\nName=buntOS buttons\nInherits=Adwaita\nHidden=true\n")
        f.write(f"Directories={','.join(directories.values())}\n")
        for scale, directory in directories.items():
            f.write(f"\n[{directory}]\nSize={ICON}\nScale={scale}\nType=Fixed\nContext=Actions\n")


main()
