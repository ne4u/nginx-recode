"""zstd and brotli, and files that were compressed before, in coreX's Angie."""
import gzip
import json
import os
import random
import re
import signal
import struct
import subprocess
import threading
import time
from http.client import IncompleteRead

import brotli
import pytest
import zstandard

import lab
from lab import Client, Unpack, wait_for

ALL = "gzip, deflate, br, zstd"
# levels that go to a thread, and some that do not
LEVELS = {"zstd": (1, 3, 19), "br": (0, 4, 11)}


def page(n, seed=0):
    """n bytes like those of a page: words that repeat, numbers that do not"""
    rnd = random.Random(seed)
    out, size = [], 0
    while size < n:
        out.append(f'<li class="item-{rnd.randrange(64)}"><a href="/p/{rnd.getrandbits(32):x}">entry</a></li>\n')
        size += len(out[-1])
    return "".join(out).encode()[:n]


def unpack(r):
    if r.headers["Content-Encoding"] == "gzip":
        return gzip.decompress(r.body)
    u = Unpack(r.headers["Content-Encoding"])
    body = u.feed(r.body)
    assert u.ended(), "it does not end"
    return body


class Site:
    """Angie before an upstream. <conf> goes into each location, <http> above."""

    def __init__(self, angie, upstream, conf="", http="", workers=2, modules=None, server=""):
        self.up = upstream
        self.s = angie(modules or [*lab.COREX, lab.RELEASE], f"""
            default_type text/html; {conf}
            location / {{ proxy_pass http://127.0.0.1:{upstream.port}; proxy_http_version 1.1; }}
            location /unbuffered/ {{ proxy_pass http://127.0.0.1:{upstream.port}; proxy_http_version 1.1; proxy_buffering off; }}
            location /cached/ {{ proxy_pass http://127.0.0.1:{upstream.port}; proxy_cache c; proxy_cache_valid 1h; }}
            location /files/ {{ }}
            location /plain/ {{ proxy_pass http://127.0.0.1:{upstream.port}/; proxy_http_version 1.1;
                                zstd off; brotli off; gzip off; }}
            location = /quick {{ zstd off; brotli off; return 200 quick; }}
            {server}""", http=f"""zstd on; brotli on; gzip on; gzip_vary on; proxy_cache_path __ROOT__/cache keys_zone=c:1m;
            log_format c '$uri|$compress_ratio|$compress_in|$compress_out|$status'; access_log __LOG__ c; {http}""",
                       workers=workers)
        self.port, self.www = self.s.port, self.s.root / "www"

    def page(self, uri, body, kind="text/html", how="length", headers=()):
        self.up.pages[uri] = ([f"Content-Type: {kind}", *headers], body, how)

    def file(self, name, body):
        f = self.www / "files" / name
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_bytes(body)
        os.utime(f, (10**9, 10**9))

    def ask(self, uri, accept=ALL, client=None, **headers):
        if accept is not None:
            headers["Accept_Encoding"] = accept
        return (client or Client(self.port)).send(uri, **headers)

    def get(self, uri, accept=ALL, **kw):
        c = self.ask(uri, accept, **kw)
        r = c.recv()
        if "client" not in kw:
            c.close()
        return r

    def said(self, what):
        """how often the module wrote that into the debug log"""
        return self.s.log.read_text(errors="replace").count(f"recode compress: {what}")

    def log(self, n):
        def read():
            at = self.s.root / "access.log"
            lines = [ln.split("|") for ln in at.read_text().splitlines()] if at.exists() else []
            return lines if len(lines) >= n else None
        return wait_for(read, what=f"{n} lines in the log")


@pytest.fixture
def site(angie, upstream):
    def start(*a, **kw):
        return Site(angie, upstream, *a, **kw)
    return start


def level(encoding, n):
    return {"zstd": f"brotli off; zstd_comp_level {n};", "br": f"zstd off; brotli_comp_level {n};"}[encoding]


# ---------------------------------------------------------------- which, and when

def test_choice(site):
    """by the client's weights, then zstd before brotli before gzip"""
    s = site()
    body = page(20_000)
    s.page("/i", body, headers=['ETag: "e"', "Accept-Ranges: bytes", "X-Other: y"])
    for accept, want in ((ALL, "zstd"), ("br, zstd", "zstd"), ("gzip, br", "br"), ("gzip", "gzip"), ("zstd", "zstd"),
                         ("zstd;q=0.5, br;q=0.8", "br"), ("zstd;q=0, br", "br"), ("br;q=0, zstd;q=0, gzip", "gzip"),
                         ("*", "zstd"), ("ZSTD", "zstd"), ("identity", None), ("", None), (None, None),
                         ("xzstd, brx", None), ("br;q=nonsense", None)):
        r = s.get("/i", accept)
        assert (r.status, r.headers["Content-Encoding"]) == (200, want), accept
        assert unpack(r) == body and r.headers["Vary"] == "Accept-Encoding" and r.headers["X-Other"] == "y"
        if want:
            assert len(r.body) < len(body) / 3 and r.headers["ETag"] == 'W/"e"'
            assert not r.headers["Content-Length"] and not r.headers["Accept-Ranges"]
        else:
            assert r.headers["ETag"] == '"e"' and int(r.headers["Content-Length"]) == len(body)


def test_two_lines_of_accept_encoding(site):
    s = site()
    s.page("/i", page(5000))
    _, headers, _ = s.s.get("/i", "-H", "Accept-Encoding: gzip", "-H", "Accept-Encoding: br")
    assert "Content-Encoding: br" in headers


def test_left_alone(site):
    s = site(conf="zstd_min_length 1000; brotli_min_length 500; zstd_types text/css; brotli_types text/css text/x; gzip off;")
    body = page(5000)
    for name, kind, size, headers, want in (
            ("html", "text/html", 5000, (), "zstd"), ("charset", "text/css; charset=utf-8", 5000, (), "zstd"),
            ("brotli only", "text/x", 5000, (), "br"), ("type", "image/png", 5000, (), None),
            ("small", "text/html", 499, (), None), ("small for zstd", "text/html", 700, (), "br"),
            ("encoded", "text/html", 5000, ("Content-Encoding: x",), "x"),
            ("404", "text/html", 5000, ("Status: 404 Not Found",), "zstd"),
            ("403", "text/html", 5000, ("Status: 403 Forbidden",), "zstd"),
            ("500", "text/html", 5000, ("Status: 500 No",), None),
            ("206", "text/html", 5000, ("Status: 206 Partial Content", "Content-Range: bytes 0-4999/9999"), None)):
        s.page("/i", body[:size], kind, headers=headers)
        r = s.get("/i")
        assert r.headers["Content-Encoding"] == want, name
        assert (r.body if want in (None, "x") else unpack(r)) == body[:size], name
    s.page("/i", body)
    # as with GET, but without the length, which is not known
    head = Client(s.port).send("/i", method="HEAD", Accept_Encoding=ALL).recv()
    assert head.headers["Content-Encoding"] == "zstd" and not head.headers["Content-Length"] and not head.body


def test_configuration(angie, tmp_path):
    def check(line):
        conf = tmp_path / "try.conf"
        conf.write_text(f"load_module {lab.RELEASE}; events {{}} error_log {tmp_path}/e.log; pid {tmp_path}/pid; "
                        f"http {{ access_log off; {line} server {{ }} }}")
        r = subprocess.run(["angie", "-t", "-c", conf], capture_output=True, text=True)
        return r.returncode, r.stderr
    for bad in ("zstd maybe;", "zstd_comp_level 23;", "zstd_comp_level x;", "zstd_comp_level 1; zstd_comp_level 2;",
                "brotli_comp_level 12;", "brotli_comp_level -1;", "zstd_window 16m;", "zstd_window 3k;",
                "brotli_window 32m;", "brotli_window 512;", "zstd_buffers 0 4k;", "brotli_buffers 4 1;",
                "zstd_static perhaps;", "compress_threads 65;", "server { compress_threads 1; }"):
        code, said = check(bad)
        assert code == 1 and "[emerg]" in said, bad
    # what coreX writes, and what its users may have written for the modules before
    for good in ("zstd on; zstd_comp_level 3; zstd_min_length 256; zstd_types text/css application/json;",
                 "brotli on; brotli_comp_level 0; brotli_window 4096k; brotli_min_length 256; brotli_types *;",
                 "zstd_comp_level -5; zstd_buffers 32 4k; brotli_buffers 16 8k; brotli_window 16m; zstd_window 8m;",
                 "brotli_static always; zstd_static on; compress_threads 0;",
                 "zstd_types text/html; server { location / { if ($arg_a) { zstd off; brotli on; } } }"):
        code, said = check(good)
        assert code == 0 and "[emerg]" not in said, (good, said)


# ---------------------------------------------------------------- bodies

@pytest.mark.parametrize("encoding,n", [(e, n) for e, ns in LEVELS.items() for n in ns])
def test_all_sizes_from_everywhere(site, encoding, n):
    s = site(conf=f"{level(encoding, n)} gzip off; zstd_min_length 0; brotli_min_length 0;")
    for size in (0, 1, 100, 8192, 33_000, 70_000, 400_000 if n > 5 else 3_000_000):
        body = page(size, size)
        s.file("i.html", body)
        for how in ("length", "chunked", "close"):
            for at in ("/i", "/unbuffered/i", f"/cached/{size}-{how}"):
                s.page(at, body, how=how)
                r = s.get(at)
                assert r.headers["Content-Encoding"] == encoding, (size, how, at)
                assert unpack(r) == body, (size, how, at)
        assert unpack(s.get("/files/i.html")) == body, size
    # what takes long, and only that: with brotli 4, the end of a large one
    assert bool(s.said("to a thread")) == (n > 5 or (encoding, n) == ("br", 4))


@pytest.mark.parametrize("extra", ["sendfile on; tcp_nopush on;", "aio threads; sendfile on;", "output_buffers 1 1k;",
                                   "directio 4k; aio threads;", "limit_rate 3m;", "postpone_output 0;",
                                   "zstd_buffers 1 64; brotli_buffers 1 64;", "zstd_buffers 2 4k; brotli_buffers 2 1m;",
                                   "zstd_window 1k; brotli_window 1k;"])
@pytest.mark.parametrize("encoding,n", [("zstd", 3), ("br", 4), ("br", 11)])
def test_files(site, extra, encoding, n):
    s = site(conf=f"{level(encoding, n)} {extra}")
    body = page(300_000)
    s.file("i.html", body)
    r = s.get("/files/i.html")
    assert unpack(r) == body and r.headers["ETag"].startswith('W/"')
    assert s.get("/files/i.html", If_None_Match=r.headers["ETag"]).status == 304


def test_what_cannot_get_smaller(site):
    s = site()
    body = random.Random(1).randbytes(300_000)
    for accept in "zstd", "br":
        for how in "length", "chunked":
            s.page("/i", body, how=how)
            r = s.get("/i", accept)
            assert unpack(r) == body and len(r.body) < len(body) * 1.01


@pytest.mark.parametrize("encoding,n", [("zstd", 3), ("br", 11)])
@pytest.mark.parametrize("args", [["--http2-prior-knowledge"], ["-0"], ["--http1.1"]])
def test_protocols(site, args, encoding, n):
    s = site(conf=level(encoding, n))
    body = page(200_000)
    s.page("/i", body, how="chunked")
    status, headers, got = s.s.get("/i", "-H", f"Accept-Encoding: {encoding}", *args)
    u = Unpack(encoding)
    assert " 200" in status and u.feed(got) == body and u.ended()
    assert f"content-encoding: {encoding}" in [h.lower() for h in headers]


def test_keepalive(site):
    s = site()
    for i in range(6):
        s.page(f"/{i}", page(3000 * 5**i, i), how=("length", "chunked")[i % 2])
    c = Client(s.port)
    for i, accept in ((0, "zstd"), (1, "br"), (5, "zstd"), (0, None), (5, "br"), (4, "gzip"), (3, "br"), (2, "zstd")):
        assert unpack(s.get(f"/{i}", accept, client=c)) == page(3000 * 5**i, i)


@pytest.mark.parametrize("encoding,n", [("zstd", 3), ("zstd", 19), ("br", 4), ("br", 11)])
def test_slow_client(site, encoding, n):
    """it gets all, and other clients of the worker do not wait for it"""
    s = site(conf=f"{level(encoding, n)} zstd_buffers 2 4k; brotli_buffers 2 4k;", workers=1)
    body = random.Random(1).randbytes(300_000).hex().encode()
    s.page("/i", body, how="chunked")
    c = Client(s.port, rcvbuf=4096)
    r = s.ask("/i", client=c).head()
    got = b""
    for _ in range(20):
        got += r.read(5000)
        assert s.get("/quick").body == b"quick"
        time.sleep(0.02)
    u = Unpack(encoding)
    assert u.feed(got + r.read()) == body and u.ended()


@pytest.mark.parametrize("encoding,n", [("zstd", 3), ("br", 4), ("br", 11)])
@pytest.mark.parametrize("at", ["/unbuffered/i", "/i"])
def test_a_page_that_comes_slowly(site, encoding, n, at):
    """without buffering, the client gets each part when it is there"""
    s = site(conf=level(encoding, n))
    parts, more = [page(n, n) for n in (10, 3000, 40_000, 5, 90_000)], threading.Semaphore(1)

    def send(c):
        for p in parts:
            assert more.acquire(timeout=10)
            c.sendall(b"%x\r\n" % len(p) + p + b"\r\n")
        c.sendall(b"0\r\n\r\n")
    s.page(at, send)
    c = s.ask(at, encoding)
    if at == "/i":                  # nginx holds back what is small, even the header
        more.release(len(parts))
    r = c.head()
    u, got = Unpack(encoding), b""
    for i in range(len(parts)):
        while at != "/i" and len(got) < sum(map(len, parts[:i + 1])):
            new = r.read1()
            assert new, "it ended"
            got += u.feed(new)
        more.release()
    got += u.feed(r.read())
    assert got == b"".join(parts) and u.ended()


@pytest.mark.parametrize("buffering", ["on", "off"])
@pytest.mark.parametrize("how", ["short", "cut", "stall"])
@pytest.mark.parametrize("encoding,n", [("zstd", 3), ("br", 11)])
def test_server_breaks_off(site, how, buffering, encoding, n):
    """the client gets what there is, and to know that it is not all"""
    s = site(conf=f"{level(encoding, n)} proxy_buffering {buffering}; proxy_read_timeout 1s;")
    body = page(300_000)
    s.page("/i", body, how=how)
    start = time.monotonic()
    c = s.ask("/i", encoding)
    got = b""
    while part := c.sock.recv(1 << 20):
        got += part
    assert time.monotonic() - start < 3
    head, _, rest = got.partition(b"\r\n\r\n")
    assert f"Content-Encoding: {encoding}".encode() in head
    u, out = Unpack(encoding), b""
    while rest:
        size, _, rest = rest.partition(b"\r\n")
        assert int(size, 16), "it says that this was all"
        out += u.feed(rest[:int(size, 16)])
        rest = rest[int(size, 16) + 2:]
    assert not u.ended() and body.startswith(out) and len(out) >= 100_000


def test_parts_of_a_page(site):
    """includes are compressed with the page, not one by one"""
    s = site(conf="ssi on;")
    s.page("/i", b"<p>one</p><!--# include virtual=\"/a\" --><p>two</p><!--# include virtual=\"/b\" -->" + page(9000), how="chunked")
    s.page("/a", page(200_000, 1))
    s.page("/b", page(50, 2))
    want = b"<p>one</p>" + page(200_000, 1) + b"<p>two</p>" + page(50, 2) + page(9000)
    for accept in "zstd", "br", None:
        r = s.get("/i", accept)
        assert r.headers["Content-Encoding"] == accept and unpack(r) == want


def test_parts_of_a_page_with_threads(site):
    s = site(conf="ssi on; zstd_comp_level 19; brotli_comp_level 11;")
    s.page("/i", page(70_000) + b"<!--# include virtual=\"/a\" --><p>two</p><!--# include virtual=\"/b\" -->", how="chunked")
    s.page("/a", page(100_000, 1))
    s.page("/b", page(50_000, 2), how="chunked")
    want = page(70_000) + page(100_000, 1) + b"<p>two</p>" + page(50_000, 2)
    for accept in "zstd", "br":
        assert unpack(s.get("/i", accept)) == want
    assert s.said("to a thread")


# ---------------------------------------------------------------- next to others

def test_images_are_not_compressed_but_drawings_are(site):
    import pictures as p
    s = site(conf="webp on; webp_min_length 100; zstd_types image/svg+xml;")
    s.page("/photo", p.save(p.photo(p.picture(900, 700))), "image/jpeg")
    s.page("/drawing", page(5000), "image/svg+xml")
    r = s.get("/photo", Accept="image/webp")
    assert r.headers["Content-Type"] == "image/webp" and not r.headers["Content-Encoding"] and p.load(r.body)
    r = s.get("/drawing", Accept="image/webp")
    assert r.headers["Content-Encoding"] == "zstd" and unpack(r) == page(5000)


def test_behind_an_agent(site, agent):
    """xngin holds the response, and the agent sees it uncompressed"""
    a = agent({"default": {"action": "allow"}, "res_default": {"action": "allow"}})
    s = site(conf="xngin_enable on; xngin_group g; xngin_timeout 5s; xngin_response on; xngin_res_body_max 1m; "
                  "zstd_comp_level 19;",
             http=f"xngin_agent_group g {{ server {a.addr}; keepalive 1; }}")
    for how in ("length", "chunked"):
        s.page("/i", page(200_000), how=how)
        for accept in "zstd", "br":
            assert unpack(s.get("/i", accept)) == page(200_000)
    assert "content-encoding" not in str(a.responses(4)).lower()


@pytest.mark.skipif(not lab.OLD, reason="this image does not have them any more")
@pytest.mark.parametrize("ours", ["first", "last"])
def test_next_to_the_modules_it_replaces(site, ours):
    """who comes first gets the directives"""
    old = [*lab.COREX, *lab.OLD]
    s = site(modules=[lab.RELEASE, *old] if ours == "first" else [*old, lab.RELEASE])
    s.page("/i", page(50_000))
    for accept in "zstd", "br", "gzip":
        r = s.get("/i", accept)
        assert r.headers["Content-Encoding"] == accept and unpack(r) == page(50_000)
    assert ("recode compress" in s.s.log.read_text())
    assert (s.log(3)[0][1] == "-") == (ours == "last")


def test_variables(site):
    # two would write the log in any order: a response is logged after it is sent
    s = site(workers=1)
    body = page(60_000)
    s.page("/i", body)
    s.page("/chunked", body, how="chunked")
    sizes = [len(s.get("/i", "zstd").body), len(s.get("/chunked", "br").body)]
    s.get("/i", None)
    s.get("/i", "gzip")
    lines = s.log(4)
    for line, size in zip(lines, sizes):
        assert line[2:4] == ["60000", str(size)] and abs(float(line[1]) - 60_000 / size) < 0.011
    assert [ln[1:4] for ln in lines[2:]] == [["-"] * 3] * 2


SAVED = """log_format s '$uri|$compress_saved|$gzip_saved|$status'; access_log __ROOT__/saved.log s;
           metric_zone saved:1m gauge;"""


def test_bytes_saved(site):
    """what Angie's metric module adds up"""
    # two would write the log in any order: a response is logged after it is sent
    s = site(http=SAVED, conf="metric saved ours=$compress_saved; metric saved gzip=$gzip_saved; zstd_min_length 1;",
             server="location /status/ { api /status/; }", workers=1)
    body, noise = page(60_000), random.Random(1).randbytes(200)
    s.page("/i", body)
    s.page("/chunked", body, how="chunked")
    s.page("/noise", noise)
    ours = [s.get("/i", "zstd"), s.get("/chunked", "br"), s.get("/noise", "zstd")]
    others = [s.get("/i", "gzip"), s.get("/chunked", "gzip")]
    s.get("/i", None)
    Client(s.port).send("/i", method="HEAD", Accept_Encoding=ALL).recv()

    assert len(ours[2].body) > 200      # which must not make the sum smaller
    ours = [60_000 - len(ours[0].body), 60_000 - len(ours[1].body), 0]
    others = [60_000 - len(r.body) for r in others]
    log = wait_for(lambda: (t := (s.s.root / "saved.log").read_text().splitlines())[6:] and t, what="7 lines")
    log = [ln.split("|") for ln in log]
    assert [ln[1:3] for ln in log[:3]] == [[str(n), "-"] for n in ours]
    # what was sent has the marks between the chunks, too
    assert all(ln[1] == "-" and 0 < n - int(ln[2]) < 40 for ln, n in zip(log[3:5], others, strict=True)), (log, others)
    assert [ln[1:3] for ln in log[5:]] == [["-", "-"]] * 2

    metrics = json.loads(s.get("/status/http/metric_zones/saved/metrics", None).body)
    assert metrics == {"ours": sum(ours), "gzip": sum(int(ln[2]) for ln in log[3:5])}


# ---------------------------------------------------------------- compressed before

def packed(encoding, body):
    return zstandard.ZstdCompressor().compress(body) if encoding == "zstd" else brotli.compress(body)


def test_precompressed(site):
    s = site(conf="zstd_static on; brotli_static on; gzip_static on;")
    body = page(30_000)
    s.file("a.html", body)
    s.file("a.html.zst", packed("zstd", body))
    s.file("a.html.br", packed("br", body))
    s.file("a.html.gz", gzip.compress(body))
    s.file("b.html", body)
    s.file("b.html.br", packed("br", body))
    s.file("only.css.br", packed("br", body))
    s.file("empty.html", b"")
    s.file("empty.html.zst", b"")
    (s.www / "files/dir.html.br").mkdir()
    s.file("dir.html", body)
    for uri, accept, want in (("a.html", ALL, "zstd"), ("a.html", "gzip, br", "br"), ("a.html", "gzip", "gzip"),
                              ("a.html", "zstd;q=0.1, br", "br"), ("b.html", "br", "br"), ("b.html", "br, zstd;q=0.9", "br")):
        r = s.get(f"/files/{uri}", accept)
        assert r.headers["Content-Encoding"] == want and unpack(r) == body, (uri, accept)
        assert r.headers["Vary"] == "Accept-Encoding" and r.headers["Content-Type"] == "text/html"
        # from the file, not on the fly
        assert int(r.headers["Content-Length"]) == len(r.body) and not r.headers["ETag"].startswith("W/"), (uri, accept)
        assert s.get(f"/files/{uri}", accept, If_None_Match=r.headers["ETag"]).status == 304
        part = s.get(f"/files/{uri}", accept, Range="bytes=10-99")
        assert part.status == 206 and part.body == r.body[10:100]
        head = Client(s.port).send(f"/files/{uri}", method="HEAD", Accept_Encoding=accept).recv()
        assert head.headers["Content-Encoding"] == want and head.headers["Content-Length"] == str(len(r.body))
    # zstd before a brotli file that the client wants as much: it takes the file that there is
    assert "Content-Length" in s.get("/files/b.html").headers
    r = s.get("/files/a.html", None)
    assert r.body == body and r.headers["Vary"] == "Accept-Encoding" and not r.headers["Content-Encoding"]
    assert unpack(s.get("/files/dir.html", "br")) == body
    assert s.get("/files/none.html").status == 404
    r = s.get("/files/empty.html")
    assert r.status == 200 and r.body == b"" and r.headers["Content-Length"] == "0"
    r = s.get("/files/only.css", "br")
    assert r.status == 200 and unpack(r) == body
    assert s.get("/files/only.css", None).status == 404
    # to POST to a file is as wrong as ever
    assert Client(s.port).send("/files/a.html", method="POST", Accept_Encoding=ALL, Content_Length=0).recv().status == 405


def test_precompressed_always_and_off(site):
    s = site(server="location /files/always/ { zstd_static always; zstd off; brotli off; gzip off; }")
    body = page(3000)
    s.file("always/a.html.zst", packed("zstd", body))
    s.file("a.html", body)
    s.file("a.html.zst", b"nonsense")
    for accept in ALL, "gzip", None:
        r = s.get("/files/always/a.html", accept)
        assert r.headers["Content-Encoding"] == "zstd" and unpack(r) == body
    assert unpack(s.get("/files/a.html")) == body


def test_precompressed_with_open_files(site):
    s = site(conf="zstd_static on; open_file_cache max=10; open_file_cache_errors on; sendfile on; tcp_nopush on; "
                  "disable_symlinks on;")
    body = page(400_000)
    s.file("a.html", body)
    s.file("a.html.zst", packed("zstd", body))
    s.file("b.html", body)
    (s.www / "files/b.html.zst").symlink_to("a.html.zst")
    for _ in range(3):
        assert "Content-Length" in s.get("/files/a.html").headers
        assert unpack(s.get("/files/a.html")) == body
        assert unpack(s.get("/files/b.html")) == body
    assert any("b.html.zst" in e for e in s.s.errors("error"))


# ---------------------------------------------------------------- threads

@pytest.mark.parametrize("conf", ["zstd_comp_level 19; brotli off;", "zstd off; brotli_comp_level 11;"])
def test_other_traffic_does_not_wait(site, conf):
    s = site(conf=conf, workers=1)
    for i in range(3):
        s.page(f"/{i}", page(1_500_000, i), how=("length", "chunked")[i % 2])
    s.file("i.html", page(1_500_000, 3))
    took, crowd = [], [s.ask(uri) for uri in ("/0", "/1", "/2", "/files/i.html")]
    ts = [threading.Thread(target=lambda c=c, i=i: (took.append(unpack(c.recv()) == page(1_500_000, i))))
          for i, c in enumerate(crowd)]
    start = time.monotonic()
    [t.start() for t in ts]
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
    end = time.monotonic() - start
    times.sort()
    print(f"4 responses {end:.2f} s, other requests: median {1000 * times[len(times) // 2]:.2f} ms, "
          f"99% {1000 * times[len(times) * 99 // 100]:.2f} ms, worst {1000 * times[-1]:.1f} ms of {len(times)}")
    assert took == [True] * 4 and len(times) > 50 and times[len(times) * 99 // 100] < 0.02


@pytest.mark.parametrize("conf", ["zstd on; brotli off;", "zstd off; brotli_comp_level 1;"])
def test_many_small_parts(site, conf):
    """sub_filter cuts a page into tens of thousands of buffers. Each of them must be looked at once only."""
    s = site(server=f"""output_buffers 2 256k; sub_filter a bb; sub_filter_once off;
        location /parts/ {{ alias __ROOT__/www/files/; {conf} }}
        location /as-it-is/ {{ alias __ROOT__/www/files/; zstd off; brotli off; gzip off; }}""")
    s.file("i.html", b"axxxxxxx" * 50_000)
    took = {}
    for uri in "/as-it-is/i.html", "/parts/i.html":
        start = time.monotonic()
        r = s.get(uri)
        took[uri] = time.monotonic() - start
    assert unpack(r) == b"bbxxxxxxx" * 50_000
    assert took["/parts/i.html"] < 4 * took["/as-it-is/i.html"] + 0.2, took


@pytest.mark.parametrize("size,level", [(5000, 1), (400_000, 9)])
def test_length_is_known_with_the_end(site, size, level):
    """Nobody says how long it will be, but all of it comes at once: the encoder is not made for more than that"""
    s = site(conf=f"zstd_comp_level {level}; output_buffers 1 1m; sub_filter nothing something;")
    s.file("i.html", page(size))
    r = s.get("/files/i.html", accept="zstd")
    assert "Content-Length" not in r.headers and unpack(r) == page(size)
    assert zstandard.get_frame_parameters(r.body).window_size < 2 * size


def test_without_threads(site):
    s = site(conf="zstd_comp_level 19; brotli_comp_level 11;", http="compress_threads 0;")
    s.page("/i", page(200_000), how="chunked")
    for accept in "zstd", "br":
        assert unpack(s.get("/i", accept)) == page(200_000)
    assert not s.said("to a thread")


def test_too_much_at_once(site):
    """then new responses are compressed less, and nobody waits for long"""
    s = site(conf="brotli_comp_level 11;", http="compress_threads 1;", workers=1)
    for i in range(30):
        s.page(f"/{i}", page(300_000, i), how=("length", "chunked")[i % 2])
    crowd = [s.ask(f"/{i}", "br") for i in range(30)]
    sizes = []
    for i, c in enumerate(crowd):
        r = c.recv()
        assert unpack(r) == page(300_000, i)
        sizes.append(len(r.body))
    assert s.said("threads are busy") and s.said("to a thread")
    assert max(sizes) > min(sizes) * 1.05


def test_the_first_piece_counts(site):
    """for those that come right after it, before a thread has done anything"""
    s = site(conf="brotli_comp_level 11; output_buffers 1 1m;", http="compress_threads 1;", workers=1)
    body = page(1_000_000)
    s.file("i.html", body)
    both = [Client(s.port) for _ in range(2)]
    for c in both:
        assert s.get("/quick", client=c).body == b"quick"
    # nginx gets both requests at once
    worker, = s.s.workers()
    os.kill(worker, signal.SIGSTOP)
    for c in both:
        s.ask("/files/i.html", "br", client=c)
    os.kill(worker, signal.SIGCONT)
    assert [unpack(c.recv()) == body for c in both] == [True, True]
    assert s.said("to a thread") and s.said("threads are busy") == 1


def test_client_leaves(site):
    """while a thread has its response, or that waits for one"""
    s = site(conf="brotli_comp_level 11;", http="compress_threads 1;", workers=1)
    s.page("/i", page(400_000), how="chunked")
    s.file("i.html", page(400_000))
    before = s.s.workers()
    rnd = random.Random(2)
    for i in range(60):
        c = s.ask(("/i", "/files/i.html")[i % 2], "br")
        time.sleep(rnd.random() * 0.03)
        c.close()
        assert s.get("/quick").body == b"quick"
    wait_for(lambda: unpack(s.get("/i", "br")) == page(400_000))
    assert s.s.workers() == before and s.said("to a thread") > 10


@pytest.mark.parametrize("version", [2, 3])
def test_streams_and_resets(site, certificate, version):
    s = site(conf="zstd_comp_level 19; brotli_comp_level 11;", workers=1,
             server=f"listen 127.0.0.1:__PORT__ quic; {certificate} keepalive_timeout 2s;" if version == 3 else "")
    for i in range(20):
        s.page(f"/{i}", page(100_000 + i, i), how=("length", "chunked")[i % 2])
    for encoding in "zstd", "br":
        for i, data in enumerate(lab.streams(s.s, f"Accept-Encoding: {encoding}", version)):
            u = Unpack(encoding)
            assert u.feed(data) == page(100_000 + i, i) and u.ended()


def test_reload_quit_and_crash(site):
    s = site(conf="brotli_comp_level 11;", workers=2)
    s.page("/slow", page(1_000_000))
    waiting = s.ask("/slow", "br")
    time.sleep(0.2)
    s.s.reload_now()
    assert unpack(waiting.recv()) == page(1_000_000)
    # the workers from before leave once they have answered
    wait_for(lambda: len(s.s.workers()) == 2)
    s.s.killed = 2
    for pid in s.s.workers():
        os.kill(pid, signal.SIGKILL)
    wait_for(lambda: len(s.s.workers()) == 2)
    wait_for(lambda: s.s.answers())
    s.page("/i", page(100_000))
    assert unpack(s.get("/i", "br")) == page(100_000)
    # and a fast end does not wait for it
    last = s.ask("/slow", "br")
    time.sleep(0.2)
    start = time.monotonic()
    s.s.proc.send_signal(signal.SIGTERM)
    s.s.proc.wait(10)
    assert time.monotonic() - start < 3
    last.close()


def test_panics(site):
    """before the header is out, they cost nothing. After it, only that response"""
    s = site(conf="zstd_comp_level 19;", modules=[*lab.COREX, lab.HOOKS])
    s.page("/i", page(300_000))
    before = s.s.workers()
    r = s.get("/i?recode-panic=compress-header")
    assert r.headers["Content-Encoding"] == "gzip" and unpack(r) == page(300_000)
    assert unpack(s.get("/i?recode-panic=compress-body")) == page(300_000)
    c = s.ask("/i?recode-panic=compress-thread")
    got = b""
    while part := c.sock.recv(1 << 20):
        got += part
    assert not got.endswith(b"0\r\n\r\n")
    assert s.s.workers() == before
    assert any("recode: compress: panicked" in e and "compress-thread" in e for e in s.s.errors("alert"))
    assert unpack(s.get("/i")) == page(300_000)


@pytest.mark.parametrize("conf", ["zstd_comp_level 13; brotli_comp_level 9;",
                                  "zstd_comp_level 19; brotli_comp_level 9; brotli_window 64k; brotli_buffers 64 1k;",
                                  "zstd_comp_level 13; zstd_buffers 9 4k; brotli_comp_level 7; output_buffers 9 32k;"])
def test_crowd_and_aborts(site, conf):
    """Among others: sending fails while a thread has the next piece. nginx goes on
    without the client for its cache, and frees all of it at some time"""
    s = site(conf=f"{conf} zstd_static on;", http="compress_threads 2;")
    pages = [page(800 * 3**i, i) for i in range(8)]
    for i, body in enumerate(pages):
        for at in "/", "/unbuffered/", "/cached/":
            s.page(f"{at}{i}", body, how=("length", "chunked", "close")[i % 3])
        s.file(str(i), body)
    s.s.reload()
    wrong, count, end = [], [0], time.monotonic() + 6

    def go(k):
        rnd = random.Random(k)
        while time.monotonic() < end:
            i = rnd.randrange(len(pages))
            uri = rnd.choice(("/", "/unbuffered/", "/cached/", "/files/")) + str(i)
            c = s.ask(uri, rnd.choice(("zstd", "br", "gzip", None)), client=Client(s.port, rcvbuf=rnd.choice((None, 4096))))
            if rnd.random() < 0.3:
                time.sleep(rnd.random() * 0.05)
                c.close()
                continue
            try:
                if unpack(c.recv()) != pages[i]:
                    wrong.append(f"{uri}: damaged")
                count[0] += 1
            except Exception as e:
                wrong.append(f"{uri}: {e!r}")
            c.close()
    ts = [threading.Thread(target=go, args=(k,)) for k in range(16)]
    before = s.s.workers()
    [t.start() for t in ts]
    [t.join() for t in ts]
    assert not wrong, wrong[:5]
    assert count[0] > 100 and s.s.workers() == before and s.said("to a thread")


def test_nothing_leaks(site):
    # one thread: each keeps the memory of its largest encoder, and a second one can start at any time
    s = site(workers=1, conf="zstd_comp_level 13; brotli_comp_level 9;", http="compress_threads 1;")
    s.page("/i", page(500_000), how="chunked")
    s.page("/small", page(5000))
    # these end while the module still has an encoder
    s.page("/cut", page(200_000), how="cut")
    pid, = s.s.workers()

    def held():
        return int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{pid}/status").read())[1]) >> 10

    def round_():
        for i in range(60):
            for accept in "zstd", "br", "gzip":
                s.get("/i", accept)
                s.get("/small", accept)
                s.ask("/i", accept).close()
                if i % 6 == 0:
                    with pytest.raises(IncompleteRead):
                        s.get("/cut", accept)
    round_()
    before = held()
    round_()
    round_()
    print(f"{before} MB, then {held()} MB")
    assert held() - before < 15


@pytest.mark.parametrize("encoding,conf", [("br", "brotli_comp_level 6;"), ("br", "brotli_comp_level 9;"),
                                           ("zstd", "zstd_comp_level 19;")])
def test_memory_is_limited(site, encoding, conf):
    """One HTTP/2 connection with many requests, whose client takes nothing"""
    s = site(conf=conf, http="compress_memory 64m;", workers=1)
    s.file("i.html", page(2_000_000))
    pid, = s.s.workers()

    def held():
        return int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{pid}/status").read())[1]) >> 10

    def frame(kind, flags, stream, data=b""):
        return struct.pack(">I", len(data))[1:] + bytes([kind, flags]) + struct.pack(">I", stream) + data

    def line(name, value):
        return b"\x00" + bytes([len(name)]) + name + bytes([len(value)]) + value
    ask = b"\x82\x86" + b"".join(line(*h) for h in (
        (b":path", b"/files/i.html"), (b":authority", b"a"), (b"accept-encoding", encoding.encode())))
    before, c = held(), Client(s.port)
    c.sock.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + frame(4, 0, 0, struct.pack(">HI", 4, 0))
                   + b"".join(frame(1, 5, 1 + 2 * i, ask) for i in range(100)))
    time.sleep(2)
    assert held() - before < 200
    # others get theirs all the same, and with full strength once those have left
    small = s.get("/files/i.html", accept=encoding)
    assert unpack(small) == page(2_000_000)
    c.close()
    wait_for(lambda: len(s.get("/files/i.html", accept=encoding).body) < 0.95 * len(small.body), what="memory")
