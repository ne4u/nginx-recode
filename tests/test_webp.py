"""The WebP filter, with real requests to coreX's Angie."""
import io
import os
import random
import re
import signal
import subprocess
import threading
import time

import pytest
from PIL import Image

import lab
import pictures as p
from lab import Client, wait_for
from pictures import photo, picture, save

WEBP = "image/avif,image/webp,image/apng,*/*;q=0.8"


class Site:
    """Angie before an upstream. <conf> goes into each location, <http> above."""

    def __init__(self, angie, upstream, conf="", http="", workers=2, modules=None, server=""):
        self.up = upstream
        self.s = angie(modules or [*lab.COREX, lab.RELEASE], f"""
            location / {{ proxy_pass http://127.0.0.1:{upstream.port}; proxy_http_version 1.1;
                          webp on; webp_min_length 100; {conf} }}
            location /files/ {{ webp on; webp_min_length 100; {conf} }}
            location /off/ {{ proxy_pass http://127.0.0.1:{upstream.port}/; proxy_http_version 1.1; }}
            location = /quick {{ return 200 quick; }}
            {server}""", http=f"""log_format w '$uri|$webp_status|$status|$request_method';
            access_log __LOG__ w; {http}""", workers=workers)
        self.port = self.s.port

    def page(self, uri, body, kind="image/jpeg", how="length", headers=()):
        self.up.pages[uri] = ([f"Content-Type: {kind}", *headers], body, how)

    def get(self, uri, accept=WEBP, **headers):
        c = Client(self.port)
        if accept:
            headers["Accept"] = accept
        r = c.send(uri, **headers).recv()
        c.close()
        return r

    def ask(self, uri):
        return Client(self.port).send(uri, Accept=WEBP)

    def log(self, n=1):
        """what became of the images, for the first <n> requests at least"""
        def read():
            at = self.s.root / "access.log"
            lines = [tuple(ln.split("|")) for ln in at.read_text().splitlines()] if at.exists() else []
            return lines if len(lines) >= n else None
        return wait_for(read, what=f"{n} lines in the log")

    def statuses(self, n=1):
        return [line[1] for line in self.log(n)]


@pytest.fixture
def site(angie, upstream):
    def start(*a, **kw):
        return Site(angie, upstream, *a, **kw)
    return start


def load(r):
    assert r.status == 200 and r.headers["Content-Type"] == "image/webp"
    assert r.body[:4] == b"RIFF" and int(r.headers["Content-Length"]) == len(r.body)
    return p.load(r.body)


def is_original(r, data, kind="image/jpeg"):
    return r.status == 200 and r.body == data and r.headers["Content-Type"] == kind


# ---------------------------------------------------------------- what it does

@pytest.mark.parametrize("fmt,kw,how", [
    ("JPEG", {}, "length"), ("JPEG", {"progressive": True}, "chunked"), ("PNG", {}, "length"), ("PNG", {}, "close")])
def test_convert(site, fmt, kw, how):
    s = site()
    im = photo(picture(1600, 1200))
    data, kind = save(im, fmt, **kw), f"image/{fmt.lower()}"
    s.page("/i", data, kind, how, ['ETag: "e"', "Accept-Ranges: bytes", "Content-MD5: x", "X-Other: y"])
    for _ in range(3):
        r = s.get("/i")
        out = load(r)
        assert out.size == im.size and p.alike(out, im) and len(r.body) < len(data)
        assert r.headers["Vary"] == "Accept" and r.headers["ETag"] == 'W/"e"' and r.headers["X-Other"] == "y"
        assert not r.headers["Accept-Ranges"] and not r.headers["Content-MD5"]
    r = s.get("/i", accept="image/png,image/*;q=0.8,*/*;q=0.5")
    assert is_original(r, data, kind) and r.headers["Vary"] == "Accept" and r.headers["ETag"] == '"e"'
    r = s.get("/off/i")
    assert is_original(r, data, kind) and not r.headers["Vary"]
    assert s.statuses(5) == ["CONVERTED", "HIT", "HIT", "-", "-"]


@pytest.mark.parametrize("extra", ["", "sendfile on; tcp_nopush on;", "aio threads; sendfile on;", "output_buffers 1 1k;",
                                   "directio 4k; aio threads;", "limit_rate 2m;"])
def test_files(site, extra):
    s = site(server=extra if "limit" not in extra else "", conf=extra if "limit" in extra else "")
    im = photo(picture(900, 700))
    (s.s.root / "www/files").mkdir(parents=True)
    (s.s.root / "www/files/i.jpg").write_bytes(save(im))
    for _ in range(2):
        r = s.get("/files/i.jpg")
        assert p.alike(load(r), im) and r.headers["ETag"].startswith('W/"') and r.headers["Last-Modified"]
        # it comes back with what we gave it
        assert s.get("/files/i.jpg", If_None_Match=r.headers["ETag"]).status == 304
    data = save(im)
    r = s.get("/files/i.jpg", Range="bytes=100-199")
    assert r.status == 206 and r.body == data[100:200] and r.headers["Vary"] == "Accept"
    assert is_original(s.get("/files/i.jpg", accept=None), data)
    head = Client(s.port).send("/files/i.jpg", method="HEAD", Accept=WEBP).recv()
    assert head.headers["Content-Type"] == "image/jpeg" and head.headers["Vary"] == "Accept"


@pytest.mark.parametrize("args", [["--http2-prior-knowledge"], ["-0"], ["--http1.1"]])
def test_protocols(site, args):
    s = site()
    im = photo(picture())
    s.page("/i", save(im), how="chunked")
    for _ in range(2):
        status, headers, body = s.s.get("/i", "-H", f"Accept: {WEBP}", *args)
        assert " 200" in status and p.alike(p.load(body), im)
        assert f"content-length: {len(body)}" in [h.lower() for h in headers]


def test_keepalive(site):
    s = site()
    ims = [photo(picture(300 + 20 * i, 200)) for i in range(4)]
    for i, im in enumerate(ims):
        s.page(f"/{i}", save(im))
    c = Client(s.port)
    for i in (0, 1, 1, 2, 0, 3):
        assert load(c.send(f"/{i}", Accept=WEBP).recv()).size == ims[i].size
        assert c.send("/quick").recv().body == b"quick"
    # several at once
    for i in range(4):
        c.send(f"/{i}", Accept=WEBP)
    got = b""
    while got.count(b"RIFF") < 4 or not got.count(b"\r\n\r\n") == 4:
        got += c.sock.recv(1 << 20)


def test_behind_a_cache(site):
    """nginx's cache keeps the original, for all clients"""
    s = site(conf="proxy_cache c; proxy_cache_valid 1h;", http="proxy_cache_path /tmp/c__PORT__ keys_zone=c:1m;")
    im = photo(picture(1200, 900))
    s.page("/i", save(im))
    for _ in range(2):
        assert p.alike(load(s.get("/i")), im)
        assert is_original(s.get("/i", accept="*/*"), save(im))
    assert s.up.hits == 1


def test_large_ones_through_small_buffers(site):
    s = site(conf="proxy_buffers 4 4k; proxy_buffer_size 4k; proxy_busy_buffers_size 8k;")
    slow = site(conf="proxy_buffering off;")
    im = photo(picture(2400, 1800))
    for x in (s, slow):
        for how in ("length", "chunked"):
            x.page("/i", save(im), how=how)
            assert p.alike(load(x.get("/i")), im)


def test_slices(site):
    """The slice module says 200 with the whole length, and gets all but the first slice with subrequests"""
    s = site(server="""
        location /whole/ { alias __ROOT__/www/files/; }
        location /sliced/ { slice 64k; proxy_set_header Range $slice_range; proxy_http_version 1.1;
                            proxy_pass http://127.0.0.1:__PORT__/whole/; webp on; webp_min_length 100; }""")
    (s.s.root / "www/files").mkdir(parents=True)
    for name, im in ("small", picture(300, 200)), ("large", picture(1600, 1200)):
        data = save(photo(im))
        assert (len(data) < 64 << 10) == (name == "small")
        (s.s.root / f"www/files/{name}.jpg").write_bytes(data)
        for _ in range(2):
            assert is_original(s.get(f"/sliced/{name}.jpg"), data), name


@pytest.mark.parametrize("where", ["add_before_body", "add_after_body"])
def test_nothing_comes_before_the_header(site, where):
    """Other modules may put subrequests into an image, too. Those must not reach a client that waits for a header."""
    s = site(server=f"""location /both/ {{ alias __ROOT__/www/files/; webp on; webp_min_length 100;
                        {where} /text; addition_types image/jpeg; }}
                        location = /text {{ return 200 "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nforged"; }}""")
    (s.s.root / "www/files").mkdir(parents=True)
    (s.s.root / "www/files/i.jpg").write_bytes(save(photo(picture(300, 200))))
    c = Client(s.port)
    c.sock.sendall(f"GET /both/i.jpg HTTP/1.1\r\nHost: a\r\nAccept: {WEBP}\r\n\r\n".encode())
    assert c.sock.recv(1000) == b""
    assert any("ahead of the header" in line for line in s.s.errors("alert"))


def test_vary_is_not_doubled(site):
    s = site()
    data = save(photo(picture()))
    for given, want in (("Accept-Encoding", ["Accept-Encoding", "Accept"]), ("Origin, accept", ["Origin, accept"]),
                        ("*", ["*"])):
        s.page("/i", data, headers=[f"Vary: {given}"])
        assert s.get("/i").headers.get_all("Vary") == want


# ---------------------------------------------------------------- what stays

def left_alone():
    ok = save(photo(picture()))
    return {
        "cut jpeg": ("image/jpeg", ok[:len(ok) // 2]),
        "cut png": ("image/png", save(picture(), "PNG")[:-3000]),
        "text": ("image/jpeg", lab.text(5000)),
        "cmyk": ("image/jpeg", save(picture().convert("CMYK"))),
        "larger as webp": ("image/jpeg", save(picture(), quality=1)),
        "too many pixels": ("image/png", save(Image.new("RGB", (5000, 5000)), "PNG")),
        "encoded": ("image/jpeg", ok, ["Content-Encoding: x"]),
        "no-transform": ("image/jpeg", ok, ["Cache-Control: public, No-Transform"]),
        "small": ("image/jpeg", ok[:99]),
        "very small": ("image/jpeg", ok[:3]),
        "empty": ("image/jpeg", b""),
        "other kind": ("application/octet-stream", ok),
    }


@pytest.mark.parametrize("how", ["length", "chunked"])
def test_left_alone(site, how):
    s = site()
    for i, (name, (kind, data, *headers)) in enumerate(left_alone().items()):
        s.page(f"/{i}", data, kind, how, *headers)
        for _ in range(2):
            assert is_original(s.get(f"/{i}"), data, kind), name
    # damaged ones are not tried twice
    assert set(s.statuses(24)) <= {"SKIPPED", "-"}
    s.page("/404", save(picture()), headers=["Status: 404 Not Found"])
    r = s.get("/404")
    assert r.status == 404 and r.body == save(picture())


def test_limits(site):
    data = save(photo(picture(1600, 1200)))
    s = site(conf="webp_max_length 50k;")
    for how in ("length", "chunked", "close"):
        s.page("/i", data, how=how)
        assert is_original(s.get("/i"), data)
    # with two, a request may get into the log before the one that came before it
    s = site(http="webp_memory 100k;", workers=1)
    small = save(photo(picture(200, 150)), quality=90)
    assert len(small) < 50_000
    s.page("/s", small)
    for how in ("length", "chunked"):
        s.page("/i", data, how=how)
        assert is_original(s.get("/i"), data)
        load(s.get("/s"))       # all of it was given back
    assert s.statuses(4) == ["BUSY", "CONVERTED", "BUSY", "HIT"]


@pytest.mark.parametrize("buffering", ["on", "off"])
@pytest.mark.parametrize("how", ["short", "cut", "stall"])
def test_server_breaks_off(site, upstream, how, buffering):
    """the client gets to know it, and what there is, as without us"""
    s = site(conf=f"proxy_buffering {buffering}; proxy_read_timeout 1s;",
             server=f"location /plain/ {{ proxy_pass http://127.0.0.1:{upstream.port}/; proxy_read_timeout 1s; "
                    f"proxy_http_version 1.1; proxy_buffering {buffering}; }}")
    data = save(photo(picture(1600, 1200)))
    s.page("/i", data, how=how)

    def raw(uri):
        c = Client(s.port).send(uri, Accept=WEBP)
        got = b""
        while part := c.sock.recv(1 << 20):
            got += part
        head, _, body = got.partition(b"\r\n\r\n")
        # we know in time that the connection will be closed
        if b"chunked" in head:      # their borders differ each time
            parts, rest = [], body
            while rest:
                size, _, rest = rest.partition(b"\r\n")
                assert int(size, 16), "it says that this was all"
                parts.append(rest[:int(size, 16)])
                rest = rest[int(size, 16) + 2:]
            body = b"".join(parts)
        return sorted(ln for ln in head.split(b"\r\n") if ln[:4] not in (b"Date", b"Vary", b"Conn")), body
    assert raw("/i") == raw("/plain/i")


def test_configuration_errors(angie, tmp_path):
    for line in ("webp_quality 101;", "webp_method 7;", "webp maybe;", "webp_threads 0;", "webp_cache 100k;",
                 "webp_timeout 0;", "webp_max_pixels 0;", "webp_max_length 2g;"):
        conf = tmp_path / "bad.conf"
        conf.write_text(f"load_module {lab.RELEASE}; events {{}} http {{ {line} server {{ }} }}")
        r = subprocess.run(["angie", "-t", "-c", conf], capture_output=True, text=True)
        assert r.returncode == 1 and "[emerg]" in r.stderr, line


# ---------------------------------------------------------------- waiting

def slow_picture(seed=0, side=3000):
    """takes seconds with method 6"""
    return save(photo(picture(side, side), seed), quality=90)


def test_other_traffic_does_not_wait(site):
    """photos of 12 megapixels are converted beside the worker's only thread, not on it"""
    s = site(conf="webp_timeout 25s;", workers=1)
    for i in range(3):
        s.page(f"/{i}", save(photo(picture(4000, 3000), i), quality=88))
    took, crowd = [], [s.ask(f"/{i}") for i in range(3)]
    ts = [threading.Thread(target=lambda c=c: (load(c.recv()), took.append(time.monotonic()))) for c in crowd]
    start = time.monotonic()
    [t.start() for t in ts]
    time.sleep(0.3)                 # until they are in
    times = []
    c = Client(s.port)
    while any(t.is_alive() for t in ts):
        if len(times) % 500 == 499:         # nginx ends it after 1000
            c.close()
            c = Client(s.port)
        t = time.monotonic()
        assert c.send("/quick").recv().body == b"quick"
        times.append(time.monotonic() - t)
        time.sleep(0.002)
    times.sort()
    print(f"conversions {min(took) - start:.2f} s, other requests: median {1000 * times[len(times) // 2]:.2f} ms, "
          f"99% {1000 * times[len(times) * 99 // 100]:.2f} ms, worst {1000 * times[-1]:.1f} ms of {len(times)}")
    assert len(took) == 3 and len(times) > 50 and times[len(times) * 99 // 100] < 0.02


@pytest.mark.parametrize("cache", ["32m", "0"])
def test_same_image_is_converted_once(site, cache):
    """those that come while it is on its way wait for it"""
    s = site(conf="webp_method 6; webp_timeout 25s;", http=f"webp_threads 1; webp_queue 2; webp_cache {cache};", workers=1)
    s.page("/first", slow_picture())
    s.page("/i", save(photo(picture())), how="chunked")
    first = s.ask("/first")             # keeps the thread busy
    time.sleep(0.4)
    crowd = [s.ask("/i") for _ in range(10)]
    time.sleep(0.3)
    for c in crowd[:3]:                 # also the one that began it
        c.close()
    got = [c.recv().body for c in crowd[3:]]
    assert len(set(got)) == 1 and p.load(got[0]).size == (640, 480)
    load(first.recv())
    load(s.get("/i"))
    log = [line[1] for line in s.log(12) if line[0] == "/i" and line[2] == "200"]
    assert sorted(log) == sorted(["CONVERTED"] + ["SHARED"] * 6 + ["HIT" if cache != "0" else "CONVERTED"])


def test_bytes_saved(site):
    """also when the WebP was there already, and not for what goes out as it came"""
    # two would write the log in any order: a response is logged after it is sent
    s = site(http="log_format s '$uri|$webp_saved'; access_log __ROOT__/saved.log s;", workers=1)
    image, small = save(photo(picture())), save(picture(), "PNG")[:200]
    s.page("/i", image)
    s.page("/damaged", small)
    got = [s.get("/i"), s.get("/i")]
    s.get("/i", accept="image/png")
    s.get("/damaged")
    Client(s.port).send("/i", method="HEAD", Accept=WEBP).recv()
    log = wait_for(lambda: (t := (s.s.root / "saved.log").read_text().splitlines())[4:] and t, what="5 lines")
    saved = len(image) - len(got[0].body)
    assert saved > 1000 and got[0].body == got[1].body
    assert log == [f"/i|{saved}"] * 2 + ["/i|-", "/damaged|-", "/i|-"]


def test_nobody_waits_any_more(site):
    """neither the thread nor the places are kept"""
    s = site(conf="webp_method 6; webp_timeout 25s;", http="webp_threads 1; webp_queue 1;", workers=1)
    s.page("/first", slow_picture(side=4000))
    s.page("/i", save(picture()))
    s.page("/j", save(photo(picture())))
    crowd = []
    for uri in ("/first", "/first", "/i"):
        crowd.append(s.ask(uri))
        time.sleep(0.4)
    assert s.get("/j").headers["Content-Type"] == "image/jpeg"      # all places taken
    [c.close() for c in crowd]
    start = time.monotonic()
    wait_for(lambda: s.get("/j").headers["Content-Type"] == "image/webp", what="the thread to come free")
    # all of /first takes more than 5 s, and /j up to 1 s where processors are few
    assert time.monotonic() - start < 3
    assert "BUSY" in s.statuses(5)


def test_timeout_and_later(site, upstream):
    """who waits for too long gets the original, and the next one the WebP"""
    s = site(conf="webp_method 6; webp_timeout 500ms;", http="webp_threads 1;", workers=1,
             server=f"location /patient/ {{ proxy_pass http://127.0.0.1:{upstream.port}; webp on; webp_method 6; "
                    "webp_timeout 25s; }")
    s.page("/patient/first", slow_picture())
    ims = [photo(picture(300 + i, 200)) for i in range(3)]
    for i, im in enumerate(ims):
        s.page(f"/{i}", save(im))
    first = s.ask("/patient/first")         # keeps the thread busy
    time.sleep(0.4)
    start = time.monotonic()
    crowd = [s.ask(f"/{i}") for i in range(3)]
    assert all(is_original(c.recv(), save(im)) for c, im in zip(crowd, ims))
    assert 0.4 < time.monotonic() - start < 1.2
    load(first.recv())
    wait_for(lambda: all(s.get(f"/{i}").headers["Content-Type"] == "image/webp" for i in range(3)))
    s.get("/0")         # the others may have waited for the conversion
    assert s.statuses(8)[:3] == ["TIMEOUT"] * 3 and "HIT" in s.statuses(8)


def test_too_slow_is_remembered(site):
    s = site(conf="webp_method 6; webp_timeout 150ms;", workers=1)
    data = slow_picture()
    s.page("/i", data)
    for want in (0.15, 0):
        start = time.monotonic()
        assert is_original(s.get("/i"), data)
        assert want <= time.monotonic() - start < want + 0.6
        time.sleep(1.2)
    assert s.statuses(2) == ["TIMEOUT", "SKIPPED"]


def test_too_slow_for_all(site):
    """who comes later waits less, as the conversion ends for both"""
    s = site(conf="webp_method 6; webp_timeout 1s;", workers=1)
    data = slow_picture()
    s.page("/i", data)
    first = s.ask("/i")
    time.sleep(0.3)
    assert is_original(s.get("/i"), data) and is_original(first.recv(), data)
    assert s.statuses(2) == ["TIMEOUT"] * 2


def test_before_nginx_gives_up(site):
    """a client that gets nothing for send_timeout is taken for gone"""
    s = site(conf="webp_method 6; webp_timeout 20s; send_timeout 1s;")
    data = slow_picture(side=3500)
    s.page("/i", data)
    assert is_original(s.get("/i"), data)


# ---------------------------------------------------------------- the worst

def test_crowd_and_aborts(site):
    """more at once than there are places, clients that leave, other traffic"""
    s = site(conf="webp_timeout 400ms;", http="webp_queue 3; webp_cache 1m; webp_memory 3m;")
    pics = [save(photo(picture(500 + 40 * i, 400))) for i in range(8)] + [save(picture())[:-3000]]
    for i, d in enumerate(pics):
        s.page(f"/{i}", d, how=("length", "chunked", "close")[i % 3])
    wrong, kinds, end = [], set(), time.monotonic() + 6

    def go(k):
        rnd = random.Random(k)
        while time.monotonic() < end:
            i = rnd.randrange(len(pics))
            c = Client(s.port, rcvbuf=rnd.choice((None, 4096)))
            c.send(f"/{i}", Accept=WEBP)
            if rnd.random() < 0.3:
                time.sleep(rnd.random() * 0.05)
                c.close()
                continue
            try:
                r = c.recv()
                if r.headers["Content-Type"] == "image/webp":
                    kinds.add("webp")
                    if load(r).size != (500 + 40 * i, 400):
                        wrong.append("another image")
                elif r.body != pics[i]:
                    wrong.append(f"{i}: damaged")
                else:
                    kinds.add("jpeg")
            except Exception as e:
                wrong.append(repr(e))
            c.close()
    ts = [threading.Thread(target=go, args=(k,)) for k in range(16)]
    before = s.s.workers()
    [t.start() for t in ts]
    while any(t.is_alive() for t in ts):
        assert s.get("/quick").body == b"quick"
        time.sleep(0.01)
    assert not wrong, wrong[:5]
    assert kinds == {"webp", "jpeg"} and s.s.workers() == before
    print({k: s.statuses().count(k) for k in set(s.statuses())})
    assert not s.s.errors("crit|alert|emerg")
    # everything was given back
    s.page("/new", save(photo(picture(333, 222))))
    wait_for(lambda: s.get("/new").headers["Content-Type"] == "image/webp")


@pytest.mark.parametrize("version", [2, 3])
def test_streams_and_resets(site, certificate, version):
    s = site(conf="webp_method 5;", workers=1,
             # nginx keeps a QUIC connection whose client was killed for that long
             server=f"listen 127.0.0.1:__PORT__ quic; {certificate} keepalive_timeout 2s;" if version == 3 else "")
    for i in range(20):
        s.page(f"/{i}", save(photo(picture(600 + i, 400))))
    for i, data in enumerate(lab.streams(s.s, f"Accept: {WEBP}", version)):
        im = p.load(data)
        assert im.format == "WEBP" and im.size == (600 + i, 400)


def test_reload_quit_and_crash(site):
    """conversions go on through a reload, and the images outlast it, and a crash"""
    s = site(conf="webp_method 6; webp_timeout 20s;", workers=2)
    im = photo(picture())
    s.page("/i", save(im))
    load(s.get("/i"))
    s.page("/slow", slow_picture(side=2500))
    waiting = s.ask("/slow")
    time.sleep(0.4)
    s.s.reload_now()
    load(waiting.recv())
    load(s.get("/slow"))
    s.s.killed = 2
    for pid in s.s.workers():
        os.kill(pid, signal.SIGKILL)
    wait_for(lambda: len(s.s.workers()) == 2)
    wait_for(lambda: s.s.answers())
    load(s.get("/i"))
    assert s.statuses(4) == ["CONVERTED", "CONVERTED", "HIT", "HIT"]
    # and a fast end does not wait for it
    s.page("/last", slow_picture(5, side=4000))
    last = s.ask("/last")
    time.sleep(0.3)
    start = time.monotonic()
    s.s.proc.send_signal(signal.SIGTERM)
    s.s.proc.wait(10)
    assert time.monotonic() - start < 3
    last.close()


def test_panic_in_a_conversion(site):
    s = site(modules=[*lab.COREX, lab.HOOKS])
    im = photo(picture())
    s.page("/i", save(im))
    before = s.s.workers()
    for place in ("webp-header", "webp-body", "convert"):
        assert is_original(s.get(f"/i?recode-panic={place}"), save(im)), place
    assert s.s.workers() == before
    assert len(s.s.errors("alert")) >= 3
    s.page("/j", save(photo(picture(300, 200))))
    load(s.get("/j"))


def test_behind_an_agent(site, agent):
    """xngin holds the response, and the agent sees the original"""
    a = agent({"default": {"action": "allow"}, "res_default": {"action": "allow"}})
    s = site(conf="xngin_enable on; xngin_group g; xngin_timeout 5s; xngin_response on; xngin_res_body_max 9m;",
             http=f"xngin_agent_group g {{ server {a.addr}; keepalive 1; }}")
    im = photo(picture(1000, 800))
    for how in ("length", "chunked"):
        s.page("/i", save(im), how=how)
        for _ in range(2):
            assert p.alike(load(s.get("/i")), im)
    assert {t["content_type"] for t in a.responses(4)} == {"image/jpeg"}
    s.page("/bad", save(im)[:-500])
    assert is_original(s.get("/bad"), save(im)[:-500])


def test_nothing_leaks(site):
    s = site(workers=1, http="webp_cache 1m;")
    good, bad = save(photo(picture(900, 700))), save(photo(picture(1600, 1200)))[:-2000]
    s.page("/bad", bad)
    pid, = s.s.workers()

    def held():
        return int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{pid}/status").read())[1]) >> 10

    def round_():
        for i in range(40):
            s.page(f"/{i}", good + bytes([i]))
            s.get(f"/{i}")
            s.get("/bad")
            s.ask(f"/{i}").close()
    round_()
    before = held()
    round_()
    round_()
    print(f"{before} MB, then {held()} MB")
    assert held() - before < 15


def test_cache_takes_memory_as_it_fills(site):
    s = site(workers=1, http="webp_cache 64m;")

    def held():
        """MB of the cache that are in use, as the system sees it"""
        pid, = s.s.workers()
        maps = re.findall(r"^\S+ rw-s .*\nSize:\s+(\d+) kB\n(?:.*\n)*?Rss:\s+(\d+) kB", open(f"/proc/{pid}/smaps").read(), re.M)
        rss, = [int(rss) for size, rss in maps if int(size) == 64 << 10]
        return rss / 1024
    assert held() < 1
    data = photo(picture(900, 700))
    total = 0
    for i in range(12):
        s.page(f"/{i}", save(data, quality=95 - i))
        total += len(s.get(f"/{i}").body)
    assert s.statuses(12) == ["CONVERTED"] * 12
    assert total / (1 << 20) < held() < 1 + 1.2 * total / (1 << 20)
    s.s.reload()                # keeps them, and does not go through all of it either
    assert held() < 1
    s.get("/3")
    assert s.statuses(13)[-1] == "HIT"


# ---------------------------------------------------------------- animations

def movie(n=8, size=(320, 240), fmt="GIF", step=0):
    d = photo(picture(*size), step)
    ims = [p.offset(d, 31 * i, 17 * i) for i in range(n)]
    if fmt == "GIF":
        ims = [i.quantize(64) for i in ims]
    return save(ims[0], fmt, save_all=True, append_images=ims[1:], duration=[50 + 10 * i for i in range(n)], loop=0)


@pytest.mark.parametrize("how", ["length", "chunked"])
@pytest.mark.parametrize("fmt,kind", [("GIF", "image/gif"), ("PNG", "image/png"), ("PNG", "image/apng")])
def test_animations(site, fmt, kind, how):
    s = site(conf="webp_timeout 25s;")
    data = movie(fmt=fmt)
    s.page("/i", data, kind, how)
    for _ in range(2):
        r = s.get("/i")
        out = load(r)
        assert out.n_frames == 8 and out.size == (320, 240) and out.info["loop"] == 0 and len(r.body) < len(data)
        times = []
        for i in range(8):
            out.seek(i)
            out.load()
            times.append(out.info["duration"])
        assert times == [50 + 10 * i for i in range(8)]
    r = s.get("/i", accept="image/*")
    assert is_original(r, data, kind) and r.headers["Vary"] == "Accept"
    assert s.statuses(3) == ["CONVERTED", "HIT", "-"]


def test_animation_limits(site, upstream):
    data, still = movie(4, (100, 80)), save(photo(picture()).quantize(200), "GIF")
    s = site(conf="webp_animation_max_pixels 31999;",
             server=f"location /more/ {{ proxy_pass http://127.0.0.1:{upstream.port}/; webp on; webp_min_length 100; "
                    "webp_animation_max_pixels 32000; }")
    s.page("/m", data, "image/gif")
    s.page("/s", still, "image/gif")
    # each setting has its own place in the cache
    for _ in range(2):
        assert is_original(s.get("/m"), data, "image/gif")
        load(s.get("/more/m"))
        load(s.get("/s"))
    bad = movie(12)[:-3000]
    s.page("/bad", bad, "image/gif")
    assert is_original(s.get("/bad"), bad, "image/gif")


def test_slow_animation(site):
    """is given up in the middle of the work, and that is remembered"""
    s = site(conf="webp_method 6; webp_timeout 300ms;", http="webp_threads 1;", workers=1)
    data = movie(15, (480, 270))
    s.page("/i", data, "image/gif")
    s.page("/j", save(picture()))
    start = time.monotonic()
    assert is_original(s.get("/i"), data, "image/gif")
    assert 0.25 < time.monotonic() - start < 1
    wait_for(lambda: s.get("/j").headers["Content-Type"] == "image/webp")
    assert time.monotonic() - start < 2
    start = time.monotonic()
    assert is_original(s.get("/i"), data, "image/gif")
    assert time.monotonic() - start < 0.2
