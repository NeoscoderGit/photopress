#!/usr/bin/env python3
"""Writes a minimal synthetic CFA DNG (16-bit, RGGB, uncompressed) for the platform RAW route.

No real photo: the scene is a procedural colour gradient with rings. Python 3 stdlib only.
Usage: gen_dng.py OUT.dng [WIDTH HEIGHT]   (both even; default 256 192)
"""
import math
import struct
import sys

BYTE, ASCII, SHORT, LONG, RATIONAL, SRATIONAL = 1, 2, 3, 4, 5, 10
PACK = {BYTE: 'B', SHORT: 'H', LONG: 'I'}


def scene_rgb(x: int, y: int, w: int, h: int) -> tuple[float, float, float]:
    """The underlying synthetic scene as linear 0..1 RGB, sampled at any resolution."""
    u, v = x / w, y / h
    ring = 0.5 + 0.5 * math.sin(14.0 * math.hypot(u - 0.5, v - 0.5))
    r = 0.15 + 0.7 * u * ring
    g = 0.15 + 0.7 * v
    b = 0.15 + 0.7 * (1.0 - u) * (0.4 + 0.6 * ring)
    return r * r, g * g, b * b


def scene(w: int, h: int) -> list[int]:
    """RGGB mosaic, 16-bit linear, sampled from the scene."""
    out: list[int] = []
    for y in range(h):
        for x in range(w):
            r, g, b = scene_rgb(x, y, w, h)
            chan = (r, g, b)[(0 if y % 2 == 0 and x % 2 == 0 else 2 if y % 2 == 1 and x % 2 == 1 else 1)]
            out.append(int(chan * 65535))
    return out


def preview(w: int, h: int, pw: int, ph: int) -> bytes:
    """A real downscaled sRGB-ish 8-bit RGB render of the same scene the raw data encodes."""
    sx, sy = w / pw, h / ph
    out = bytearray()
    for py in range(ph):
        y0 = int(py * sy)
        y1 = max(y0 + 1, int((py + 1) * sy))
        for px in range(pw):
            x0 = int(px * sx)
            x1 = max(x0 + 1, int((px + 1) * sx))
            rs = gs = bs = 0.0
            n = 0
            for y in range(y0, min(y1, h)):
                for x in range(x0, min(x1, w)):
                    r, g, b = scene_rgb(x, y, w, h)
                    rs += r
                    gs += g
                    bs += b
                    n += 1
            n = max(n, 1)
            gamma = 1.0 / 2.2
            out += bytes(
                min(255, int(255 * ((c / n) ** gamma))) for c in (rs, gs, bs)
            )
    return bytes(out)


def encode(typ: int, vals) -> tuple[int, bytes]:
    if typ == ASCII:
        return len(vals), bytes(vals)
    if typ in (RATIONAL, SRATIONAL):
        fmt = '<ii' if typ == SRATIONAL else '<II'
        return len(vals), b''.join(struct.pack(fmt, a, b) for a, b in vals)
    return len(vals), struct.pack('<%d%s' % (len(vals), PACK[typ]), *vals)


def build_ifd(tags, ifd_off: int, next_ifd: int, patch) -> bytes:
    """Builds an IFD at ifd_off, with overflow value blobs following it. `patch` maps tag -> values
    that must be resolved to absolute file offsets once those offsets are known (two passes)."""
    n = len(tags)
    data_off = ifd_off + 2 + n * 12 + 4
    sizes = [len(encode(t, patch.get(tag, v))[1]) for tag, t, v in tags]
    blob_total = sum(((s + 1) & ~1) for s in sizes if s > 4)
    entries = bytearray()
    blobs = bytearray()
    for tag, typ, vals in tags:
        vals = patch.get(tag, vals)
        count, raw = encode(typ, vals)
        if len(raw) <= 4:
            field = raw.ljust(4, b'\0')
        else:
            field = struct.pack('<I', data_off + len(blobs))
            blobs += raw + (b'\0' if len(raw) % 2 else b'')
        entries += struct.pack('<HHI', tag, typ, count) + field
    assert len(blobs) == blob_total
    return struct.pack('<H', n) + bytes(entries) + struct.pack('<I', next_ifd) + bytes(blobs)


def main() -> None:
    path = sys.argv[1]
    w = int(sys.argv[2]) if len(sys.argv) > 2 else 256
    h = int(sys.argv[3]) if len(sys.argv) > 3 else 192
    if w % 2 or h % 2:
        sys.exit('width and height must be even')

    raw_pixels = struct.pack('<%dH' % (w * h), *scene(w, h))
    # Full-size preview: decoders without a RAW engine (e.g. the iOS simulator's ImageIO) fall
    # back to the preview, so the output size is the same on every route.
    pw, ph = w, h
    prev_pixels = preview(w, h, pw, ph)
    cm = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]

    # IFD0: 8-bit RGB preview + DNG tags + pointer to the raw SubIFD. Sorted by tag.
    ifd0_tags = [
        (254, LONG, [1]),                      # NewSubfileType: preview
        (256, LONG, [pw]),
        (257, LONG, [ph]),
        (258, SHORT, [8, 8, 8]),                # BitsPerSample
        (259, SHORT, [1]),                      # Compression: none
        (262, SHORT, [2]),                      # PhotometricInterpretation: RGB
        (271, ASCII, b'PhotoPress\0'),           # Make
        (272, ASCII, b'Synthetic CFA\0'),        # Model
        (273, LONG, [0]),                        # StripOffsets, patched
        (274, SHORT, [1]),                       # Orientation
        (277, SHORT, [3]),                       # SamplesPerPixel
        (278, LONG, [ph]),                       # RowsPerStrip
        (279, LONG, [len(prev_pixels)]),         # StripByteCounts
        (284, SHORT, [1]),                       # PlanarConfiguration
        (330, LONG, [0]),                        # SubIFDs, patched
        (50706, BYTE, [1, 4, 0, 0]),              # DNGVersion
        (50707, BYTE, [1, 4, 0, 0]),              # DNGBackwardVersion
        (50708, ASCII, b'PhotoPress Synthetic CFA\0'),  # UniqueCameraModel
        (50721, SRATIONAL, [(int(round(c * 10000)), 10000) for c in cm]),  # ColorMatrix1
        (50728, RATIONAL, [(1, 1), (1, 1), (1, 1)]),  # AsShotNeutral
        (50778, SHORT, [21]),                     # CalibrationIlluminant1 (D65)
    ]

    # Raw SubIFD: 16-bit CFA mosaic. Sorted by tag.
    raw_tags = [
        (254, LONG, [0]),                        # NewSubfileType: raw
        (256, LONG, [w]),
        (257, LONG, [h]),
        (258, SHORT, [16]),
        (259, SHORT, [1]),
        (262, SHORT, [32803]),                    # PhotometricInterpretation: CFA
        (273, LONG, [0]),                         # StripOffsets, patched
        (277, SHORT, [1]),
        (278, LONG, [h]),
        (279, LONG, [len(raw_pixels)]),
        (284, SHORT, [1]),
        (33421, SHORT, [2, 2]),                   # CFARepeatPatternDim
        (33422, BYTE, [0, 1, 1, 2]),               # CFAPattern: RGGB
        (50717, LONG, [65535]),                   # WhiteLevel
    ]

    # Layout: header(8) | IFD0 | raw SubIFD | preview pixels | raw pixels.
    ifd0_off = 8
    raw_ifd_off = ifd0_off + len(build_ifd(ifd0_tags, ifd0_off, 0, {273: [0], 330: [0]}))
    raw_ifd_off += raw_ifd_off % 2
    prev_off = raw_ifd_off + len(build_ifd(raw_tags, raw_ifd_off, 0, {273: [0]}))
    prev_off += prev_off % 2
    raw_off = prev_off + len(prev_pixels)

    ifd0_bytes = build_ifd(ifd0_tags, ifd0_off, 0, {273: [prev_off], 330: [raw_ifd_off]})
    raw_ifd_bytes = build_ifd(raw_tags, raw_ifd_off, 0, {273: [raw_off]})

    out = bytearray(b'II*\0' + struct.pack('<I', ifd0_off))
    out += ifd0_bytes
    out += b'\0' * (raw_ifd_off - len(out))
    out += raw_ifd_bytes
    out += b'\0' * (prev_off - len(out))
    out += prev_pixels
    assert len(out) == raw_off
    out += raw_pixels

    with open(path, 'wb') as f:
        f.write(bytes(out))


main()
