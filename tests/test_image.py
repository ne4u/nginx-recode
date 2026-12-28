"""The image library by itself, compared to other decoders."""
import itertools
import subprocess
import time

import numpy as np
import pytest
from PIL import Image, ImageOps

import pictures as p
from pictures import save


class Recode:
    def __init__(self, root):
        self.root = root
        self.proc = subprocess.Popen(["/out/recode"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def ask(self, what, data, **options):
        """what it said, and the file if there is one"""
        (self.root / "in").write_bytes(data)
        words = [what, self.root / "in", self.root / "out", *(f"{k}={v}" for k, v in options.items())]
        self.proc.stdin.write("\t".join(map(str, words)) + "\n")
        self.proc.stdin.flush()
        said = self.proc.stdout.readline().strip()
        assert said, "it crashed"
        return said, (self.root / "out").read_bytes() if said.startswith("ok") else None

    def pixels(self, data):
        said, px = self.ask("decode", data)
        assert said.startswith("ok"), said
        _, w, h, alpha = said.split()
        return np.frombuffer(px, np.uint8).reshape(int(h), int(w), 4 if alpha == "true" else 3)

    def webp(self, data, **options):
        said, out = self.ask("convert", data, **options)
        assert said.startswith("ok"), said
        assert out[:4] == b"RIFF" and out[8:12] == b"WEBP" and len(out) < len(data)
        return p.load(out)


@pytest.fixture(scope="module")
def recode(tmp_path_factory):
    r = Recode(tmp_path_factory.mktemp("recode"))
    yield r
    r.proc.stdin.close()
    assert r.proc.wait(10) == 0


def difference(a, b):
    d = abs(a.astype(int) - b.astype(int))
    return d.max(), d.mean()


# ---------------------------------------------------------------- decoders

SIZES = [(1, 1), (7, 5), (8, 8), (16, 16), (17, 33), (255, 3), (640, 480), (801, 601)]


@pytest.mark.parametrize("subsampling", ["4:4:4", "4:2:2", "4:2:0"])
@pytest.mark.parametrize("progressive", [False, True])
def test_jpeg_pixels(recode, subsampling, progressive):
    """as libjpeg-turbo has them, but for how each rounds"""
    for size in SIZES:
        for extra in ({}, {"restart_marker_blocks": 3}):
            data = save(p.smooth(*size), subsampling=subsampling, progressive=progressive, **extra)
            most, mean = difference(recode.pixels(data), np.asarray(p.load(data)))
            assert most <= 6 and mean < 1, (size, extra, most, mean)
    data = save(p.photo(p.picture()), subsampling=subsampling, progressive=progressive, quality=85)
    most, mean = difference(recode.pixels(data), np.asarray(p.load(data)))
    print(f"photo {subsampling}: most {most}, mean {mean:.3f}")
    assert mean < 1.5


def test_jpeg_gray(recode):
    for size in SIZES:
        data = save(p.smooth(*size).convert("L"))
        most, _ = difference(recode.pixels(data), np.asarray(p.load(data).convert("RGB")))
        assert most <= 2


@pytest.mark.parametrize("order", "<>")
@pytest.mark.parametrize("turn", range(1, 9))
def test_jpeg_orientation(recode, turn, order):
    """phones save photos sideways and note it in the EXIF data"""
    data = save(p.smooth(203, 98), exif=b"Exif\0\0" + p.exif(turn, order), subsampling="4:4:4")
    want = np.asarray(ImageOps.exif_transpose(p.load(data)))
    got = recode.pixels(data)
    assert got.shape == want.shape and difference(got, want)[0] <= 4


KINDS = [(c, d) for c, ds in ((p.GRAY, (1, 2, 4, 8, 16)), (p.RGB, (8, 16)), (p.PALETTE, (1, 2, 4, 8)),
                              (p.GRAY_ALPHA, (8, 16)), (p.RGBA, (8, 16))) for d in ds]


@pytest.mark.parametrize("interlace", [False, True])
@pytest.mark.parametrize("color,depth", KINDS)
def test_png_pixels(recode, color, depth, interlace):
    """every kind of PNG there is, exactly"""
    rnd = np.random.default_rng(depth)
    for (w, h), holes in itertools.product([(1, 1), (3, 5), (9, 9), (100, 61)], (False, True)):
        s = rnd.integers(0, 1 << depth, (h, w, p.CHANNELS[color]))
        eight = (s >> 8 if depth == 16 else s * 255 // ((1 << depth) - 1)).astype(np.uint8)
        chunks, alpha = [], None
        if color == p.PALETTE:
            palette = rnd.integers(0, 256, (1 << depth, 3), np.uint8)
            chunks.append((b"PLTE", palette.tobytes()))
            want = palette[s[..., 0]]
            if holes:       # may be shorter than the palette
                trns = rnd.integers(0, 256, (1 << depth) - 1, np.uint8)
                chunks.append((b"tRNS", trns.tobytes()))
                alpha = np.append(trns, 255).astype(np.uint8)[s[..., 0]]
        elif color in (p.GRAY_ALPHA, p.RGBA):
            want, alpha = eight[..., :-1], eight[..., -1]
        else:
            want = eight
            if holes:       # one color is transparent
                clear = s[h // 2, w // 2]
                chunks.append((b"tRNS", clear.astype(">u2").tobytes()))
                alpha = np.where((s == clear).all(-1), 0, 255).astype(np.uint8)
        want = np.broadcast_to(want, (h, w, 3))
        if alpha is not None:
            want = np.dstack([want, alpha])
        got = recode.pixels(p.raw_png(color, depth, s, interlace, chunks))
        assert got.shape == want.shape and (got == want).all(), (w, h, holes)


# ---------------------------------------------------------------- the whole way

@pytest.mark.parametrize("fmt,kw", [("JPEG", {}), ("JPEG", {"progressive": True}), ("PNG", {})])
def test_convert(recode, fmt, kw):
    im = p.photo(p.picture(1600, 1200))
    out = recode.webp(save(im, fmt, **kw))
    assert out.format == "WEBP" and out.mode == "RGB" and out.size == im.size and p.alike(out, im)


def psnr(a, b):
    return 10 * np.log10(255 ** 2 / np.mean((np.asarray(a, float) - np.asarray(b, float)) ** 2))


def test_as_good_as_other_encoders(recode):
    """the same libwebp behind it: the size and quality that Pillow gets"""
    im = p.photo(p.picture(800, 600))
    data = save(im)
    for quality, method in ((40, 0), (80, 4), (95, 6)):
        ours = recode.ask("convert", data, quality=quality, method=method)[1]
        theirs = save(p.load(data), "WEBP", quality=quality, method=method)
        assert abs(len(ours) / len(theirs) - 1) < 0.02
        assert abs(psnr(p.load(ours).convert("RGB"), im) - psnr(p.load(theirs).convert("RGB"), im)) < 0.2


def test_transparency(recode):
    im = p.picture(mode="RGBA")
    im.putalpha(Image.linear_gradient("L").resize(im.size))
    out = recode.webp(save(p.photo(im), "PNG"))
    assert out.mode == "RGBA"
    assert (np.asarray(out.getchannel("A")) == np.asarray(im.getchannel("A"))).all()
    # nothing is transparent: no need for the extra data
    im.putalpha(255)
    assert recode.webp(save(p.photo(im), "PNG")).mode == "RGB"


def test_lossless_png(recode):
    im = p.picture()
    out = recode.webp(save(im, "PNG", compress_level=0), png_lossless="true")
    assert (np.asarray(out.convert("RGB")) == np.asarray(im)).all()
    # but not a JPEG, which would grow
    assert len(save(recode.webp(save(im), png_lossless="true"), "PNG")) > 0


@pytest.mark.parametrize("fmt", ["JPEG", "PNG"])
def test_profiles(recode, fmt):
    color, gray = p.photo(p.picture()), p.photo(p.picture()).convert("L")
    for im, icc, want in ((color, p.SRGB_ICC, p.SRGB_ICC), (color, p.GRAY_ICC, None), (color, p.CMYK_ICC, None),
                          (color, b"junk" * 50, None), (gray, None, None), (gray, p.CMYK_ICC, None),
                          (gray, p.SRGB_ICC, p.SRGB_ICC if fmt == "JPEG" else None)):
        out = recode.webp(save(im, fmt, icc_profile=icc))
        assert out.info.get("icc_profile") == want
        assert p.alike(out, im)
    # the pixels become RGB, which that profile is not for
    assert recode.ask("convert", save(gray, fmt, icc_profile=p.GRAY_ICC))[0] == "skip a profile for gray"
    # one that a JPEG has to split
    large = p.SRGB_ICC + bytes(150_000)
    im = p.photo(p.picture(1600, 1200))
    assert recode.webp(save(im, fmt, icc_profile=large)).info["icc_profile"] == large


GAMMA, LINEAR = (b"gAMA", (45455).to_bytes(4)), (b"gAMA", (100000).to_bytes(4))
SRGB = b"sRGB", b"\0"
PRIMARIES, WIDE = ((b"cHRM", b"".join(v.to_bytes(4) for v in vs)) for vs in (
    (31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000), (31270, 32900, 68000, 32000, 26500, 69000, 15000, 6000)))


@pytest.mark.parametrize("chunks,yes", [
    ([GAMMA], 1), ([PRIMARIES, GAMMA], 1), ([(b"gAMA", (45000).to_bytes(4))], 1), ([SRGB, LINEAR, WIDE], 1),
    ([(b"eXIf", p.exif(1))], 1), ([(b"cICP", bytes([1, 13, 0, 1]))], 1), ([(b"eXIf", b"MM")], 1), ([(b"gAMA", b"")], 1),
    ([LINEAR], 0), ([WIDE, GAMMA], 0), ([(b"cICP", bytes([9, 16, 0, 1]))], 0),
    ([(b"eXIf", p.exif(6))], 0), ([(b"eXIf", p.exif(3, "<"))], 0)], ids=str)
def test_png_colors_and_turn(recode, chunks, yes):
    """what WebP cannot say, or browsers do not agree on, stays a PNG"""
    data = p.with_chunks(save(p.photo(p.picture()), "PNG"), *chunks)
    said, _ = recode.ask("convert", data)
    assert said.startswith("ok " if yes else "skip a PNG "), said


def test_png_turn_after_the_pixels(recode):
    data = save(p.photo(p.picture()), "PNG")
    data = p.with_chunks(data, (b"eXIf", p.exif(8)), at=len(data) - 12)
    assert recode.ask("convert", data)[0] == "skip a PNG to be turned"


# ---------------------------------------------------------------- left alone

def left_alone():
    jpeg, png = save(p.picture()), save(p.picture(), "PNG")
    twice = png[:60] + bytes([png[60] ^ 255]) + png[61:]
    return {
        "bad": {"cut jpeg": jpeg[:len(jpeg) // 2], "cut jpeg, last bytes": jpeg[:-20], "jpeg header": jpeg[:300],
                "progressive, cut": save(p.picture(), progressive=True)[:-3000],
                "cut png": png[:-3000], "png without end": png[:-12], "png header": png[:8] + b"\0" * 200,
                "png checksum": twice, "no size": p.raw_png(p.GRAY, 8, np.zeros((1, 1, 1), int)).replace(
                    p.chunk(b"IHDR", b"\0\0\0\1\0\0\0\1\x08\0\0\0\0"), p.chunk(b"IHDR", b"\0\0\0\0\0\0\0\1\x08\0\0\0\0"))},
        "skip": {"text": b"some text " * 50, "nothing": b"", "webp": save(p.picture(), "WEBP"),
                 "cmyk": save(p.picture().convert("CMYK")), "smaller already": save(p.picture(), quality=1),
                 "many pixels": save(Image.new("RGB", (5000, 5000)), "PNG"),
                 "too wide": save(Image.new("L", (16384, 1)), "PNG"), "too high": save(Image.new("L", (1, 16384)))},
    }


@pytest.mark.parametrize("how", ["bad", "skip"])
def test_left_alone(recode, how):
    for name, data in left_alone()[how].items():
        said, _ = recode.ask("convert", data)
        assert said.startswith(how), (name, said)


def test_harmless_oddities(recode):
    """what browsers show without a word, and is common"""
    jpeg, png = save(p.photo(p.picture())), save(p.photo(p.picture()), "PNG")
    for data in jpeg + b"trailing bytes" * 100, png + b"trailing bytes", jpeg[:2] + b"\xff" + jpeg[2:]:
        assert p.alike(recode.webp(data), p.picture())


def test_scan_bomb(recode):
    """a small file whose scans each go over 16 million pixels"""
    data = save(Image.new("L", (4000, 4000)), progressive=True)
    at = data.rindex(b"\xff\xda")
    scan = data[at:-2]
    start = time.monotonic()
    said, _ = recode.ask("convert", data[:-2] + scan * 2000 + data[-2:], timeout=20000)
    took = time.monotonic() - start
    print(f"{said}: {took:.2f} s")
    assert said.startswith("bad") and took < 10


@pytest.mark.parametrize("kind", ["jpeg", "progressive", "png", "transparent png"])
def test_timeout(recode, kind):
    """none of the steps holds it up for long, not even with 16 million pixels of noise"""
    noise = Image.fromarray(np.random.default_rng(1).integers(0, 256, (3900, 4000, 4), np.uint8))
    data = {"jpeg": lambda: save(noise.convert("RGB")),
            "progressive": lambda: save(noise.convert("RGB"), progressive=True),
            "png": lambda: save(noise.convert("RGB"), "PNG", compress_level=1),
            "transparent png": lambda: save(noise, "PNG", compress_level=1)}[kind]()
    for timeout in (0, 50, 700):
        for options in ({}, {"method": 6}, {"png_lossless": "true"}):
            start = time.monotonic()
            said, _ = recode.ask("convert", data, timeout=timeout, **options)
            over = time.monotonic() - start - timeout / 1000
            assert said == "stopped" or said.startswith("ok"), said
            # libwebp packs the transparency in one go: 4.3 s on GitHub's Intel/AMD machines
            assert over < (8 if "transparent" in kind else 1.5), (timeout, options, over)
