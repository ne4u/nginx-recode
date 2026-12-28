"""The module in coreX's Angie: it loads, sits where it should, changes nothing
yet, and survives a panic."""
import json
import os
import re
import shlex
import subprocess
import threading

import pytest

import lab

LOAD_ORDERS = {
    "last": [*lab.COREX, lab.RELEASE],
    "first": [lab.RELEASE, *lab.COREX],
}


def test_built_for_this_very_angie():
    """The same configure arguments as the binary that is to load it."""
    built = re.search(r'#define NGX_CONFIGURE "(.*)"', open("/out/ngx_auto_config.h").read())[1]
    runs = subprocess.run(["angie", "-V"], capture_output=True, text=True).stderr
    runs = runs.split("configure arguments: ")[1]
    assert shlex.split(built.replace('\\"', '"')) == shlex.split(runs)


@pytest.mark.parametrize("order", ["first", "last"])
def test_place_in_the_filter_chain(angie, order):
    """nginx runs the filters from the last to the first."""
    modules = [lab.HOOKS if m == lab.RELEASE else m for m in LOAD_ORDERS[order]]
    s = angie(modules, "")
    names = re.findall(r"recode module: (\w+)", s.log.read_text())
    chain = [n for n in names if n in {
        "ngx_http_gzip_filter_module", "ngx_http_recode_compress_filter_module",
        "ngx_http_postpone_filter_module", "ngx_http_recode_webp_filter_module",
        "ngx_http_sub_filter_module", "ngx_http_headers_filter_module",
        "ngx_http_xngin_filter_module", "ngx_http_copy_filter_module"}]
    assert chain == [
        "ngx_http_gzip_filter_module",
        "ngx_http_recode_compress_filter_module",
        "ngx_http_postpone_filter_module",
        "ngx_http_recode_webp_filter_module",
        "ngx_http_sub_filter_module",
        "ngx_http_headers_filter_module",
        "ngx_http_xngin_filter_module",
        "ngx_http_copy_filter_module",
    ]


SERVER = """
    location / {{ }}
    location /proxied/ {{ proxy_pass http://127.0.0.1:{port}; proxy_http_version 1.1; }}
    location /unbuffered/ {{ proxy_pass http://127.0.0.1:{port}; proxy_http_version 1.1; proxy_buffering off; }}
    location /cached/ {{ proxy_pass http://127.0.0.1:{port}; proxy_cache c; proxy_cache_valid 1h;
                         add_header X-Cache $upstream_cache_status; }}
    location /text/ {{ alias {www}/; gzip on; gzip_types *; brotli on; brotli_types *; zstd on; zstd_types *; }}
"""
REQUESTS = {
    "empty": ["/empty.txt"],
    "small": ["/small.txt"],
    "large file": ["/large.txt"],
    "head": ["/large.txt", "-I"],
    "range": ["/large.txt", "-r", "1000-70000"],
    "two ranges": ["/large.txt", "-r", "0-9,500-509"],
    "missing": ["/none.txt"],
    "http2": ["/large.txt", "--http2-prior-knowledge"],
    "http/1.0": ["/large.txt", "-0"],
    "proxied, length": ["/proxied/length"],
    "proxied, chunked": ["/proxied/chunked"],
    "unbuffered, chunked": ["/unbuffered/chunked"],
    "gzip": ["/text/large.txt", "-H", "Accept-Encoding: gzip"],
    "brotli": ["/text/large.txt", "-H", "Accept-Encoding: br"],
    "zstd": ["/text/large.txt", "-H", "Accept-Encoding: zstd"],
}


def site(angie, upstream, modules):
    upstream.pages |= {f"/{kind}/{how}": (["Content-Type: image/jpeg"], lab.text(300_000), how == "chunked")
                       for kind in ("proxied", "unbuffered", "cached") for how in ("length", "chunked")}
    s = angie(modules, "", http="", workers=2)
    www = s.root / "www"
    www.mkdir()
    for name, size in ("empty", 0), ("small", 100), ("large", 1_000_000):
        (www / f"{name}.txt").write_bytes(lab.text(size))
        os.utime(www / f"{name}.txt", (10**9, 10**9))
    s.write(modules, SERVER.format(port=upstream.port, www=www),
            http=f"proxy_cache_path {s.root}/cache keys_zone=c:1m;")
    s.reload()
    return s


@pytest.mark.parametrize("order", ["first", "last"])
def test_responses_are_the_same_with_and_without_it(angie, upstream, order):
    with_it = site(angie, upstream, LOAD_ORDERS[order])
    without = site(angie, upstream, lab.COREX)

    for name, request in REQUESTS.items():
        got, want = with_it.get(*request), without.get(*request)
        if name == "two ranges":        # the boundary counts up from a random number
            got, want = [re.sub(rb"\d{20}", b"N", repr(x).encode()) for x in (got, want)]
        assert got == want, name

    for cache in "MISS", "HIT":
        got, want = with_it.get("/cached/length"), without.get("/cached/length")
        assert got == want
        assert f"X-Cache: {cache}" in got[1]
        assert got[2] == lab.text(300_000)

    # nothing above went unseen
    assert "recode webp body" in with_it.log.read_text()
    assert "recode" not in without.log.read_text()
    assert not with_it.errors("crit|alert|emerg")


def test_behind_an_agent_that_holds_responses(angie, upstream, agent):
    """xngin hands on a response it has held, or a body that the agent made
    instead of it. The agent gets what the server sent, before gzip."""
    body = lab.text(60_000)
    upstream.pages |= {f"/{name}": (["Content-Type: text/plain", f"X-Name: {name}"], body, chunked)
                       for name, chunked in (("kept", False), ("kept-chunked", True), ("replaced", False))}
    server = f"""
        gzip on; gzip_min_length 1; gzip_types text/plain;
        location / {{ proxy_pass http://127.0.0.1:{upstream.port}; proxy_http_version 1.1;
                      xngin_enable on; xngin_group g; xngin_timeout 5s; xngin_response on;
                      xngin_res_body_max 1m; }}"""
    seen = {}
    for modules in ([*lab.COREX, lab.RELEASE], lab.COREX):
        a = agent({"default": {"action": "allow"}, "res_default": {"action": "allow"}, "res_rules": [
            # with the body goes its type, and gzip looks at that
            {"match": {"res_header": {"x-name": "replaced"}},
             "verdict": {"action": "allow", "body_stream": 1, "res_hdr_set": {"Content-Type": "text/plain"}},
             "behavior": {"stream_body": "from the agent " * 2000}}]})
        s = angie(modules, server, http=f"xngin_agent_group g {{ server {a.addr}; keepalive 1; }}")
        plain = {n: s.get(f"/{n}") for n in ("kept", "kept-chunked", "replaced")}
        packed = {n: s.get(f"/{n}", "--compressed") for n in plain}

        assert plain["kept"][2] == plain["kept-chunked"][2] == body
        assert plain["replaced"][2] == b"from the agent " * 2000
        for n in plain:
            assert packed[n][2] == plain[n][2]
            assert "Content-Encoding: gzip" in packed[n][1]
        told = a.responses(6)
        assert len(told) == 6 and "content-encoding" not in json.dumps(told).lower(), told
        assert not s.errors("crit|alert|emerg")
        seen[len(modules)] = plain, packed

    with_it, without = seen.values()
    assert with_it == without


@pytest.mark.parametrize("place", ["webp-header", "webp-body", "compress-header", "compress-body"])
def test_a_panic_costs_nobody_anything(angie, upstream, place):
    s = site(angie, upstream, [*lab.COREX, lab.HOOKS])
    before = s.workers()

    for uri in "/large.txt", "/proxied/chunked":
        assert s.get(f"{uri}?recode-panic={place}") == s.get(uri)

    assert s.workers() == before
    alerts = s.errors("alert")
    assert alerts and all(f"recode: {place.replace('-', ' ')}: panicked at src/hooks.rs:" in a for a in alerts), alerts


def test_the_release_build_has_no_test_hooks():
    assert b"recode-panic" in lab.HOOKS.read_bytes()
    assert b"recode-panic" not in lab.RELEASE.read_bytes()


def test_reloads_under_traffic(angie, upstream):
    s = site(angie, upstream, [*lab.COREX, lab.RELEASE])
    want, wrong, done = lab.text(1_000_000), [], threading.Event()
    count = [0]

    def load():
        while not done.is_set():
            try:
                if s.get("/large.txt")[2] != want:
                    wrong.append("another body")
            except AssertionError as e:
                wrong.append(str(e))
            count[0] += 1

    threads = [threading.Thread(target=load) for _ in range(4)]
    for t in threads:
        t.start()
    for _ in range(20):
        s.reload()
    done.set()
    for t in threads:
        t.join()

    assert not wrong, wrong[:3]
    assert count[0] > 20
    assert not s.errors("crit|alert|emerg")
