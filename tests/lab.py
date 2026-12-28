"""Angie with the module, an upstream, and a client. Runs inside coreX's image."""
import http.client
import itertools
import json
import os
import re
import signal
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

import brotli
import zstandard

MODULES = Path("/usr/lib/angie/modules")
RELEASE = Path("/out/ngx_http_recode_module.so")
HOOKS = Path("/out/ngx_http_recode_module_test.so")
# The other ones coreX loads, in its order: _DYNAMIC_MODULES in backend/app/services/angie.py.
COREX = [MODULES / f"{name}.so" for name in (
    "ngx_http_xngin_module", "ngx_http_geoip2_module", "ngx_http_headers_more_filter_module",
    "ngx_http_dynamic_limit_req_module", "ngx_http_cache_purge_module")]
# The ones it had before this module. Newer images do not have them.
OLD = [path for name in ("brotli_filter", "brotli_static", "zstd_filter", "image_filter")
       if (path := MODULES / f"ngx_http_{name}_module.so").exists()]

# Tests run in several processes, each of which needs its own.
_ports = itertools.count(20000 + 1000 * int(os.environ.get("PYTEST_XDIST_WORKER", "gw0")[2:]))


def text(n):
    """n bytes that name their own offset, so that a lost or moved piece shows"""
    return b"".join(b"%07x\n" % i for i in range(0, n + 8, 8))[:n]


def wait_for(fn, timeout=10, what="condition"):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if r := fn():
            return r
        time.sleep(0.02)
    raise AssertionError(f"timed out waiting for {what}")


def descendants(pid):
    kids = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
    return {int(k) for k in kids}


def command(pid):
    try:
        return Path(f"/proc/{pid}/cmdline").read_bytes()
    except (FileNotFoundError, ProcessLookupError):
        return b""


class Angie:
    def __init__(self, root, modules, server, http="", workers=2):
        self.root, self.port = root, next(_ports)
        self.log = root / "error.log"
        self.killed = 0         # by the test
        self.conf = root / "angie.conf"
        self.write(modules, server, http, workers)
        # who uses memory after it was freed gets to see that
        self.proc = subprocess.Popen(["angie", "-c", self.conf], stderr=subprocess.PIPE, text=True,
                                     env=os.environ | {"MALLOC_PERTURB_": "165"})
        wait_for(self.answers, what=f"Angie to start: {self.errors()}")
        wait_for(lambda: len(self.workers()) == workers, what="the workers")

    def write(self, modules, server, http="", workers=2):
        load = "\n".join(f"load_module {m};" for m in modules)
        for name, value in ("LOG", f"{self.root}/access.log"), ("PORT", self.port), ("ROOT", self.root):
            server, http = (t.replace(f"__{name}__", str(value)) for t in (server, http))
        self.conf.write_text(f"""{load}
daemon off; user root; worker_processes {workers};
error_log {self.log} debug; pid {self.root}/pid;
events {{}}
http {{
    {"" if "access_log" in http else "access_log off;"} default_type text/plain; client_body_temp_path {self.root}/t1;
    proxy_temp_path {self.root}/t2; fastcgi_temp_path {self.root}/t3;
    uwsgi_temp_path {self.root}/t4; scgi_temp_path {self.root}/t5;
    {http}
    server {{ listen 127.0.0.1:{self.port}; http2 on; root {self.root}/www; {server} }}
}}
""")

    def answers(self):
        assert self.proc.poll() is None, self.proc.stderr.read()
        with socket.socket() as s:
            return s.connect_ex(("127.0.0.1", self.port)) == 0

    def get(self, uri, *args):
        """(status line, sorted header lines, body) as curl got them"""
        out = self.root / f"o{next(_ports)}"
        head = Path(f"{out}.h")
        r = subprocess.run(["curl", "-sS", "-m", "20", "-D", head, "-o", out, *args,
                            f"http://127.0.0.1:{self.port}{uri}"], capture_output=True, text=True)
        assert r.returncode == 0, r.stderr
        first, *lines = head.read_text("latin-1").strip().splitlines()
        lines = sorted(ln for ln in lines if not ln.lower().startswith("date:"))
        return first.strip(), lines, out.read_bytes() if out.exists() else b""

    def workers(self):
        """not those that look after a cache"""
        def named():        # a new process gets its name a moment later
            kids = {pid: command(pid) for pid in descendants(self.proc.pid)}
            return [kids] if all(b" process" in name or not name for name in kids.values()) else None
        return {pid for pid, name in wait_for(named)[0].items() if b"worker process" in name}

    def reload_now(self):
        self.proc.send_signal(signal.SIGHUP)

    def reload(self):
        old = self.workers()
        self.reload_now()
        wait_for(lambda: (now := self.workers()) and not now & old, what="new workers")

    def errors(self, levels="warn|error|crit|alert|emerg"):
        if not self.log.exists():
            return []
        return [ln for ln in self.log.read_text(errors="replace").splitlines()
                if re.search(rf" \[({levels})\] ", ln)]

    def stop(self):
        """Ends it, and returns what went wrong meanwhile."""
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGQUIT)
        try:
            code = self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            return ["Angie did not end"]
        wrong = [] if code == 0 else [f"Angie ended with {code}"]
        log = self.log.read_text(errors="replace")
        died = [ln for ln in log.splitlines() if re.search(r"exited on signal|exited with (?!code 0)", ln)]
        return wrong + (died if len(died) != self.killed else [])


class Client:
    """One connection, for requests that curl cannot do."""

    def __init__(self, port, rcvbuf=None, timeout=30):
        self.sock = socket.socket()
        if rcvbuf:
            self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
        self.sock.settimeout(timeout)
        self.sock.connect(("127.0.0.1", port))

    def send(self, uri, method="GET", **headers):
        lines = [f"{method} {uri} HTTP/1.1", "Host: x", *(f"{k.replace('_', '-')}: {v}" for k, v in headers.items())]
        self.sock.sendall("\r\n".join([*lines, "", ""]).encode())
        self.method = method
        return self

    def head(self):
        """status and headers; the body can be read from it"""
        self.response = http.client.HTTPResponse(self.sock, method=self.method)
        self.response.begin()
        return self.response

    def recv(self):
        r = self.head()
        r.body = r.read()
        return r

    def close(self):
        self.sock.close()


class Upstream:
    """Answers with what `pages` has for a path: (headers, body, how). <how> is
    "length", "chunked", "close", or for what goes wrong: "short", "cut" (in the
    chunks) or "stall". A <body> that is a function gets the socket, for chunks of
    its own."""

    def __init__(self):
        self.pages, self.hits = {}, 0
        self.sock = socket.create_server(("127.0.0.1", 0), backlog=512)
        self.port = self.sock.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                c, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.serve, args=(c,), daemon=True).start()

    def serve(self, c):
        with c, c.makefile("rb") as f:
            line = f.readline().split()
            while f.readline() not in (b"\r\n", b""):
                pass
            if len(line) < 2:
                return
            headers, body, how = self.pages[line[1].decode().split("?")[0]]
            how = {True: "chunked", False: "length"}.get(how, how)
            self.hits += 1
            status = next((h[8:] for h in headers if h.startswith("Status: ")), "200 OK")
            headers = [h for h in headers if not h.startswith("Status: ")]
            if callable(body):
                how = "chunked"
            length = {"chunked": ["Transfer-Encoding: chunked"], "cut": ["Transfer-Encoding: chunked"], "close": []}.get(
                how) or [f"Content-Length: {len(body)}"][how == "close":]
            c.sendall("\r\n".join([f"HTTP/1.1 {status}", "Connection: close", *length, *headers]).encode() + b"\r\n\r\n")
            if line[0] == b"HEAD":
                return
            if callable(body):
                return body(c)
            if how in ("short", "stall", "cut"):
                body = body[:len(body) // 2]
            try:
                if how not in ("chunked", "cut"):
                    c.sendall(body)
                    if how == "stall":
                        time.sleep(4)
                    return
                for i in range(0, len(body), 5000):
                    c.sendall(b"%x\r\n" % len(body[i:i + 5000]) + body[i:i + 5000] + b"\r\n")
                if how == "chunked":
                    c.sendall(b"0\r\n\r\n")
            except OSError:
                pass        # the client has left

    def close(self):
        self.sock.close()


class Agent:
    """The scriptable agent of nginx-xngin's own tests, for the module xngin."""

    def __init__(self, root, rules):
        self.addr, self.stats = f"unix:{root}/agent.sock", root / "stats.json"
        (root / "rules.json").write_text(json.dumps(rules))
        self.proc = subprocess.Popen([sys.executable, "/xngin/stub_agent.py", "--listen", self.addr,
                                      "--rules", root / "rules.json", "--stats", self.stats])
        wait_for((root / "agent.sock").exists, what="the agent")

    def responses(self, n):
        """What it was told of the first n responses."""
        def told():
            seen = json.loads(self.stats.read_text())["res_streams"] if self.stats.exists() else []
            return seen if len(seen) >= n else None
        return wait_for(told, what=f"{n} responses at the agent")

    def stop(self):
        self.proc.terminate()
        self.proc.wait(10)


def streams(angie, header, version, n=20):
    """/0 to /<n - 1> as streams of one HTTP/2 or HTTP/3 connection: first with a
    client that is killed on the way, then all of them"""
    files = [angie.root / f"stream{i}" for i in range(n)]

    def curl(query):
        urls = [f"http{'s' if version == 3 else ''}://127.0.0.1:{angie.port}/{i}?{query}" for i in range(n)]
        return ["curl", "-sSk", "--http3-only" if version == 3 else "--http2-prior-knowledge", "-Z", "-m", "6",
                "-H", header, *(x for f in files for x in ("-o", str(f))), *urls]
    for wait in (0.01, 0.05, 0.1, 0.2):         # all streams of the connection end at once
        c = subprocess.Popen(curl("killed"))
        time.sleep(wait)
        c.kill()
        c.wait()
    for i in itertools.count():
        query = re.sub(r"\W", "", header) + str(i)
        r = subprocess.run(curl(query), capture_output=True, text=True)
        if r.returncode == 0:
            return [f.read_bytes() for f in files]
        # In one of ten of its HTTP/3 connections, curl does not send or read some
        # streams to the end, without our modules, too. Then no request is left at nginx.
        log = angie.log.read_text(errors="replace")
        came, done = (set(re.findall(rf'{what}"/(\d+)\?{query}"', log)) for what in ("", "http finalize request: 0, "))
        assert version == 3 and r.returncode == 28 and came == done and i < 5, (came - done, r.stderr)


class Unpack:
    """What a browser does with a body that comes in pieces."""

    def __init__(self, encoding):
        if encoding == "zstd":
            self.d = zstandard.ZstdDecompressor(max_window_size=8 << 20).decompressobj()
            self.feed, self.ended = self.d.decompress, lambda: self.d.eof and not self.d.unused_data
        elif encoding == "br":
            self.d = brotli.Decompressor()
            self.feed, self.ended = self.all_of_it, self.d.is_finished
        else:
            assert encoding is None, encoding
            self.feed, self.ended = lambda b: b, lambda: True


    def all_of_it(self, data):
        """it may keep some until it is asked again"""
        out = more = self.d.process(data)
        while more and not self.d.is_finished():
            more = self.d.process(b"")
            out += more
        return out
