"""Small files of every kind, for the fuzzer to start from."""
import itertools
import pathlib
import sys

import numpy as np

import pictures as p

to = pathlib.Path(sys.argv[1])
to.mkdir()
count = itertools.count()


def seed(data):
    n = next(count)
    (to / str(n)).write_bytes(bytes([n % 8]) + data)


for size, sub, progressive in itertools.product([(9, 7), (40, 33)], ("4:4:4", "4:2:2", "4:2:0"), (False, True)):
    im = p.photo(p.picture(*size))
    seed(p.save(im, subsampling=sub, progressive=progressive, exif=b"Exif\0\0" + p.exif(6)))
    seed(p.save(im, subsampling=sub, progressive=progressive, restart_marker_blocks=2, icc_profile=p.SRGB_ICC))
seed(p.save(im.convert("L")))
seed(p.save(im.convert("CMYK")))
rnd = np.random.default_rng(1)
for (color, depths), interlace in itertools.product(
        ((p.GRAY, (1, 2, 4, 8, 16)), (p.RGB, (8, 16)), (p.PALETTE, (1, 4, 8)), (p.GRAY_ALPHA, (8, 16)), (p.RGBA, (8, 16))),
        (False, True)):
    for depth in depths:
        s = rnd.integers(0, 1 << depth, (19, 23, p.CHANNELS[color]))
        chunks = [(b"PLTE", bytes(range(48)) * 16), (b"tRNS", bytes(range(9)))] if color == p.PALETTE else []
        seed(p.raw_png(color, depth, s, interlace, chunks))
seed(p.save(im, "PNG", icc_profile=p.SRGB_ICC))
seed(p.with_chunks(p.save(im, "PNG"), (b"gAMA", (45455).to_bytes(4)), (b"eXIf", p.exif(1))))

colors = rnd.integers(0, 256, (128, 3))
px = rnd.integers(0, 128, (20, 24))
for how in range(8):
    parts = [p.gif_frame(px, delay=how, interlace=how & 1), p.gif_frame(px[:9, :7], 3, 5, how & 3, 4, 7, how & 2),
             p.gif_frame(px[2:5], 0, 9, 2, 9, 3, palette=colors), p.gif_frame(px[:1, :1], 23, 19, 4)]
    seed(p.gif(parts[:1 + how % 4], (24, 20), colors, loops=how or None, late_loops=how & 4))
seed(p.save(im.quantize(200), "GIF"))
ims = [p.offset(im, 5 * i) for i in range(4)]
seed(p.save(ims[0].quantize(16), "GIF", save_all=True, append_images=[i.quantize(16) for i in ims[1:]], duration=40, loop=2))
seed(p.save(ims[0], "PNG", save_all=True, append_images=ims[1:], duration=40, loop=2))
for (color, depth), interlace, default in itertools.product(
        ((p.RGBA, 8), (p.RGB, 8), (p.GRAY_ALPHA, 16), (p.PALETTE, 4)), (False, True), (False, True)):
    s = rnd.integers(0, 1 << depth, (20, 24, p.CHANNELS[color]))
    chunks = [(b"PLTE", bytes(range(48))), (b"tRNS", bytes(range(0, 160, 10)))] if color == p.PALETTE else []
    parts = [(s, 0, 0, (1, 10), 2, 0), (s[:9, :7], 3, 5, (0, 0), 1, 1), (s[2:5], 0, 9, (3, 1000), 0, 1),
             (s[:1, :1], 23, 19, (9, 90), 2, 0)]
    seed(p.raw_apng(color, depth, (24, 20), parts, 3, interlace, chunks, s if default else None))
