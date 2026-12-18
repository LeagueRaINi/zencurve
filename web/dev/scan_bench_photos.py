# Dev only: phone photos of the tuner's console for web/dev/scan_bench.mjs.
#   python web/dev/scan_bench_photos.py [out_dir]       (default: target/scan-bench)
# Each photo is a boot-test screenshot of tty1 (image/out/boot-test/tty1-*.png, 1280x800,
# the QR code a light grey field with dark modules on the black console) shown on a simulated
# LCD (RGB subpixel stripes, so a camera that does not resolve them sees moire), photographed
# at 12 MP (4032x3024) or 24 MP (5712x4284): perspective, rotation, defocus, exposure, glare,
# sensor noise, JPEG at phone quality. One portrait photo stores landscape pixels with EXIF
# orientation 6, as an iPhone does; every landscape photo also comes as <name>-exif6.jpg,
# the same bytes with only that tag set (shown turned a quarter). Writes the JPEGs and
# manifest.json (name, source, size, code width as a share of the frame width). Pillow and
# numpy; deterministic.
import json
import math
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parents[2]
SHOTS = ROOT / "image" / "out" / "boot-test"
OUT = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "target" / "scan-bench"
QR_CENTER = (148, 148)  # the code's light field in a 1280x800 screenshot: x 0-296, y 0-296
QR_SIDE = 296

# name, source, frame, code width / frame width, code center in the frame, rotation (deg),
# yaw and pitch (perspective, share of the edge), defocus sigma (px at 12 MP), exposure,
# noise sigma, glare (x, y, radius as shares of the frame, strength) or None, JPEG quality,
# portrait (EXIF orientation 6).
PHOTOS = [
    ("close-12mp", "tty1-1.png", (4032, 3024), 0.42, (0.48, 0.52), 4, 0.06, 0.03, 1.4, 1.0, 4, None, 90, False),
    ("close-24mp-rot", "tty1-2.png", (5712, 4284), 0.32, (0.55, 0.45), -9, -0.05, 0.04, 2.0, 0.95, 5, None, 88, False),
    ("portrait-12mp", "tty1-1.png", (3024, 4032), 0.38, (0.5, 0.42), 2, 0.04, -0.06, 1.6, 1.0, 5, None, 90, True),
    ("glare-24mp", "tty1-nvme1.png", (5712, 4284), 0.27, (0.42, 0.55), 6, 0.08, 0.02, 1.8, 1.05, 6, (0.47, 0.5, 0.14, 90), 88, False),
    ("dim-close-12mp", "tty1-mA1.png", (4032, 3024), 0.30, (0.5, 0.5), -3, 0.03, 0.05, 2.4, 0.38, 9, None, 85, False),
    ("tilted-24mp", "tty1-second1.png", (5712, 4284), 0.25, (0.5, 0.5), 15, 0.18, 0.10, 1.6, 1.0, 5, None, 88, False),
    ("screen60-12mp", "tty1-1.png", (4032, 3024), 0.60 * QR_SIDE / 1280, (0.3, 0.33), 2, 0.07, 0.03, 1.5, 1.0, 5, (0.62, 0.55, 0.25, 40), 90, False),
    ("screen45-24mp-rot", "tty1-2.png", (5712, 4284), 0.45 * QR_SIDE / 1280, (0.36, 0.34), -12, -0.06, 0.05, 1.8, 0.95, 5, None, 88, False),
    ("screen30-dim-12mp", "tty1-mB.png", (4032, 3024), 0.30 * QR_SIDE / 1280, (0.42, 0.40), 3, 0.05, 0.02, 1.4, 0.45, 8, None, 85, False),
    ("screen20-24mp", "tty1-min.png", (5712, 4284), 0.20 * QR_SIDE / 1280, (0.44, 0.42), -2, 0.04, 0.03, 1.2, 1.0, 5, None, 90, False),
]


def lcd(shot):
    """The screenshot as an LCD panel seen up close: each pixel three subpixel columns, a dark row gap."""
    a = np.asarray(shot.convert("RGB"), dtype=np.float32)
    h, w, _ = a.shape
    big = np.repeat(np.repeat(a, 3, axis=0), 3, axis=1)
    mask = np.zeros((3, 3, 3), np.float32)
    for c in range(3):
        mask[:2, c, c] = 3.0  # the subpixel's colour, at three times the brightness
        mask[2, c, c] = 1.2   # the gap between pixel rows
    mask = np.tile(mask, (h, w, 1))
    big = big * mask * 0.36 + 14  # backlight bleed: the console's black is not black
    return Image.fromarray(np.clip(big, 0, 255).astype(np.uint8))


def perspective_coeffs(dst, src):
    """PIL PERSPECTIVE coefficients mapping output points `dst` to input points `src`."""
    m = []
    for (x, y), (u, v) in zip(dst, src):
        m.append([x, y, 1, 0, 0, 0, -u * x, -u * y])
        m.append([0, 0, 0, x, y, 1, -v * x, -v * y])
    b = np.array([c for p in src for c in p], np.float64)
    return np.linalg.solve(np.array(m, np.float64), b).tolist()


def corners(frame, code_w, center, rot, yaw, pitch):
    """Where the screen's corners land in the frame."""
    fw, fh = frame
    k = code_w * fw / QR_SIDE  # frame pixels per screen pixel
    cx, cy = center[0] * fw, center[1] * fh
    pts = []
    for sx, sy in ((0, 0), (1280, 0), (1280, 800), (0, 800)):
        x, y = (sx - QR_CENTER[0]) * k, (sy - QR_CENTER[1]) * k
        # perspective: the right edge (yaw > 0) and the bottom edge (pitch > 0) further away
        depth = 1 + yaw * (sx / 1280 - 0.5) * 2 + pitch * (sy / 800 - 0.5) * 2
        x, y = x / depth, y / depth
        r = math.radians(rot)
        pts.append((cx + x * math.cos(r) - y * math.sin(r), cy + x * math.sin(r) + y * math.cos(r)))
    return pts


def expand(pts, by):
    cx = sum(p[0] for p in pts) / 4
    cy = sum(p[1] for p in pts) / 4
    return [(cx + (x - cx) * by, cy + (y - cy) * by) for x, y in pts]


def photo(spec, rng):
    name, src, frame, code_w, center, rot, yaw, pitch, blur, exposure, noise, glare, quality, portrait = spec
    fw, fh = frame
    shot = Image.open(SHOTS / src)
    # the room: a dim wall with a soft gradient and some texture
    yy, xx = np.mgrid[0:fh, 0:fw].astype(np.float32)
    wall = 46 + 30 * (xx / fw) - 18 * (yy / fh)
    texture = np.asarray(Image.effect_noise((fw // 16, fh // 16), 30).resize((fw, fh), Image.BILINEAR), np.float32) - 128
    room = np.clip(wall + texture * 0.25, 0, 255)
    img = Image.fromarray(np.stack([room * 0.95, room, room * 1.08], axis=2).clip(0, 255).astype(np.uint8))
    pts = corners(frame, code_w, center, rot, yaw, pitch)
    ImageDraw.Draw(img).polygon(expand(pts, 1.06), fill=(22, 22, 25))  # the monitor's bezel
    panel = lcd(shot)
    # A sensor pixel integrates over its area: blur the panel by part of one sensor pixel's
    # footprint, so the subpixel grid aliases into moire as a camera's does, not as point samples.
    footprint = panel.width / math.dist(pts[0], pts[1])
    if footprint > 1:
        panel = panel.filter(ImageFilter.GaussianBlur(0.4 * footprint))
    coeffs = perspective_coeffs(pts, [(0, 0), (panel.width, 0), (panel.width, panel.height), (0, panel.height)])
    screen = panel.transform((fw, fh), Image.PERSPECTIVE, coeffs, Image.BICUBIC)
    mask = Image.new("L", (fw, fh), 0)
    ImageDraw.Draw(mask).polygon(pts, fill=255)
    img.paste(screen, (0, 0), mask)
    del screen, mask, panel
    img = img.filter(ImageFilter.GaussianBlur(blur * fw / 4032))  # defocus
    a = np.asarray(img, np.float32) * exposure
    del img
    if glare:
        gx, gy, gr, gs = glare
        d2 = ((xx - gx * fw) ** 2 + ((yy - gy * fh) * 1.4) ** 2) / (gr * fw) ** 2
        a += (gs * np.exp(-d2 * 3))[..., None]
        del d2
    del xx, yy
    a += rng.normal(0, noise, a.shape[:2]).astype(np.float32)[..., None]  # luminance noise
    a += rng.normal(0, noise * 0.5, a.shape).astype(np.float32)  # chroma noise
    out = Image.fromarray(np.clip(a, 0, 255).astype(np.uint8))
    del a
    exif = Image.Exif()
    if portrait:
        out = out.transpose(Image.ROTATE_90)  # stored landscape, shown upright through orientation 6
        exif[0x0112] = 6
    out.save(OUT / f"{name}.jpg", quality=quality, exif=exif.tobytes(), subsampling=2)
    return {"name": f"{name}.jpg", "source": src, "frame": list(frame), "portrait": portrait,
            "code_width": round(code_w, 3), "exposure": exposure, "bytes": (OUT / f"{name}.jpg").stat().st_size}


def with_orientation(jpeg, orientation):
    """The same JPEG, image data untouched, with an APP1 Exif segment holding only `orientation`."""
    exif = Image.Exif()
    exif[0x0112] = orientation
    payload = exif.tobytes()  # b"Exif\0\0" and a big-endian TIFF block
    segment = b"\xff\xe1" + (len(payload) + 2).to_bytes(2, "big") + payload
    out, i = [jpeg[:2]], 2
    while jpeg[i] == 0xFF and jpeg[i + 1] != 0xDA:  # the header segments, up to the scan
        n = int.from_bytes(jpeg[i + 2:i + 4], "big")
        if jpeg[i + 1] == 0xE0:  # APP0 (JFIF) stays first
            out.append(jpeg[i:i + 2 + n])
        elif not (jpeg[i + 1] == 0xE1 and jpeg[i + 4:i + 8] == b"Exif"):
            out.append(segment + jpeg[i:i + 2 + n] if segment else jpeg[i:i + 2 + n])
            segment = b""
        i += 2 + n
    return b"".join(out) + segment + jpeg[i:]


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    rng = np.random.default_rng(7)
    manifest = []
    for spec in PHOTOS:
        m = photo(spec, rng)
        manifest.append(m)
        if not m["portrait"]:
            v = {**m, "name": m["name"].replace(".jpg", "-exif6.jpg"), "exif6": True}
            (OUT / v["name"]).write_bytes(with_orientation((OUT / m["name"]).read_bytes(), 6))
            manifest.append(v)
        print(f"{m['name']:28} {m['frame'][0]}x{m['frame'][1]}  code {m['code_width'] * 100:4.1f}% of the width  {m['bytes'] / 1e6:.1f} MB")
    (OUT / "manifest.json").write_text(json.dumps(manifest, indent=1))


if __name__ == "__main__":
    main()
