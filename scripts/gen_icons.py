#!/usr/bin/env python3
"""Generate crisp PNG, ICO, and ICNS icons for HomeLook using Python stdlib only."""

import os
import struct
import zlib
import math

OUT_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src-tauri", "icons")


def clamp(v: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if v < lo else (hi if v > hi else v)


def smoothstep(edge0: float, edge1: float, x: float) -> float:
    t = clamp((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def sd_rounded_box(px: float, py: float, bx: float, by: float, r: float) -> float:
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r


def mix(a: tuple, b: tuple, t: float) -> tuple:
    return (
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    )


def render_rgba(size: int) -> bytes:
    buf = bytearray(size * size * 4)
    aa = 1.6 / size
    for y in range(size):
        ny = (y + 0.5) / size * 2.0 - 1.0
        for x in range(size):
            nx = (x + 0.5) / size * 2.0 - 1.0

            # Outer rounded-square squircle body
            d_bg = sd_rounded_box(nx, ny, 0.86, 0.86, 0.28)
            alpha_bg = 1.0 - smoothstep(-aa, aa, d_bg)
            if alpha_bg <= 0.001:
                continue

            # Rich slate-to-indigo gradient
            g = clamp((nx * 0.35 + ny * 0.65 + 1.0) * 0.5)
            col = mix((18, 28, 48, 255), (30, 58, 110, 255), g)

            # Subtle inner highlight glow
            rad = math.hypot(nx + 0.25, ny + 0.3)
            glow = math.exp(-rad * 2.2) * 0.28
            col = mix(col, (56, 189, 248, 255), glow)

            # Screen frame outline
            d_frame_outer = sd_rounded_box(nx, ny + 0.04, 0.52, 0.38, 0.10)
            d_frame_inner = sd_rounded_box(nx, ny + 0.04, 0.42, 0.28, 0.05)
            d_ring = max(d_frame_outer, -d_frame_inner)
            a_ring = 1.0 - smoothstep(-aa, aa, d_ring)
            col = mix(col, (224, 242, 254, 255), a_ring * 0.96)

            # Monitor stand foot
            d_stand = sd_rounded_box(nx, ny - 0.46, 0.20, 0.045, 0.022)
            a_stand = 1.0 - smoothstep(-aa, aa, d_stand)
            col = mix(col, (125, 211, 252, 255), a_stand * 0.9)

            # Inner glowing portal dot / lens
            d_eye = math.hypot(nx, ny + 0.04) - 0.135
            a_eye = 1.0 - smoothstep(-aa, aa, d_eye)
            col = mix(col, (56, 189, 248, 255), a_eye)

            d_core = math.hypot(nx, ny + 0.04) - 0.055
            a_core = 1.0 - smoothstep(-aa, aa, d_core)
            col = mix(col, (248, 250, 252, 255), a_core)

            idx = (y * size + x) * 4
            buf[idx] = int(clamp(col[0] / 255.0) * 255)
            buf[idx + 1] = int(clamp(col[1] / 255.0) * 255)
            buf[idx + 2] = int(clamp(col[2] / 255.0) * 255)
            buf[idx + 3] = int(clamp(alpha_bg) * 255)
    return bytes(buf)


def png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def encode_png(size: int, rgba: bytes) -> bytes:
    raw = bytearray()
    stride = size * 4
    for y in range(size):
        raw.append(0)  # Filter type 0 (None)
        raw.extend(rgba[y * stride : (y + 1) * stride])
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", idat)
        + png_chunk(b"IEND", b"")
    )


def encode_ico(entries: list[tuple[int, bytes]]) -> bytes:
    # ICONDIR: reserved(0), type(1=icon), count
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    dirs = bytearray()
    payload = bytearray()
    for size, png_data in entries:
        w = 0 if size >= 256 else size
        h = 0 if size >= 256 else size
        dirs.extend(struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(png_data), offset))
        payload.extend(png_data)
        offset += len(png_data)
    return header + bytes(dirs) + bytes(payload)


def encode_icns(chunks: list[tuple[bytes, bytes]]) -> bytes:
    body = bytearray()
    for ostype, data in chunks:
        body.extend(ostype + struct.pack(">I", len(data) + 8) + data)
    return b"icns" + struct.pack(">I", len(body) + 8) + bytes(body)


def main() -> None:
    os.makedirs(OUT_DIR, exist_ok=True)
    sizes = [32, 48, 128, 256, 512]
    pngs = {s: encode_png(s, render_rgba(s)) for s in sizes}

    files = {
        "32x32.png": pngs[32],
        "128x128.png": pngs[128],
        "128x128@2x.png": pngs[256],
        "icon.png": pngs[512],
        "icon.ico": encode_ico([(32, pngs[32]), (48, pngs[48]), (128, pngs[128]), (256, pngs[256])]),
        "icon.icns": encode_icns([(b"ic07", pngs[128]), (b"ic08", pngs[256]), (b"ic09", pngs[512])]),
    }
    for name, data in files.items():
        path = os.path.join(OUT_DIR, name)
        with open(path, "wb") as f:
            f.write(data)
        print(f"wrote {name}: {len(data)} bytes")


if __name__ == "__main__":
    main()
