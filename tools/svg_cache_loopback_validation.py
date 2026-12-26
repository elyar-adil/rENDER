"""Independent generic localhost-only cache test adapter verification.

The HTTP origin and every denial canary are bound to 127.0.0.1. The
explicit proxy opens a socket only to the single prebound origin port;
every other authority is denied, never resolved or forwarded. The local
canaries prove that HTTP redirect, stylesheet URL and direct image loads
attempt the denied CONNECT route and make zero direct contacts.
"""
import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import re
import select
import shutil
import socket
import socketserver
import subprocess
import threading
import time

from PIL import Image
from playwright.sync_api import sync_playwright

import svg_cross_prep_capacity as generic

LOOPBACK = "127.0.0.1"
TEST_NAME = "headless::svg_cache_tests::actual_headless_svg_cache_loopback_fixture"


class OriginHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        hosts = self.headers.get_all("Host", [])
        if hosts != [self.server.authority]:
            self.server.bad_hosts.append(hosts)
            self.send_error(400)
            return
        self.server.requests.append(self.path)
        status, content_type, body, extra = self.server.routes.get(
            self.path, (404, "text/plain", b"generic missing route", {})
        )
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        for name, value in extra.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True


@contextmanager
def http_origin(routes=None):
    server = http.server.ThreadingHTTPServer((LOOPBACK, 0), OriginHandler)
    server.authority = f"{LOOPBACK}:{server.server_port}"
    server.routes = routes or {}
    server.requests = []
    server.bad_hosts = []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


class ClosedConnectHandler(socketserver.StreamRequestHandler):
    def reject(self, authority, reason):
        self.server.denied.append((authority, reason))
        self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        self.wfile.flush()

    def handle(self):
        self.connection.settimeout(8)
        authority = ""
        try:
            raw = self.rfile.readline(8193)
            if len(raw) > 8192 or not raw.endswith(b"\r\n"):
                self.reject("", "invalid_line")
                return
            parts = raw[:-2].decode("ascii").split(" ")
            if len(parts) != 3 or parts[0] != "CONNECT" or parts[2] not in ("HTTP/1.0", "HTTP/1.1"):
                self.reject("", "non_connect")
                return
            authority = parts[1]
            hosts = []
            bytes_read = 0
            for _ in range(64):
                line = self.rfile.readline(8193)
                bytes_read += len(line)
                if len(line) > 8192 or bytes_read > 16384 or not line.endswith(b"\r\n"):
                    self.reject(authority, "invalid_header")
                    return
                if line == b"\r\n":
                    break
                name, sep, value = line[:-2].partition(b":")
                if not sep or not name or name[:1] in (b" ", b"\t"):
                    self.reject(authority, "invalid_header")
                    return
                if name.lower() == b"host":
                    hosts.append(value.strip().decode("ascii"))
                if name.lower() == b"proxy-authorization":
                    self.reject(authority, "credentials")
                    return
            else:
                self.reject(authority, "header_limit")
                return
            if authority != self.server.allowed_authority:
                self.reject(authority, "authority")
                return
            if hosts != [self.server.allowed_authority]:
                self.reject(authority, "host")
                return
            # No DNS, arbitrary port, URL parsing or forward proxy.
            upstream = socket.create_connection(self.server.fixed_origin, timeout=5)
            self.server.allowed.append(authority)
            with upstream:
                upstream.settimeout(8)
                self.wfile.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                self.wfile.flush()
                total = 0
                while True:
                    readable, _, _ = select.select([self.connection, upstream], [], [], 10)
                    if not readable:
                        return
                    for source in readable:
                        payload = source.recv(65536)
                        if not payload:
                            return
                        total += len(payload)
                        if total > 64 * 1024 * 1024:
                            self.server.tunnel_errors.append("byte_limit")
                            return
                        target = upstream if source is self.connection else self.connection
                        target.sendall(payload)
        except (OSError, UnicodeError) as error:
            self.server.tunnel_errors.append(type(error).__name__)


class ClosedConnectServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


@contextmanager
def closed_proxy(origin):
    server = ClosedConnectServer((LOOPBACK, 0), ClosedConnectHandler)
    server.fixed_origin = (LOOPBACK, origin.server_port)
    server.allowed_authority = origin.authority
    server.allowed = []
    server.denied = []
    server.tunnel_errors = []
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


def reset(origin, proxy, canaries=()):
    origin.requests.clear()
    origin.bad_hosts.clear()
    proxy.allowed.clear()
    proxy.denied.clear()
    proxy.tunnel_errors.clear()
    for canary in canaries:
        canary.requests.clear()
        canary.bad_hosts.clear()


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def rgba(path):
    with Image.open(path) as im:
        return hashlib.sha256(im.convert("RGBA").tobytes()).hexdigest()


def stable_health(health):
    counters = {k: v for k, v in health.items() if k not in ("elapsed_ms", "geometry")}
    geometry = [tuple(row.get(k) for k in ("tag", "id", "class", "x", "y", "width", "height"))
                for row in health["geometry"]]
    return {"counters": counters, "geometry": geometry}


def run(binary, output, origin, proxy, budget=None, scale=1, stage=False):
    png = output.with_suffix(".png")
    rss = output.with_suffix(".rss")
    env = dict(os.environ)
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
                "http_proxy", "https_proxy", "all_proxy", "no_proxy",
                "RENDER_STAGE_TIMING", "RENDER_RASTER_PROFILE"):
        env.pop(key, None)
    if stage:
        env["RENDER_STAGE_TIMING"] = "1"
    if budget is not None:
        env.update(RENDER_SVG_CACHE_LOOPBACK_ORIGIN_PORT=str(origin.server_port),
                   RENDER_SVG_CACHE_LOOPBACK_PROXY_PORT=str(proxy.server_address[1]),
                   RENDER_SVG_CACHE_LOOPBACK_WIDTH="320",
                   RENDER_SVG_CACHE_LOOPBACK_HEIGHT="320",
                   RENDER_SVG_CACHE_LOOPBACK_DPR=str(scale),
                   RENDER_SVG_CACHE_LOOPBACK_WAIT_MS="10000",
                   RENDER_SVG_CACHE_LOOPBACK_MIB=str(budget),
                   RENDER_SVG_CACHE_LOOPBACK_OUTPUT=str(png))
        args = [str(binary), "--ignored", "--exact", TEST_NAME, "--nocapture", "--test-threads=1"]
    else:
        args = [str(binary), "--url", f"http://{origin.authority}/",
                "--proxy", f"http://{LOOPBACK}:{proxy.server_address[1]}",
                "--out", str(png), "--width", "320", "--height", "320",
                "--dpr", str(scale), "--wait-ms", "10000", "--print-health"]
    started = time.monotonic_ns()
    proc = subprocess.run(["/usr/bin/time", "-f", "%M", "-o", str(rss), *args],
                          env=env, capture_output=True, text=True, timeout=45)
    elapsed = (time.monotonic_ns() - started) / 1e6
    log = proc.stdout + proc.stderr
    output.with_suffix(".log").write_text(log)
    assert proc.returncode == 0, log[-4000:]
    if budget is not None:
        assert "1 passed; 0 failed" in proc.stdout
        prefix = "svg_cache_loopback_health: "
        health = json.loads(next(line.split(prefix, 1)[1] for line in proc.stdout.splitlines() if prefix in line))
    else:
        health = json.loads(next(line for line in reversed(proc.stdout.splitlines()) if line.startswith("{")))
    assert health["url"] == health["final_url"] == f"http://{origin.authority}/"
    assert health["ready_state"] == "complete" and not health["timed_out"]
    assert all(health[key] == 0 for key in ("scripts_queued", "scripts_executed", "scripts_failed", "scripts_threw", "navigations"))
    assert not origin.bad_hosts and not proxy.tunnel_errors, (origin.bad_hosts, proxy.tunnel_errors)
    assert proxy.allowed and set(proxy.allowed) == {origin.authority}
    return health, proc.stderr, elapsed, int(rss.read_text().strip())


def policy_probe(proxy, authority, host):
    # Only contact the existing loopback proxy, never the denied authority.
    with socket.create_connection((LOOPBACK, proxy.server_address[1]), timeout=2) as client:
        client.sendall(f"CONNECT {authority} HTTP/1.1\r\nHost: {host}\r\n\r\n".encode("ascii"))
        response = client.recv(4096)
        assert response.startswith(b"HTTP/1.1 403 Forbidden"), response


def canary_gate(test_binary, production_binary, out):
    with ExitStack() as stack:
        direct = stack.enter_context(http_origin())
        css = stack.enter_context(http_origin())
        redirect = stack.enter_context(http_origin())
        origin = stack.enter_context(http_origin())
        proxy = stack.enter_context(closed_proxy(origin))
        origin.routes = {
            "/": (200, "text/html; charset=utf-8", f"""<!doctype html><style>body{{margin:0}}</style>
                <link rel="stylesheet" href="/allowed.css">
                <link rel="stylesheet" href="/redirect.css">
                <div id="probe">Generic local route canary</div>
                <img width="16" height="16" src="http://{direct.authority}/direct.png">""".encode(), {}),
            "/allowed.css": (200, "text/css", f"#probe {{width:130px;height:60px;background-image:url(http://{css.authority}/from-css.png);color:blue}}".encode(), {}),
            "/redirect.css": (302, "text/plain", b"", {"Location": f"http://{redirect.authority}/redirected.css"}),
        }
        # A synthetically external authority is a STRING sent only to
        # the loopback proxy, and is never resolved/connected. The Host
        # mismatch probe separately proves the exact allowed authority is
        # insufficient with an invalid Host header.
        policy_probe(proxy, "outside.invalid:443", "outside.invalid:443")
        policy_probe(proxy, origin.authority, "outside.invalid:443")
        assert proxy.denied == [("outside.invalid:443", "authority"), (origin.authority, "host")]
        assert not proxy.allowed and not origin.requests and not proxy.tunnel_errors
        policy = {"denied": list(proxy.denied), "origin_contacts": 0}
        rows = []
        expected_denials = {direct.authority, css.authority, redirect.authority}
        for label, binary, budget in (("production", production_binary, None), ("test-zero", test_binary, 0), ("test-64", test_binary, 64)):
            reset(origin, proxy, (direct, css, redirect))
            health, _, elapsed, rss = run(binary, out / f"canary-{label}", origin, proxy, budget)
            denied = {authority for authority, reason in proxy.denied if reason == "authority"}
            assert expected_denials <= denied, (label, proxy.denied)
            assert all(reason == "authority" for _, reason in proxy.denied), (label, proxy.denied)
            assert not any(c.requests or c.bad_hosts for c in (direct, css, redirect))
            assert {"/", "/allowed.css", "/redirect.css"} <= set(origin.requests)
            assert health["stylesheets_loaded"] >= 1 and health["images_failed"] >= 1
            rows.append({"label": label, "health": stable_health(health),
                         "rgba": rgba(out / f"canary-{label}.png"), "allowed_connects": len(proxy.allowed),
                         "denied_connects": list(proxy.denied), "direct_denial_contacts": 0,
                         "origin_requests": list(origin.requests), "wall_ms": elapsed, "peak_rss_kib": rss})
        assert all(row["health"] == rows[0]["health"] and row["rgba"] == rows[0]["rgba"] for row in rows)
        return {"policy_probes": policy, "arms": rows}


def capacity_gate(test_binary, out):
    image = io.BytesIO()
    Image.new("RGBA", (2, 2), generic.IMAGE_PIXEL).save(image, format="PNG")
    result = {}
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    assert chrome
    with sync_playwright() as pw, http_origin() as origin, closed_proxy(origin) as proxy:
        browser = pw.chromium.launch(executable_path=chrome, headless=True)
        for unique in (False, True):
            original = generic.fixture(unique)
            html, replaced = re.subn(r'src="data:image/png;base64,[^"]+"', 'src="/pixel.png"', original)
            assert replaced == 1
            html = html.replace("img-src data:;", "img-src 'self';")
            origin.routes = {"/": (200, "text/html; charset=utf-8", html.encode(), {}),
                             "/pixel.png": (200, "image/png", image.getvalue(), {})}
            for scale in (1, 2):
                key = f"{'unique' if unique else 'repeated'}-d{scale}"
                rows = []
                for i, budget in enumerate((0, 64, 64, 0)):
                    reset(origin, proxy)
                    stem = out / f"{key}-{i}-b{budget}"
                    health, stderr, elapsed, rss = run(test_binary, stem, origin, proxy, budget, scale, stage=True)
                    assert not proxy.denied
                    assert set(origin.requests) == {"/", "/pixel.png"}
                    assert health["images_loaded"] == 1 and health["images_failed"] == 0
                    assert generic.rects(health) == generic.expected_rects()
                    previous = [tuple(map(int, row)) for row in re.findall(
                        r"^stage inline-svg-previous: hits=(\d+) entries=(\d+) retained_bytes=(\d+) budget_bytes=(\d+)$",
                        stderr, re.M)]
                    commits = [tuple(map(int, row)) for row in re.findall(
                        r"^stage inline-svg-cache-commit: entries=(\d+) retained_bytes=(\d+) budget_bytes=(\d+)$",
                        stderr, re.M)]
                    assert len(previous) == len(commits) == 2, (key, budget, previous, commits)
                    cap = budget * 1024 * 1024
                    assert previous[0] == (0, 0, 0, cap)
                    assert previous[1][1:3] == commits[0][:2]
                    assert sum(row[1] for row in commits) <= cap
                    expected_hits = ((20 if scale == 1 else 13) if unique else (6 if scale == 1 else 5)) if budget else 0
                    assert previous[1][0] == expected_hits, (key, budget, previous)
                    assert all(row[2] == cap and row[1] <= cap // 2 for row in commits)
                    rows.append({"budget": budget, "previous": previous, "commits": commits,
                                 "raw": generic.check_pixels(stem.with_suffix(".png"), scale),
                                 "health": stable_health(health), "wall_ms": elapsed, "peak_rss_kib": rss})
                assert all(row["health"] == rows[0]["health"] and row["raw"] == rows[0]["raw"] for row in rows)
                chrome_raw = generic.chromium_reference(browser, original, out / f"{key}-chromium.png", scale)
                assert all(row["raw"] == chrome_raw for row in rows)
                result[key] = {"rows": rows, "chrome_raw": chrome_raw}
        browser.close()
    return result


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--test-binary", type=Path, required=True)
    p.add_argument("--production-binary", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    a = p.parse_args()
    out = a.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    tb, pb = a.test_binary.resolve(), a.production_binary.resolve()
    assert digest(tb) != digest(pb)
    proof = {"test_sha256": digest(tb), "production_sha256": digest(pb),
             "canary": canary_gate(tb, pb, out),
             "capacity": capacity_gate(tb, out)}
    (out / "summary.json").write_text(json.dumps(proof, indent=2))
    print("Local-only CONNECT canary: production and both test budgets, three denied authority classes, zero direct contacts")
    print("Actual local HTTP 0/64 ABBA: identical final raw/geometry/health/Chrome and bounded cache bytes")


if __name__ == "__main__":
    main()
