#!/usr/bin/env python3
"""Canary block explorer: a small web server over canary-electrs.

It serves the static pages in ./static and a JSON API under /api/ that
forwards to the `canary.*` methods of canary-electrs. It talks only to
electrs (never to a node), holds no credentials, and only reads.

Usage:
    canary_explorer.py [--listen 127.0.0.1:8095] [--electrum 127.0.0.1:50021]

Python 3.8+ standard library only.
"""
import argparse
import json
import mimetypes
import os
import queue
import re
import socket
import threading
import time
from collections import OrderedDict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

STATIC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "static")
HEX64 = re.compile(r"^[0-9a-fA-F]{64}$")
ADDRESS = re.compile(r"^[a-z]{1,16}1[02-9ac-hj-np-z]{6,120}$")
DIGITS = re.compile(r"^[0-9]{1,12}$")


class ElectrumError(Exception):
    pass


class Electrum:
    """Pooled connections to electrs; a broken connection is dropped and retried once."""

    def __init__(self, addr, idle=8):
        self.addr = addr
        self.pool = queue.LifoQueue(maxsize=idle)

    def _take(self):
        try:
            return self.pool.get_nowait()
        except queue.Empty:
            sock = socket.create_connection(self.addr, timeout=60)
            return [sock, sock.makefile("r", encoding="utf-8"), 0]

    def _give(self, conn):
        try:
            self.pool.put_nowait(conn)
        except queue.Full:
            conn[0].close()

    def call(self, method, *params):
        for attempt in range(2):
            conn = self._take()
            try:
                conn[2] += 1
                req = {"jsonrpc": "2.0", "id": conn[2], "method": method, "params": list(params)}
                conn[0].sendall((json.dumps(req) + "\n").encode())
                while True:
                    line = conn[1].readline()
                    if not line:
                        raise ConnectionError("electrs closed the connection")
                    reply = json.loads(line)
                    if reply.get("id") == conn[2]:
                        break
            except (OSError, ConnectionError, ValueError):
                conn[0].close()
                if attempt:
                    raise
                continue
            self._give(conn)
            if reply.get("error"):
                raise ElectrumError(reply["error"].get("message", "error"))
            return reply.get("result")
        raise ConnectionError("unreachable")


class Cache:
    def __init__(self, size=512):
        self.size = size
        self.items = OrderedDict()
        self.lock = threading.Lock()

    def get(self, key):
        with self.lock:
            item = self.items.get(key)
            if item is None:
                return None
            value, expires = item
            if expires and expires < time.monotonic():
                del self.items[key]
                return None
            self.items.move_to_end(key)
            return value

    def put(self, key, value, ttl):
        with self.lock:
            self.items[key] = (value, time.monotonic() + ttl if ttl else None)
            self.items.move_to_end(key)
            while len(self.items) > self.size:
                self.items.popitem(last=False)


class RateLimit:
    """Token bucket per client IP."""

    def __init__(self, rate=8.0, burst=40):
        self.rate, self.burst = rate, burst
        self.buckets = {}
        self.lock = threading.Lock()

    def allow(self, ip):
        now = time.monotonic()
        with self.lock:
            tokens, last = self.buckets.get(ip, (self.burst, now))
            tokens = min(self.burst, tokens + (now - last) * self.rate)
            if tokens < 1:
                self.buckets[ip] = (tokens, now)
                return False
            self.buckets[ip] = (tokens - 1, now)
            if len(self.buckets) > 10000:
                self.buckets = {k: v for k, v in self.buckets.items() if now - v[1] < 60}
            return True


class Api:
    def __init__(self, electrum):
        self.el = electrum
        self.cache = Cache()

    def cached(self, key, ttl, fn):
        value = self.cache.get(key)
        if value is None:
            value = fn()
            self.cache.put(key, value, ttl)
        return value

    def route(self, path, query):
        parts = [unquote(p) for p in path.split("/") if p]
        q = lambda name, default=None: (query.get(name) or [default])[0]
        if parts == ["tip"]:
            return self.cached("tip", 2, lambda: self.el.call("canary.tip"))
        if parts == ["blocks"]:
            start = q("start")
            if start is not None and not DIGITS.match(start):
                raise ValueError("start must be a block height")
            start = int(start) if start is not None else None
            key = f"blocks:{start}"
            return self.cached(key, 3 if start is None else 30, lambda: self.el.call("canary.blocks", start, 15))
        if len(parts) == 2 and parts[0] == "block":
            ref = parts[1]
            if DIGITS.match(ref):
                ref = int(ref)
            elif not HEX64.match(ref):
                raise ValueError("give a block height or hash")
            block = self.cached(f"block:{ref}", 3, lambda: self.el.call("canary.block", ref))
            return block
        if len(parts) == 2 and parts[0] == "tx":
            if not HEX64.match(parts[1]):
                raise ValueError("a transaction id is 64 hex characters")
            return self.cached(f"tx:{parts[1].lower()}", 3, lambda: self.el.call("canary.tx", parts[1].lower()))
        if len(parts) == 2 and parts[0] == "address":
            address = parts[1].strip().lower()
            if not ADDRESS.match(address):
                raise ValueError("not an address")
            offset = q("offset", "0")
            if not DIGITS.match(offset):
                raise ValueError("offset must be a number")
            return self.cached(
                f"addr:{address}:{offset}", 3,
                lambda: self.el.call("canary.address", address, int(offset), 25),
            )
        if parts == ["mempool"]:
            return self.cached("mempool", 3, lambda: self.el.call("canary.mempool"))
        if parts == ["search"]:
            text = (q("q", "") or "").strip()
            if not text or len(text) > 130:
                raise ValueError("type a height, block hash, transaction id or address")
            return self.el.call("canary.search", text)
        raise LookupError("no such API path")


SECURITY_HEADERS = {
    "Content-Security-Policy": "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "X-Frame-Options": "DENY",
}


def make_handler(api, limiter, trust_proxy):
    class Handler(BaseHTTPRequestHandler):
        server_version = "canary-explorer"
        sys_version = ""

        def log_message(self, fmt, *args):  # quiet: nginx logs requests
            pass

        def client_ip(self):
            ip = self.client_address[0]
            if trust_proxy and ip in ("127.0.0.1", "::1"):
                ip = self.headers.get("X-Real-IP", ip)
            return ip

        def send(self, status, body, ctype, cache="no-store"):
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", cache)
            for k, v in SECURITY_HEADERS.items():
                self.send_header(k, v)
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def send_json(self, status, value):
            self.send(status, json.dumps(value).encode(), "application/json")

        def do_HEAD(self):
            self.do_GET()

        def do_GET(self):
            url = urlparse(self.path)
            if url.path.startswith("/api/"):
                if not limiter.allow(self.client_ip()):
                    return self.send_json(429, {"error": "too many requests, slow down"})
                try:
                    return self.send_json(200, api.route(url.path[5:], parse_qs(url.query)))
                except LookupError as e:
                    return self.send_json(404, {"error": str(e)})
                except (ValueError, ElectrumError) as e:
                    return self.send_json(400, {"error": str(e)})
                except Exception:
                    return self.send_json(503, {"error": "the explorer backend is not reachable"})
            name = "index.html" if url.path in ("/", "") else url.path.lstrip("/")
            if "/" in name or name.startswith("."):
                return self.send(404, b"not found", "text/plain")
            path = os.path.join(STATIC, name)
            if not os.path.isfile(path):
                return self.send(404, b"not found", "text/plain")
            with open(path, "rb") as f:
                body = f.read()
            ctype = mimetypes.guess_type(name)[0] or "application/octet-stream"
            self.send(200, body, ctype, "public, max-age=300" if name != "index.html" else "no-cache")

        def do_POST(self):
            self.send(405, b"read-only", "text/plain")

        do_PUT = do_DELETE = do_PATCH = do_POST

    return Handler


def addr(text):
    host, _, port = text.rpartition(":")
    return host or "127.0.0.1", int(port)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--listen", default="127.0.0.1:8095")
    parser.add_argument("--electrum", default="127.0.0.1:50021")
    parser.add_argument("--trust-proxy", action="store_true",
                        help="use X-Real-IP from a local reverse proxy for rate limits")
    args = parser.parse_args()
    api = Api(Electrum(addr(args.electrum)))
    server = ThreadingHTTPServer(addr(args.listen), make_handler(api, RateLimit(), args.trust_proxy))
    server.daemon_threads = True
    print(f"canary explorer on http://{args.listen}/ using electrs at {args.electrum}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
