"""Animated GIF and PNG in the image library: frames, times, loops and holes."""
import io
import struct
import time

import numpy as np
import pytest
from PIL import Image, ImageSequence

import pictures as p
from pictures import GRAY, GRAY_ALPHA, PALETTE, RGB, RGBA, chunk, gif, gif_frame, photo, picture, raw_apng, save
from test_image import Recode, recode  # noqa: F401 (a fixture)

COLORS = np.random.default_rng(7).integers(0, 256, (128, 3), np.uint8)


def play(recode, data, size, **options):
    """what is to be seen, when each of it begins, when it ends, and how often it plays"""
    said, px = recode.ask("play", data, **options)
    assert said.startswith("ok"), said
    plays, *times = map(int, said.split()[1:])
    return np.frombuffer(px, np.uint8).reshape(-1, size[1], size[0], 4), times, plays


def webp(recode, data, smaller=True, **options):
    """the same of what it becomes"""
    said, out = recode.ask("convert", data, **options)
    assert said.startswith("ok"), said
    im = Image.open(io.BytesIO(out))
    frames, times = [], [0]
    for f in ImageSequence.Iterator(im):
        frames.append(np.asarray(f.convert("RGBA")))
        times.append(times[-1] + f.info["duration"])
    return np.stack(frames), times, im.info["loop"]


def blend(to, px):
    """the formula of the PNG standard"""
    a, b = px[..., 3:] / 255, to[..., 3:] / 255
    out = a + b * (1 - a)
    color = (px[..., :3] * a + to[..., :3] * b * (1 - a)) / np.where(out == 0, 1, out)
    return np.concatenate([color, out * 255], -1).round()


class Screen:
    """A second opinion on what frames leave behind for the next ones."""

    def __init__(self, size):
        self.px, self.seen = np.zeros((size[1], size[0], 4)), []

    def show(self, px, x, y, dispose, over=True):
        h, w, _ = px.shape
        before, at = self.px.copy(), (slice(y, y + h), slice(x, x + w))
        self.px[at] = blend(self.px[at], px) if over else px
        self.seen.append(self.px.copy())
        if dispose == 2:
            self.px[at] = 0
        elif dispose >= 3:
            self.px = before


def same(got, want, tolerance=0):
    """colors do not matter where nothing is to be seen"""
    got, want = np.asarray(got, int), np.asarray(want, int)
    assert got.shape == want.shape
    d = abs(got - want)
    d[..., :3] *= want[..., 3:] != 0
    assert d.max() <= tolerance, [int(f.max()) for f in d]


def at_time(frames, times, t):
    return frames[max(i for i, b in enumerate(times[:-1]) if b <= t)]


def looks_alike(got, want, least=30):
    """<got> and <want>: (frames, times). At any time the same is to be seen"""
    assert got[1][-1] == want[1][-1] and set(got[1]) <= set(want[1])
    for a, b in zip(want[1], want[1][1:]):
        g, w = (at_time(*x, (a + b) / 2).astype(float) for x in (got, want))
        assert (g[..., 3] == w[..., 3]).all(), a
        d = ((g - w)[..., :3] * (w[..., 3:] != 0)) ** 2
        assert 10 * np.log10(255 ** 2 / max(d.mean(), 1e-9)) > least, a


def random_boxes(rnd, size, n):
    yield 0, 0, *size
    for _ in range(n - 1):
        w, h = rnd.integers(1, size[0] + 1), rnd.integers(1, size[1] + 1)
        yield int(rnd.integers(0, size[0] - w + 1)), int(rnd.integers(0, size[1] - h + 1)), int(w), int(h)


# ---------------------------------------------------------------- GIF

@pytest.mark.parametrize("seed", range(12))
def test_gif_frames(recode, seed):
    """any mix of places, disposals, holes, palettes and interlacing"""
    rnd, size = np.random.default_rng(seed), ((41, 30), (1, 9), (64, 64))[seed % 3]
    screen, frames, times = Screen(size), [], [0]
    for i, (x, y, w, h) in enumerate(random_boxes(rnd, size, 14)):
        if seed % 2 and i == 0:                     # the first one leaves something out
            x, y, w, h = size[0] // 3, size[1] // 3, size[0] - size[0] // 3, size[1] - size[1] // 3
        px = np.repeat(np.repeat(rnd.integers(0, 128, (h // 4 + 1, w // 4 + 1)), 4, 0), 4, 1)[:h, :w]
        own = rnd.integers(0, 256, (128, 3)) if rnd.random() < 0.3 else None
        clear = int(px[0, 0]) if rnd.random() < 0.6 else None
        dispose, delay = int(rnd.integers(0, 5)), int(rnd.integers(0, 30))
        frames.append(gif_frame(px, x, y, dispose, delay, clear, bool(rnd.random() < 0.3), own))
        colors = np.concatenate([COLORS if own is None else own, np.full((128, 1), 255)], 1)
        if clear is not None:
            colors[clear] = 0
        screen.show(colors[px], x, y, dispose)
        times.append(times[-1] + (100 if delay < 2 else delay * 10))
    data = gif(frames, size, COLORS, loops=seed)
    got, when, plays = play(recode, data, size)
    same(got, screen.seen)
    assert when == times and plays == (seed + 1 if seed else 0)
    looks_alike(webp(recode, data, quality=100)[:2], (got, when), 24)


def test_gif_like_pillow(recode):
    """compressed for real, by another program"""
    ims = [photo(p.offset(picture(320, 240), 20 * i), i) for i in range(8)]
    qs = [i.quantize(128) for i in ims]
    times = [0, *np.cumsum([40 + 10 * i for i in range(8)]).tolist()]
    data = save(qs[0], "GIF", save_all=True, append_images=qs[1:], duration=[40 + 10 * i for i in range(8)], loop=0)
    got, when, plays = play(recode, data, (320, 240))
    same(got, [np.asarray(f.convert("RGBA")) for f in ImageSequence.Iterator(Image.open(io.BytesIO(data)))])
    assert when == times and plays == 0
    frames, when, plays = webp(recode, data)
    assert when == times and plays == 0
    looks_alike((frames, when), (got, times), 25)


@pytest.mark.parametrize("size,colors", [((640, 480), 256), ((333, 1), 2), ((1, 1), 4), ((900, 700), 200)])
def test_gif_still(recode, size, colors):
    im = photo(picture(*size)).quantize(colors)
    data = save(im, "GIF")
    same(recode.pixels(data), np.asarray(im.convert("RGBA")))
    if size[1] > 1:
        out = recode.webp(data)
        assert not getattr(out, "is_animated", False) and p.alike(out, im)


def test_gif_drawing_stays_exact(recode):
    """few colors: lossless is smaller"""
    im = Image.fromarray((np.indices((300, 300)).sum(0) // 20 % 5 * 50).astype(np.uint8)).quantize(5)
    data = save(im, "GIF", transparency=2)
    same(np.asarray(recode.webp(data).convert("RGBA")), recode.pixels(data))


def test_gif_loops_and_ends(recode):
    px = np.arange(64).reshape(8, 8)
    frames = [gif_frame(px + i, delay=d) for i, d in enumerate((0, 1, 2, 10, 500))]
    # Pillow, too, says how many rounds; without the extension it is one
    for n, want in ((None, 1), (0, 0), (1, 2), (7, 8), (65535, 65535)):
        for app in (b"NETSCAPE2.0", b"ANIMEXTS1.0"):
            _, times, plays = play(recode, gif(frames, (8, 8), COLORS, loops=n, app=app), (8, 8))
            assert plays == want and times == [0, 100, 200, 220, 320, 5320]
        if n is not None:
            big = [gif_frame(np.random.default_rng(i).integers(0, 9, (60, 60))) for i in range(3)]
            assert webp(recode, gif(big, (60, 60), COLORS, loops=n))[2] == want
    assert play(recode, gif(frames, (8, 8), COLORS, loops=0, late_loops=True), (8, 8))[2] == 0
    for end in (b"", b";more", b"!\xfe\x03abc\0;"):
        assert len(play(recode, gif(frames, (8, 8), COLORS, end=end), (8, 8))[0]) == 5


def gif_left_alone():
    px = np.random.default_rng(1).integers(0, 128, (64, 64))
    one, size = gif_frame(px), (64, 64)
    many = [gif_frame((px + i) % 128) for i in range(30)]
    good = gif([one] * 2, size, COLORS)
    return {
        "bad cut in a frame": gif(many, size, COLORS)[:-3000],
        "bad cut before the end of a frame": gif([one], size, COLORS)[:-2],
        "bad too few pixels": gif([one, gif_frame(px, stop=2000)], size, COLORS),
        "bad too few pixels in the only one": gif([gif_frame(px, stop=4095)], size, COLORS),
        "bad header only": good[:13] + b"\0" * 200,
        "bad short": good[:12],
        "bad very short": good[:8],
        "bad no frames": gif([], size, COLORS),
        "bad garbage": gif([one, b"\x55" * 500], size, COLORS),
        "bad codes": gif([one, gif_frame(px, code_size=6)], size, COLORS),
        "bad code size": gif([one, gif_frame(px, code_size=0)], size, COLORS),
        "bad larger code size": gif([one, gif_frame(px, code_size=12)], size, COLORS),
        "bad no canvas": gif([one], (0, 0), COLORS),
        "skip beyond the canvas": gif([one, gif_frame(px, 1)], size, COLORS),
        "skip empty frame": gif([one, gif_frame(px[:0])], size, COLORS),
        "skip huge canvas": gif([one], (65535, 65535), COLORS),
        "skip large canvas of an animation": gif([one, one], (2001, 2000), COLORS),
        "skip no palette": gif([one, one], size, None),
    }


@pytest.mark.parametrize("name", gif_left_alone())
def test_gif_left_alone(recode, name):
    said, _ = recode.ask("convert", gif_left_alone()[name])
    assert said.split()[0] == name.split()[0], said


# ---------------------------------------------------------------- PNG

def rgba(color, depth, samples, palette=None):
    """what the samples of a PNG look like"""
    if color == PALETTE:
        return palette[samples[..., 0]]
    full = (samples >> 8 if depth == 16 else samples * (255 // ((1 << depth) - 1))).astype(np.uint8)
    if color in (GRAY, GRAY_ALPHA):
        full = np.concatenate([np.repeat(full[..., :1], 3, -1), full[..., 1:]], -1)
    if color in (GRAY, RGB):
        full = np.concatenate([full, np.full((*full.shape[:2], 1), 255, np.uint8)], -1)
    return full


@pytest.mark.parametrize("interlace", [False, True])
@pytest.mark.parametrize("color,depth", [(RGBA, 8), (RGB, 8), (PALETTE, 4), (GRAY, 2), (GRAY_ALPHA, 8), (RGBA, 16), (RGB, 16)])
def test_png_frames(recode, color, depth, interlace):
    """any mix of places, disposals and blending"""
    rnd, size = np.random.default_rng(depth * 8 + color), (37, 26)
    palette = rnd.integers(0, 256, (16, 4), np.uint8)
    palette[:, 3] = [0, 255, 128, 255] * 4
    chunks = [(b"PLTE", palette[:, :3].tobytes()), (b"tRNS", palette[:, 3].tobytes())] if color == PALETTE else []
    for default in (None, np.zeros((size[1], size[0], p.CHANNELS[color]), int)):
        screen, frames, times = Screen(size), [], [0]
        for i, (x, y, w, h) in enumerate(random_boxes(rnd, size, 12)):
            px = rnd.integers(0, 1 << depth, (h // 5 + 1, w // 5 + 1, p.CHANNELS[color]))
            px = np.repeat(np.repeat(px, 5, 0), 5, 1)[:h, :w]
            if color in (RGBA, GRAY_ALPHA):
                a = px[..., -1]
                a[a < (1 << depth) // 3], a[a > (1 << depth) * 2 // 3] = 0, (1 << depth) - 1
            # to clear, and to undo, where GIF has 2 and 3
            dispose, over = int(rnd.integers(0, 3)), int(rnd.integers(0, 2))
            delay, per = int(rnd.integers(0, 200)), int(rnd.integers(0, 1200))
            frames.append((px, x, y, (delay, per), dispose, over))
            # there is nothing to go back to at first
            screen.show(rgba(color, depth, px, palette), x, y, [0, 2, 3 if i else 2][dispose], over)
            ms = 1000 * delay / (per or 100)
            times.append(times[-1] + (100 if ms < 11 else ms))
        plays = int(rnd.integers(0, 5))
        data = raw_apng(color, depth, size, frames, plays, interlace, chunks, default)
        got, when, said = play(recode, data, size)
        same(got, screen.seen, 1)
        assert said == plays and np.abs(np.subtract(when, times)).max() <= 0.51
        # kept as it is, if one wants it
        frames, when2, said = webp(recode, data + b" " * 9000, png_lossless="true")
        assert said == plays
        looks_alike((frames, when2), (got, when), 70)
        looks_alike(webp(recode, data + b" " * 9000, quality=100)[:2], (got, when), 24)


def test_png_like_pillow(recode):
    ims = [photo(p.offset(picture(320, 240), 20 * i), i) for i in range(6)]
    data = save(ims[0], "PNG", save_all=True, append_images=ims[1:], duration=[33, 34, 70, 500, 100, 20], loop=3)
    got, when, plays = play(recode, data, (320, 240))
    assert when == [0, 33, 67, 137, 637, 737, 757] and plays == 3
    same(got, [np.asarray(i.convert("RGBA")) for i in ims])
    frames, when2, plays = webp(recode, data)
    assert when2 == when and plays == 3
    looks_alike((frames, when2), (got, when), 25)


def test_png_one_frame(recode):
    """is a still image: the frame, and not the one for those who cannot play it"""
    px, other = (np.asarray(photo(picture(200, 150), i).convert("RGBA")) for i in (1, 2))
    for default in (None, other):
        data = raw_apng(RGBA, 8, (200, 150), [(px, 0, 0, (1, 10), 0, 0)], default=default)
        same(recode.pixels(data), px)
        out = recode.webp(data)
        assert not getattr(out, "is_animated", False) and p.alike(out, Image.fromarray(px))
    # and what does not count is not an animation
    good = raw_apng(RGBA, 8, (200, 150), [(px, 0, 0, (1, 10), 0, 0)])
    for odd in (struct.pack(">II", 0, 0), struct.pack(">II", 1 << 31, 0)):
        same(recode.pixels(p.with_chunks(save(Image.fromarray(px), "PNG"), (b"acTL", odd))), px)
    assert good


def test_png_profile_and_colors(recode):
    ims = [photo(picture(200, 150), i) for i in range(3)]
    data = save(ims[0], "PNG", save_all=True, append_images=ims[1:], duration=50)
    out = recode.webp(p.with_chunks(data, (b"iCCP", b"x\0\0" + __import__("zlib").compress(p.SRGB_ICC))))
    assert out.n_frames == 3 and out.info["icc_profile"] == p.SRGB_ICC
    said, _ = recode.ask("convert", p.with_chunks(data, (b"gAMA", struct.pack(">I", 100000))))
    assert said.startswith("skip")


def png_left_alone():
    px = np.asarray(photo(picture(64, 64)).convert("RGBA"))
    frame, size = (px, 0, 0, (1, 10), 0, 0), (64, 64)
    good = raw_apng(RGBA, 8, size, [frame] * 3)

    def at(kind, n, i, new):
        """<new> in the data of the nth chunk of that kind"""
        pos = -1
        for _ in range(n):
            pos = good.index(kind, pos + 1)
        size = struct.unpack(">I", good[pos - 4:pos])[0]
        data = bytearray(good[pos + 4:pos + 4 + size])
        data[i:i + len(new)] = new
        return good[:pos - 4] + chunk(kind, bytes(data)) + good[pos + 8 + size:]
    return {
        "bad cut in a frame": good[:-3000],
        "bad cut before the end": good[:-12],
        "bad fewer frames than it says": raw_apng(RGBA, 8, size, [frame] * 3, count=4),
        "bad more frames than it says": raw_apng(RGBA, 8, size, [frame] * 3, count=2),
        "bad damaged pixels": good[:-60] + b"abcd" + good[-56:],
        "bad order": at(b"fcTL", 2, 0, b"\0\0\0\7"),
        "bad dispose": at(b"fcTL", 2, 24, b"\3"),
        "bad blend": at(b"fcTL", 2, 25, b"\2"),
        "bad size": at(b"fcTL", 2, 4, b"\0\0\0\x20"),
        "bad size of the first": at(b"fcTL", 1, 4, b"\0\0\0\x20"),
        "bad beyond the canvas": at(b"fcTL", 2, 12, b"\0\0\0\1"),
        "bad far beyond the canvas": at(b"fcTL", 2, 12, b"\xff\xff\xff\xff"),
        "bad empty": at(b"fcTL", 2, 4, b"\0\0\0\0"),
        "bad no canvas": raw_apng(RGBA, 8, (0, 0), [frame] * 3),
        "skip large canvas": raw_apng(RGBA, 8, (2001, 2000), [frame] * 3),
    }


@pytest.mark.parametrize("name", png_left_alone())
def test_png_left_alone(recode, name):
    """whether "bad" or "skip" is up to the decoder"""
    said, _ = recode.ask("convert", png_left_alone()[name])
    assert said.split()[0] in ("bad", "skip"), said


# ---------------------------------------------------------------- limits

def movie(n, size=(480, 270), fmt="GIF"):
    """noisy, so that it takes a while"""
    d = photo(picture(*size))
    ims = [p.offset(d, 31 * i, 17 * i) for i in range(n)]
    if fmt == "GIF":
        ims = [i.quantize(64) for i in ims]
    return save(ims[0], fmt, save_all=True, append_images=ims[1:], duration=50)


@pytest.mark.parametrize("fmt", ["GIF", "PNG"])
def test_limits(recode, fmt):
    data, pixels = movie(10, (100, 80), fmt), 10 * 100 * 80
    for options, yes in (({}, 1), ({"max_animation_pixels": pixels}, 1), ({"max_animation_pixels": pixels - 1}, 0),
                         ({"max_animation_pixels": 0}, 0), ({"max_pixels": 7999}, 0)):
        said, _ = recode.ask("convert", data, **options)
        assert said.split()[0] == ("ok" if yes else "skip"), (options, said)
    # stills are something else
    recode.webp(save(photo(picture()), fmt), max_animation_pixels=0)


@pytest.mark.parametrize("fmt", ["GIF", "PNG"])
@pytest.mark.parametrize("n,size", [(15, (480, 270)), (3, (1900, 1500))])
def test_timeout(recode, fmt, n, size):
    data = movie(n, size, fmt)
    start = time.monotonic()
    said, _ = recode.ask("convert", data, method=6, timeout=300)
    took = time.monotonic() - start
    assert said == "stopped" and took < 1.3, took


def test_many_frames_cost_nothing(recode):
    """to say no is quick, whatever the file claims"""
    one = gif_frame(np.zeros((1, 1), int))
    data = gif([one] * 200_000, (1000, 1000), COLORS)
    start = time.monotonic()
    said, _ = recode.ask("convert", data)
    assert said.startswith("skip") and time.monotonic() - start < 0.5
