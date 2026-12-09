#!/usr/bin/env python3
"""Writes a minimal synthetic CFA DNG (16-bit, RGGB, uncompressed) for the platform RAW route.

No real photo: the scene is a procedural colour gradient with rings. Python 3 stdlib only.
Usage: gen_dng.py OUT.dng [WIDTH HEIGHT]   (both even; default 256 192)
"""
import math
import struct
import sys

BYTE, ASCII, SHORT, LONG, RATIONAL, SRATIONAL = 1, 2, 3, 4, 5, 10
SIZE = {BYTE: 1, ASCII: 1, SHORT: 2, LONG: 4, RATIONAL: 8, SRATIONAL: 8}
PACK = {BYTE: 'B', SHORT: 'H', LONG: 'I'}


def scene(w: int, h: int) -> list[int]:
    """RGGB mosaic, 16-bit linear."""
    out: list[int] = []
    for y in range(h):
        for x in range(w):
            u, v = x / w, y / h
            ring = 0.5 + 0.5 * math.sin(14.0 * math.hypot(u - 0.5, v - 0.5))
            chan = (
                0.15 + 0.7 * u * ring,
                0.15 + 0.7 * v,
                0.15 + 0.7 * (1.0 - u) * (0.4 + 0.6 * ring),
            )[(0 if y % 2 == 0 and x % 2 == 0 else 2 if y % 2 == 1 and x % 2 == 1 else 1)]
            out.append(int(chan * chan * 65535))
    return out


def main() -> None:
    path = sys.argv[1]
    w = int(sys.argv[2]) if len(sys.argv) > 2 else 256
    h = int(sys.argv[3]) if len(sys.argv) > 3 else 192
    if w % 2 or h % 2:
        sys.exit('width and height must be even')
    pixels = struct.pack('<%dH' % (w * h), *scene(w, h))
    cm = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
    # (tag, type, values); data offsets are filled in below. Sorted by tag.
    tags = [
        (254, LONG, [0]),
        (256, LONG, [w]),
        (257, LONG, [h]),
        (258, SHORT, [16]),
        (259, SHORT, [1]),
        (262, SHORT, [32803]),
        (271, ASCII, b'PhotoPress\0'),
        (272, ASCII, b'Synthetic CFA\0'),
        (273, LONG, [0]),  # StripOffsets, patched
        (274, SHORT, [1]),
        (277, SHORT, [1]),
        (278, LONG, [h]),
        (279, LONG, [len(pixels)]),
        (284, SHORT, [1]),
        (33421, SHORT, [2, 2]),
        (33422, BYTE, [0, 1, 1, 2]),
        (50706, BYTE, [1, 4, 0, 0]),
        (50707, BYTE, [1, 4, 0, 0]),
        (50708, ASCII, b'PhotoPress Synthetic CFA\0'),
        (50717, LONG, [65535]),
        (50721, SRATIONAL, [(int(round(c * 10000)), 10000) for c in cm]),
        (50728, RATIONAL, [(1, 1), (1, 1), (1, 1)]),
        (50778, SHORT, [21]),
    ]
    n = len(tags)
    ifd_off = 8
    data_off = ifd_off + 2 + n * 12 + 4
    blobs = bytearray()
    entries = bytearray()

    def encode(typ: int, vals) -> tuple[int, bytes]:
        if typ == ASCII:
            return len(vals), bytes(vals)
        if typ in (RATIONAL, SRATIONAL):
            fmt = '<ii' if typ == SRATIONAL else '<II'
            return len(vals), b''.join(struct.pack(fmt, a, b) for a, b in vals)
        return len(vals), struct.pack('<%d%s' % (len(vals), PACK[typ]), *vals)

    # Pixel data goes after the IFD blobs; compute blob size first.
    sizes = [len(encode(t, v)[1]) for _, t, v in tags]
    blob_total = sum(((s + 1) & ~1) for s in sizes if s > 4)
    strip_off = data_off + blob_total
    for i, (tag, typ, vals) in enumerate(tags):
        if tag == 273:
            vals = [strip_off]
        count, raw = encode(typ, vals)
        if len(raw) <= 4:
            field = raw.ljust(4, b'\0')
        else:
            field = struct.pack('<I', data_off + len(blobs))
            blobs += raw + (b'\0' if len(raw) % 2 else b'')
        entries += struct.pack('<HHI', tag, typ, count) + field
    out = b'II*\0' + struct.pack('<I', ifd_off) + struct.pack('<H', n) + bytes(entries)
    out += struct.pack('<I', 0) + bytes(blobs) + pixels
    with open(path, 'wb') as f:
        f.write(out)


main()
