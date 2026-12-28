"""Images to test with."""
import io
import struct
import zlib

import numpy as np
from PIL import Image, ImageChops, ImageCms, ImageDraw


def picture(w=640, h=480, mode="RGB"):
    """lines, sharp edges, and a corner that tells which way is up"""
    im = Image.new(mode, (w, h), "white")
    d = ImageDraw.Draw(im)
    for i in range(0, w, 8):
        d.line((i, 0, w - i, h), fill=(i * 7 % 256, i * 3 % 256, 90) if mode[:3] == "RGB" else i % 256, width=3)
    d.rectangle((0, 0, w // 4, h // 4), fill=(255, 0, 0) if mode[:3] == "RGB" else 0)
    return im


def photo(im, seed=1):
    """with grain, like a photo, which makes it a large file"""
    grain = np.random.default_rng(seed).normal(0, 25, (im.height, im.width, 1))
    a = np.asarray(im.convert("RGB")).astype(float) + grain
    rgb = Image.fromarray(a.clip(0, 255).astype(np.uint8))
    if im.mode == "RGBA":
        rgb.putalpha(im.getchannel("A"))
    return rgb


def smooth(w=640, h=480):
    """no edges: what any two JPEG decoders have to agree on"""
    y, x = np.mgrid[0:h, 0:w]
    return Image.fromarray(np.stack([127 + 100 * np.sin(x / 40), 127 + 100 * np.cos(y / 30),
                                     127 + 100 * np.sin((x + y) / 50)], -1).astype(np.uint8))


def save(im, fmt="JPEG", **kw):
    b = io.BytesIO()
    im.save(b, fmt, **({"quality": 95} if fmt == "JPEG" else {}) | kw)
    return b.getvalue()


def load(data):
    im = Image.open(io.BytesIO(data))
    im.load()
    return im


def alike(a, b, tolerance=25):
    a, b = (np.asarray(i.convert("RGB").resize((16, 16)), int) for i in (a, b))
    return a.shape == b.shape and abs(a - b).max() <= tolerance


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def with_chunks(png, *chunks, at=33):
    """<png> with more chunks, right after its header"""
    return png[:at] + b"".join(chunk(*c) for c in chunks) + png[at:]


def exif(n, order=">"):
    return (b"MM\0*" if order == ">" else b"II*\0") + struct.pack(order + "IHHHIHHI", 8, 1, 0x112, 3, 1, n, 0, 0)


SRGB_ICC = ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes()
GRAY_ICC = SRGB_ICC[:16] + b"GRAY" + SRGB_ICC[20:]
CMYK_ICC = SRGB_ICC[:16] + b"CMYK" + SRGB_ICC[20:]

GRAY, RGB, PALETTE, GRAY_ALPHA, RGBA = 0, 2, 3, 4, 6
CHANNELS = {GRAY: 1, RGB: 3, PALETTE: 1, GRAY_ALPHA: 2, RGBA: 4}


def png_data(depth, samples, interlace=False, filters=True):
    """The compressed pixels of a PNG. <samples>: height x width x channels."""
    def rows(s):
        if 0 in s.shape:
            return b""
        out, prev = b"", None
        for i, row in enumerate(s.reshape(s.shape[0], -1)):
            if depth == 16:
                line = row.astype(">u2").tobytes()
            else:
                bits = ((row[:, None] >> np.arange(depth - 1, -1, -1)) & 1).astype(np.uint8)
                line = np.packbits(bits).tobytes()
            a = np.frombuffer(line, np.uint8)
            if filters and i % 3 == 1:              # "up"
                out += b"\2" + (a - prev).tobytes()
            elif filters and i % 3 == 2:            # "sub"
                bpp = max(1, s.shape[2] * depth // 8)
                out += b"\1" + (a - np.concatenate([np.zeros(bpp, np.uint8), a])[:len(a)]).tobytes()
            else:
                out += b"\0" + line
            prev = a
        return out
    if interlace:
        passes = ((0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2))
        return zlib.compress(b"".join(rows(samples[y::dy, x::dx]) for x, y, dx, dy in passes))
    return zlib.compress(rows(samples))


def png_file(color, depth, size, interlace, *chunks):
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", *size, depth, color, 0, 0, interlace)) +
            b"".join(chunk(*c) for c in chunks) + chunk(b"IEND", b""))


def raw_png(color, depth, samples, interlace=False, chunks=(), filters=True):
    """A PNG of any kind that the standard has. <samples>: height x width x channels."""
    h, w, _ = samples.shape
    z = png_data(depth, samples, interlace, filters)
    return png_file(color, depth, (w, h), interlace, *chunks, (b"IDAT", z[:50]), (b"IDAT", z[50:]))


def raw_apng(color, depth, size, frames, plays=0, interlace=False, chunks=(), default=None, count=None):
    """<frames>: (samples, x, y, (delay, per), dispose, blend); <default>: the image for those who cannot play it"""
    out = [(b"acTL", struct.pack(">II", len(frames) if count is None else count, plays)), *chunks]
    seq = 0
    if default is not None:
        out.append((b"IDAT", png_data(depth, default, interlace)))
    for i, (samples, x, y, (delay, per), dispose, blend) in enumerate(frames):
        h, w, _ = samples.shape
        out.append((b"fcTL", struct.pack(">IIIIIHHBB", seq, w, h, x, y, delay, per, dispose, blend)))
        seq += 1
        z = png_data(depth, samples, interlace)
        if i == 0 and default is None:
            out.append((b"IDAT", z))
            continue
        for part in (z[:40], z[40:]):
            out.append((b"fdAT", struct.pack(">I", seq) + part))
            seq += 1
    return png_file(color, depth, size, interlace, *out)


def gif_frame(px, x=0, y=0, dispose=0, delay=10, clear=None, interlace=False, palette=None, stop=None, code_size=7):
    """One frame of a GIF. <px>: height x width numbers of colors below 128. The
    codes are 8 bits wide and hardly compressed: a reset comes before they would
    grow."""
    h, w = px.shape
    rows = [r.astype(np.uint8).tobytes() for r in px]
    if interlace:
        rows = [rows[y] for a, b in ((0, 8), (4, 8), (2, 4), (1, 2)) for y in range(a, h, b)]
    data = b"".join(rows)[:stop]
    codes = b"".join(b"\x80" + data[i:i + 100] for i in range(0, len(data), 100)) + b"\x81"
    out = b"\x21\xf9\x04" + struct.pack("<BHB", dispose << 2 | (clear is not None), delay, clear or 0) + b"\0"
    out += b"\x2c" + struct.pack("<HHHHB", x, y, w, h, 0x40 * interlace | (0x86 if palette is not None else 0))
    out += (b"" if palette is None else palette.astype(np.uint8).tobytes()) + bytes([code_size])
    return out + b"".join(bytes([len(c)]) + c for c in (codes[i:i + 255] for i in range(0, len(codes), 255))) + b"\0"


def gif(frames, size, palette, loops=None, end=b";", late_loops=False, app=b"NETSCAPE2.0"):
    """<palette>: 128 x 3, or None"""
    ext = b"" if loops is None else b"\x21\xff\x0b" + app + b"\x03\x01" + struct.pack("<H", loops) + b"\0"
    body = b"".join(frames)
    head = b"GIF89a" + struct.pack("<HHBBB", *size, 0x70 if palette is None else 0xf6, 5, 0)
    colors = b"" if palette is None else palette.astype(np.uint8).tobytes()
    return head + colors + (body + ext if late_loops else ext + body) + end


def offset(im, x, y=0):
    return ImageChops.offset(im, x, y)
