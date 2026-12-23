#!/usr/bin/env python3
"""Canary block explorer and web wallet server over canary-electrs.

It serves static pages and a JSON API under /api/ that forwards to the
`canary.*` methods of canary-electrs. It talks only to electrs (never to a
node) and holds no credentials.

Explorer (read-only):
    canary_explorer.py [--listen 127.0.0.1:8095] [--electrum 127.0.0.1:50021]

Web wallet (../wallet/static; adds POST /api/wallet/scan, /history and
/broadcast, plus GET /api/wallet/pool for mining stats). Keys never reach the
server: the page derives and signs in the browser and only sends addresses
and signed transactions.
    canary_explorer.py --wallet --static ../wallet/static --listen 127.0.0.1:8096

Python 3.8+ standard library only.
"""
import argparse
import base64
import hashlib
import json
import mimetypes
import os
import queue
import re
import socket
import struct
import threading
import time
import urllib.error
import urllib.request
from collections import OrderedDict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

STATIC = os.path.join(os.path.dirname(os.path.abspath(__file__)), "static")
mimetypes.add_type("application/wasm", ".wasm")
mimetypes.add_type("text/javascript", ".js")
HEX = re.compile(r"^(?:[0-9a-fA-F]{2})+$")
MAX_BODY = 256 * 1024
MAX_TX_HEX = 200_000
WALLET_ADDRESSES = 200
POOLS = ("canary-pplns", "canary-solo")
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

    def _flush(self):
        while True:
            try:
                self.pool.get_nowait()[0].close()
            except queue.Empty:
                return
            except OSError:
                pass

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
                # electrs probably restarted: every pooled connection is dead,
                # so drop them all and retry on a fresh one
                self._flush()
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


def load_labels(path):
    """Optional address labels: {"canary1...": "name"}. Bad entries are skipped."""
    if not path:
        return {}
    try:
        with open(path, encoding="utf-8") as f:
            raw = json.load(f)
    except (OSError, ValueError):
        return {}
    return {
        k.strip().lower(): str(v)[:40]
        for k, v in raw.items()
        if isinstance(k, str) and ADDRESS.match(k.strip().lower())
    }


class Api:
    def __init__(self, electrum, node_explorer=None, labels=None, pool_api=None):
        self.el = electrum
        self.node_explorer = node_explorer
        self.labels = labels or {}
        self.pool_api = pool_api
        self.cache = Cache()

    # -- wallet (POST bodies are JSON; addresses never go in a URL) ----------

    @staticmethod
    def wallet_addresses(body):
        addrs = body.get("addresses")
        if not isinstance(addrs, list) or not addrs or len(addrs) > WALLET_ADDRESSES:
            raise ValueError(f"send 1 to {WALLET_ADDRESSES} addresses")
        out = []
        for a in addrs:
            if not isinstance(a, str) or not ADDRESS.match(a.strip().lower()):
                raise ValueError("not an address")
            out.append(a.strip().lower())
        return out

    def wallet_post(self, path, body):
        if path == "wallet/scan":
            return self.el.call("canary.wallet", self.wallet_addresses(body))
        if path == "wallet/history":
            offset = body.get("offset", 0)
            if not isinstance(offset, int) or not 0 <= offset <= 100000:
                raise ValueError("offset must be a number")
            return self.el.call("canary.wallet_history", self.wallet_addresses(body), offset, 25)
        if path == "wallet/broadcast":
            tx = body.get("hex")
            if not isinstance(tx, str) or len(tx) > MAX_TX_HEX or not HEX.match(tx):
                raise ValueError("send a signed transaction as hex")
            return {"txid": self.el.call("blockchain.transaction.broadcast", tx.lower())}
        raise LookupError("no such API path")

    def pool_stats(self, address):
        """Mining stats for a payout address from the local pool API (Miningcore)."""
        if not self.pool_api:
            return {"available": False}
        def get(path):
            with urllib.request.urlopen(self.pool_api + path, timeout=8) as res:
                return json.loads(res.read(1_000_000))
        def build():
            pools = {p.get("id"): p for p in get("/api/pools").get("pools", [])}
            out = []
            for pid in POOLS:
                info = pools.get(pid)
                if not info:
                    continue
                try:
                    miner = get(f"/api/pools/{pid}/miners/{address}")
                except urllib.error.HTTPError:
                    miner = {}
                workers = ((miner.get("performance") or {}).get("workers") or {})
                stats = info.get("poolStats") or {}
                out.append({
                    "pool": pid,
                    "mode": (info.get("paymentProcessing") or {}).get("payoutScheme"),
                    "fee": info.get("poolFeePercent"),
                    "pool_hashrate": stats.get("poolHashrate"),
                    "pool_miners": stats.get("connectedMiners"),
                    "network_hashrate": (info.get("networkStats") or {}).get("networkHashrate"),
                    "blocks": info.get("totalBlocks"),
                    "hashrate": sum((w or {}).get("hashrate") or 0 for w in workers.values()),
                    "workers": sorted(workers.keys())[:50],
                    "pending_balance": miner.get("pendingBalance"),
                    "total_paid": miner.get("totalPaid"),
                    "today_paid": miner.get("todayPaid"),
                    "last_payment": miner.get("lastPayment"),
                    "pending_shares": miner.get("pendingShares"),
                })
            return {"available": True, "pools": out}
        try:
            return self.cached(f"pool:{address}", 30, build)
        except (OSError, ValueError):
            return {"available": False}

    def node_view(self):
        """The node's own read-only chain view (supply, alarm, honeypots, hashrate)."""
        if not self.node_explorer:
            return None
        def fetch():
            url = f"http://{self.node_explorer[0]}:{self.node_explorer[1]}/api/explorer"
            for attempt in range(5):
                try:
                    with urllib.request.urlopen(url, timeout=10) as res:
                        view = json.loads(res.read(2_000_000))
                    break
                except OSError:
                    # the node's small HTTP server can reset a connection; ask again
                    if attempt == 4:
                        raise
                    time.sleep(0.1 * (attempt + 1))
            keep = ("supply", "ladder", "honeypots", "hashrate", "maturity", "height")
            return {k: view.get(k) for k in keep}
        try:
            return self.cached("nodeview", 15, fetch)
        except (OSError, ValueError):
            return None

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
        if parts == ["overview"]:
            def build():
                data = self.el.call("canary.overview")
                data["node"] = self.node_view()
                return data
            return self.cached("overview", 5, build)
        if parts == ["chart"]:
            kind = q("kind", "days")
            if kind not in ("days", "blocks"):
                raise ValueError("kind is days or blocks")
            count = q("count", "500")
            if not DIGITS.match(count):
                raise ValueError("count must be a number")
            count = max(10, min(2000, int(count)))
            return self.cached(f"chart:{kind}:{count}", 30, lambda: self.el.call("canary.chart", kind, count))
        if parts == ["miners"]:
            window = q("window", "1000")
            if window not in ("100", "1000", "10000", "0"):
                raise ValueError("window is 100, 1000, 10000 or 0 (all)")
            return self.cached(f"miners:{window}", 30, lambda: self.el.call("canary.miners", int(window)))
        if parts == ["richlist"]:
            return self.cached("richlist", 60, lambda: self.el.call("canary.richlist", 100))
        if parts == ["txs"]:
            offset = q("offset", "0")
            if not DIGITS.match(offset) or int(offset) > 100000:
                raise ValueError("offset must be a number up to 100000")
            return self.cached(f"txs:{offset}", 5, lambda: self.el.call("canary.txs", int(offset)))
        if parts == ["labels"]:
            return self.labels
        if parts == ["wallet", "pool"]:
            address = (q("address", "") or "").strip().lower()
            if not ADDRESS.match(address):
                raise ValueError("not an address")
            return self.pool_stats(address)
        if parts == ["mempool"]:
            return self.cached("mempool", 3, lambda: self.el.call("canary.mempool"))
        if parts == ["search"]:
            text = (q("q", "") or "").strip()
            if not text or len(text) > 130:
                raise ValueError("type a height, block hash, transaction id or address")
            return self.el.call("canary.search", text)
        raise LookupError("no such API path")


def fingerprinted_index(static):
    """index.html with ?v=<content hash> on every quoted reference to a file in
    the static folder (scripts, styles, the wasm core), so a CDN cache never
    pairs a new page with an old asset."""
    with open(os.path.join(static, "index.html"), encoding="utf-8") as f:
        html = f.read()
    for name in sorted(os.listdir(static)):
        path = os.path.join(static, name)
        if name == "index.html" or not os.path.isfile(path) or f'"{name}"' not in html:
            continue
        with open(path, "rb") as f:
            tag = hashlib.sha256(f.read()).hexdigest()[:12]
        html = html.replace(f'"{name}"', f'"{name}?v={tag}"')
    return html.encode()


# ---------------------------------------------------------------------------
# Browser mining: a WebSocket <-> stratum bridge.
#
# Browsers cannot open a raw TCP stratum connection, so the wallet page opens
# a WebSocket to /stratum/<pool> and this relays it, one JSON message per
# frame, to the pool's stratum port on localhost (one line per message there).
# Only the three calls a miner makes go through. The pool sees every bridged
# miner as 127.0.0.1, which it never bans, so the bridge does the policing:
# connections per IP, message rate and size, and a 10-minute ban for an IP
# whose shares the pool keeps rejecting (the pool's own rule: 50% of 50).

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
STRATUM_CALLS = {"mining.subscribe", "mining.authorize", "mining.submit"}
WS_MAX_FRAME = 16 * 1024
POOL_MAX_LINE = 256 * 1024


class StratumBridge:
    def __init__(self, pools, per_ip=12, total=500, ban_seconds=600):
        self.pools = pools  # {"pplns": (host, port), "solo": (host, port)}
        self.per_ip, self.total, self.ban_seconds = per_ip, total, ban_seconds
        self.lock = threading.Lock()
        self.open = {}
        self.count = 0
        self.results = {}  # ip -> [results, rejects]
        self.banned = {}  # ip -> until

    def admit(self, ip):
        now = time.monotonic()
        with self.lock:
            if self.banned.get(ip, 0) > now:
                return "too many rejected shares from your network; try again in a few minutes"
            if self.count >= self.total:
                return "the browser pool is full right now; try again later"
            if self.open.get(ip, 0) >= self.per_ip:
                return f"at most {self.per_ip} browser miners per network"
            self.open[ip] = self.open.get(ip, 0) + 1
            self.count += 1
            return None

    def release(self, ip):
        with self.lock:
            self.count -= 1
            left = self.open.get(ip, 1) - 1
            if left > 0:
                self.open[ip] = left
            else:
                self.open.pop(ip, None)

    def record(self, ip, accepted):
        """Count a share result; True when this IP is now banned."""
        with self.lock:
            seen = self.results.setdefault(ip, [0, 0])
            seen[0] += 1
            seen[1] += 0 if accepted else 1
            if seen[0] >= 50:
                bad = seen[1] * 2 >= seen[0]
                self.results[ip] = [0, 0]
                if bad:
                    self.banned[ip] = time.monotonic() + self.ban_seconds
                    return True
            if len(self.banned) > 10000:
                now = time.monotonic()
                self.banned = {k: v for k, v in self.banned.items() if v > now}
            return False


class WebSocket:
    """Just enough RFC 6455 for the bridge: text, ping/pong, close."""

    def __init__(self, sock, rfile):
        self.sock, self.rfile = sock, rfile
        self.send_lock = threading.Lock()

    def _read(self, n):
        data = self.rfile.read(n)
        if data is None or len(data) < n:
            raise ConnectionError("closed")
        return data

    def recv(self):
        """Next text message (str), or None when the browser closed."""
        while True:
            b0, b1 = self._read(2)
            fin, opcode, masked, length = b0 & 0x80, b0 & 0x0F, b1 & 0x80, b1 & 0x7F
            if b0 & 0x70 or not masked:
                raise ValueError("bad frame")
            if length == 126:
                length = struct.unpack("!H", self._read(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._read(8))[0]
            if length > WS_MAX_FRAME:
                raise ValueError("frame too large")
            mask = self._read(4)
            data = bytearray(self._read(length))
            for i in range(length):
                data[i] ^= mask[i & 3]
            if opcode == 8:
                return None
            if opcode == 9:
                self.send(bytes(data), opcode=10)
                continue
            if opcode == 10:
                continue
            if opcode != 1 or not fin:
                raise ValueError("only whole text messages")
            return data.decode("utf-8")

    def send(self, payload, opcode=1):
        if isinstance(payload, str):
            payload = payload.encode("utf-8")
        n = len(payload)
        if n < 126:
            head = struct.pack("!BB", 0x80 | opcode, n)
        elif n < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 126, n)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 127, n)
        with self.send_lock:
            self.sock.sendall(head + payload)

    def close(self, code=1000, reason=""):
        try:
            self.send(struct.pack("!H", code) + reason.encode()[:120], opcode=8)
        except OSError:
            pass


def stratum_message(text):
    """Checks one browser message; returns the JSON line for the pool."""
    msg = json.loads(text)
    if not isinstance(msg, dict) or msg.get("method") not in STRATUM_CALLS:
        raise ValueError("not a mining call")
    if not isinstance(msg.get("id"), int) or not 0 <= msg["id"] < 2**31:
        raise ValueError("bad id")
    params = msg.get("params")
    if not isinstance(params, list) or len(params) > 4 or not all(isinstance(p, str) and len(p) <= 4096 for p in params):
        raise ValueError("bad params")
    return json.dumps({"id": msg["id"], "method": msg["method"], "params": params}) + "\n", msg


def run_bridge(handler, bridge, pool, ip):
    """Serve one upgraded connection until either side goes away."""
    ws = WebSocket(handler.connection, handler.rfile)
    try:
        upstream = socket.create_connection(bridge.pools[pool], timeout=10)
    except OSError:
        ws.close(1011, "the pool is not reachable")
        return
    upstream.settimeout(10)
    handler.connection.settimeout(150)
    submits = set()
    done = threading.Event()

    def pool_to_browser():
        reader = upstream.makefile("rb")
        last_ping = time.monotonic()
        try:
            while not done.is_set():
                if time.monotonic() - last_ping > 25:
                    # the browser answers with a pong, which keeps both the
                    # browser side and Cloudflare's 100 s idle limit happy
                    ws.send(b"", opcode=9)
                    last_ping = time.monotonic()
                try:
                    line = reader.readline(POOL_MAX_LINE)
                except socket.timeout:
                    continue
                if not line:
                    break
                text = line.decode("utf-8", "replace").strip()
                if not text:
                    continue
                try:
                    reply = json.loads(text)
                except ValueError:
                    continue
                if isinstance(reply, dict) and reply.get("id") in submits:
                    submits.discard(reply["id"])
                    if bridge.record(ip, reply.get("result") is True):
                        ws.send(text)
                        ws.close(1008, "too many rejected shares; banned for 10 minutes")
                        break
                ws.send(text)
        except (OSError, ConnectionError):
            pass
        finally:
            done.set()
            try:
                handler.connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    reader_thread = threading.Thread(target=pool_to_browser, daemon=True)
    reader_thread.start()
    bucket = RateLimit(rate=2.0, burst=20)
    try:
        while not done.is_set():
            text = ws.recv()
            if text is None:
                break
            if not bucket.allow("x"):
                ws.close(1008, "too many messages")
                break
            line, msg = stratum_message(text)
            if msg["method"] == "mining.submit":
                if len(submits) > 200:
                    submits.clear()
                submits.add(msg["id"])
            upstream.sendall(line.encode())
    except (ValueError, UnicodeDecodeError):
        ws.close(1003, "not a mining message")
    except (OSError, ConnectionError):
        pass
    finally:
        done.set()
        for s in (upstream,):
            try:
                s.close()
            except OSError:
                pass
        reader_thread.join(timeout=2)


EXPLORER_CSP = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
# The wallet runs its WebAssembly core in workers; nothing else is allowed in.
WALLET_CSP = "default-src 'none'; img-src 'self' data:; style-src 'self'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; connect-src 'self'; manifest-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"


def security_headers(wallet):
    headers = {
        "Content-Security-Policy": WALLET_CSP if wallet else EXPLORER_CSP,
        "X-Content-Type-Options": "nosniff",
        "Referrer-Policy": "no-referrer",
        "X-Frame-Options": "DENY",
    }
    if wallet:
        headers["Permissions-Policy"] = "camera=(), microphone=(), geolocation=(), payment=(), usb=()"
        headers["Cross-Origin-Opener-Policy"] = "same-origin"
        headers["Cross-Origin-Resource-Policy"] = "same-origin"
    return headers


def make_handler(api, limiter, trust_proxy, index_html, static=STATIC, wallet=False, bridge=None):
    headers_out = security_headers(wallet)
    broadcast_limiter = RateLimit(rate=0.5, burst=6)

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
            for k, v in headers_out.items():
                if k == "Content-Security-Policy" and bridge:
                    # the mining WebSocket back to this same host
                    host = self.headers.get("Host") or ""
                    if re.match(r"^[A-Za-z0-9.-]{1,253}(:[0-9]{1,5})?$", host):
                        v = v.replace("connect-src 'self'", f"connect-src 'self' wss://{host} ws://{host}")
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
            if bridge and url.path.startswith("/stratum/"):
                return self.stratum(url.path[len("/stratum/"):])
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
            if name == "index.html":
                return self.send(200, index_html, "text/html; charset=utf-8", "no-cache")
            if "/" in name or name.startswith("."):
                return self.send(404, b"not found", "text/plain")
            path = os.path.join(static, name)
            if not os.path.isfile(path):
                return self.send(404, b"not found", "text/plain")
            with open(path, "rb") as f:
                body = f.read()
            ctype = mimetypes.guess_type(name)[0] or "application/octet-stream"
            self.send(200, body, ctype, "public, max-age=300" if name != "index.html" else "no-cache")

        def stratum(self, pool):
            if pool not in bridge.pools:
                return self.send(404, b"not found", "text/plain")
            key = self.headers.get("Sec-WebSocket-Key") or ""
            if (self.headers.get("Upgrade") or "").lower() != "websocket" or self.headers.get("Sec-WebSocket-Version") != "13" \
                    or not re.match(r"^[A-Za-z0-9+/]{22}==$", key):
                return self.send(400, b"WebSocket only", "text/plain")
            # only the wallet's own pages: no mining from other sites' scripts
            origin = urlparse(self.headers.get("Origin") or "")
            if not origin.netloc or origin.netloc != (self.headers.get("Host") or ""):
                return self.send(403, b"wrong origin", "text/plain")
            ip = self.client_ip()
            refused = bridge.admit(ip)
            if refused:
                return self.send_json(429, {"error": refused})
            try:
                accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
                self.wfile.write(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                                  f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
                self.wfile.flush()
                self.close_connection = True
                run_bridge(self, bridge, pool, ip)
            finally:
                bridge.release(ip)

        def do_POST(self):
            url = urlparse(self.path)
            if not wallet or not url.path.startswith("/api/wallet/"):
                return self.send(405, b"read-only", "text/plain")
            ip = self.client_ip()
            if not limiter.allow(ip):
                return self.send_json(429, {"error": "too many requests, slow down"})
            path = url.path[5:]
            if path == "wallet/broadcast" and not broadcast_limiter.allow(ip):
                return self.send_json(429, {"error": "too many sends in a row; wait a few seconds"})
            # JSON only: a cross-site form cannot send this without a preflight
            if (self.headers.get("Content-Type") or "").split(";")[0].strip() != "application/json":
                return self.send_json(415, {"error": "send JSON"})
            try:
                length = int(self.headers.get("Content-Length") or "0")
            except ValueError:
                length = -1
            if not 0 < length <= MAX_BODY:
                return self.send_json(413, {"error": "request too large"})
            try:
                try:
                    body = json.loads(self.rfile.read(length))
                except ValueError:
                    raise ValueError("the request is not valid JSON") from None
                if not isinstance(body, dict):
                    raise ValueError("send a JSON object")
                return self.send_json(200, api.wallet_post(path, body))
            except LookupError as e:
                return self.send_json(404, {"error": str(e)})
            except (ValueError, ElectrumError) as e:
                return self.send_json(400, {"error": str(e)})
            except Exception:
                return self.send_json(503, {"error": "the wallet backend is not reachable"})

        def do_PUT(self):
            self.send(405, b"not allowed", "text/plain")

        do_DELETE = do_PATCH = do_PUT

    return Handler


def addr(text):
    host, _, port = text.rpartition(":")
    return host or "127.0.0.1", int(port)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--listen", default="127.0.0.1:8095")
    parser.add_argument("--electrum", default="127.0.0.1:50021")
    parser.add_argument("--node-explorer", default=None,
                        help="host:port of a Canary node's read-only --explorer (supply, alarm, bounties)")
    parser.add_argument("--labels", default=None, help="JSON file of address labels")
    parser.add_argument("--trust-proxy", action="store_true",
                        help="use X-Real-IP from a local reverse proxy for rate limits")
    parser.add_argument("--static", default=STATIC, help="folder of pages to serve")
    parser.add_argument("--wallet", action="store_true",
                        help="web wallet mode: wallet CSP and the POST /api/wallet/* endpoints")
    parser.add_argument("--stratum-pplns", default=None,
                        help="host:port of the PPLNS stratum port, to let the wallet page mine (WebSocket /stratum/pplns)")
    parser.add_argument("--stratum-solo", default=None,
                        help="host:port of the SOLO stratum port (WebSocket /stratum/solo)")
    parser.add_argument("--pool-api", default=None,
                        help="base URL of a Miningcore API for wallet mining stats, e.g. http://127.0.0.1:4000")
    args = parser.parse_args()
    node = addr(args.node_explorer) if args.node_explorer else None
    pool_api = args.pool_api.rstrip("/") if args.pool_api else None
    if pool_api and not re.match(r"^https?://[^/]+$", pool_api):
        parser.error("--pool-api is a base URL like http://127.0.0.1:4000")
    static = os.path.abspath(args.static)
    api = Api(Electrum(addr(args.electrum)), node, load_labels(args.labels), pool_api)
    pools = {name: addr(v) for name, v in (("pplns", args.stratum_pplns), ("solo", args.stratum_solo)) if v}
    bridge = StratumBridge(pools) if pools else None
    handler = make_handler(api, RateLimit(), args.trust_proxy, fingerprinted_index(static), static, args.wallet, bridge)
    server = ThreadingHTTPServer(addr(args.listen), handler)
    server.daemon_threads = True
    kind = "wallet" if args.wallet else "explorer"
    print(f"canary {kind} on http://{args.listen}/ using electrs at {args.electrum}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
