#!/usr/bin/env python3
"""Generate multi-resolution Blick.ico (16, 32, 48, 256px PNG-in-ICO) for Windows installers."""

import math
import os
import struct
import sys
import zlib


def clamp(v: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if v < lo else (hi if v > hi else v)


def smoothstep(e0: float, e1: float, x: float) -> float:
    t = clamp((x - e0) / (e1 - e0))
    return t * t * (3.0 - 2.0 * t)


def sd_round_rect(
    px: float, py: float, cx: float, cy: float, hw: float, hh: float, r: float
) -> float:
    dx = abs(px - cx) - (hw - r)
    dy = abs(py - cy) - (hh - r)
    return math.hypot(max(dx, 0.0), max(dy, 0.0)) + min(max(dx, dy), 0.0) - r


def render_png(size: int) -> bytes:
    scale = size / 1024.0
    buf = bytearray(size * size * 4)
    half = 512.0
    r_box = half - 100.0
    corner = 185.0
    aa = max(1.5, 1.2 / scale)

    for y in range(size):
        sy = (y + 0.5) / scale
        row_off = y * size * 4
        for x in range(size):
            sx = (x + 0.5) / scale
            sd = sd_round_rect(sx, sy, half, half, r_box, r_box, corner)
            if sd > aa:
                continue
            alpha = clamp(0.5 - sd / aa)

            ty = (sy - 100.0) / 824.0
            br = 12.0 + 12.0 * (1.0 - clamp(ty))
            bg = 15.0 + 16.0 * (1.0 - clamp(ty))
            bb = 22.0 + 24.0 * (1.0 - clamp(ty))

            # Subtle cool cobalt ambient glow
            gx = (sx - 512.0) / 420.0
            gy = (sy - 440.0) / 420.0
            glow = max(0.0, 1.0 - math.hypot(gx, gy)) ** 2.0
            br += 16.0 * glow
            bg += 46.0 * glow
            bb += 92.0 * glow

            # Inner specular rim
            rim = smoothstep(-6.0, -1.5, sd) * (1.0 - smoothstep(-1.5, 0.5, sd))
            br += 60.0 * rim
            bg += 74.0 * rim
            bb += 96.0 * rim

            # Display bezel outline
            d_frame = abs(sd_round_rect(sx, sy, 512.0, 480.0, 260.0, 185.0, 44.0)) - 18.0
            frame_a = smoothstep(aa * 1.3, -aa * 1.3, d_frame)
            if frame_a > 0.0:
                br = br * (1.0 - frame_a) + 88.0 * frame_a
                bg = bg * (1.0 - frame_a) + 166.0 * frame_a
                bb = bb * (1.0 - frame_a) + 255.0 * frame_a

            # Stand pill beneath display
            d_stand = sd_round_rect(sx, sy, 512.0, 725.0, 96.0, 16.0, 14.0)
            stand_a = smoothstep(aa * 1.3, -aa * 1.3, d_stand)
            if stand_a > 0.0:
                br = br * (1.0 - stand_a) + 148.0 * stand_a
                bg = bg * (1.0 - stand_a) + 163.0 * stand_a
                bb = bb * (1.0 - stand_a) + 184.0 * stand_a

            # Glowing remote focus lens center
            d_dot = math.hypot(sx - 512.0, sy - 480.0) - 52.0
            dot_a = smoothstep(aa * 1.3, -aa * 1.3, d_dot)
            if dot_a > 0.0:
                br = br * (1.0 - dot_a) + 52.0 * dot_a
                bg = bg * (1.0 - dot_a) + 211.0 * dot_a
                bb = bb * (1.0 - dot_a) + 153.0 * dot_a

            idx = row_off + x * 4
            buf[idx] = int(clamp(br / 255.0) * 255.0)
            buf[idx + 1] = int(clamp(bg / 255.0) * 255.0)
            buf[idx + 2] = int(clamp(bb / 255.0) * 255.0)
            buf[idx + 3] = int(alpha * 255.0)

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw_rows = bytearray()
    stride = size * 4
    for y in range(size):
        raw_rows.append(0)
        raw_rows.extend(buf[y * stride : (y + 1) * stride])

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw_rows), 6))
        + chunk(b"IEND", b"")
    )


def main() -> None:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <output.ico>", file=sys.stderr)
        sys.exit(2)
    out_path = sys.argv[1]
    sizes = [16, 32, 48, 256]
    frames = [(sz, render_png(sz)) for sz in sizes]

    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payload = bytearray()
    for sz, png_bytes in frames:
        dim = 0 if sz >= 256 else sz
        entries.extend(
            struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png_bytes), offset)
        )
        payload.extend(png_bytes)
        offset += len(png_bytes)

    os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
    with open(out_path, "wb") as f:
        f.write(header)
        f.write(entries)
        f.write(payload)


if __name__ == "__main__":
    main()
