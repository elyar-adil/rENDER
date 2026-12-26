"""Actual baseline-only neutral conic/effects browser profile; no live sites or user data."""
import argparse
import hashlib
import http.server
import json
import math
import os
import re
from pathlib import Path
import statistics
import struct
import subprocess
import tempfile
import threading
import time
import zlib

WIDTH, HEIGHT = 1180, 780
SAMPLES = 3


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def png_chunk(tag, data):
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xffffffff)


def tiny_png():
    side = 16
    rows = b"".join(bytes([0]) + b"".join(bytes((x*15, y*15, 99, (x+y)*8)) for x in range(side)) for y in range(side))
    return (b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", struct.pack(">IIBBBBB", side, side, 8, 6, 0, 0, 0))
            + png_chunk(b"IDAT", zlib.compress(rows)) + png_chunk(b"IEND", b""))


def decode_rgba(data):
    require(data[:8] == b"\x89PNG\r\n\x1a\n", "PNG signature")
    offset, compressed = 8, bytearray()
    width = height = None
    while offset + 12 <= len(data):
        size = struct.unpack_from(">I", data, offset)[0]
        tag = data[offset+4:offset+8]
        payload = data[offset+8:offset+8+size]
        crc = struct.unpack_from(">I", data, offset+8+size)[0]
        require(zlib.crc32(tag + payload) & 0xffffffff == crc, "PNG CRC")
        offset += size + 12
        if tag == b"IHDR":
            width, height, depth, kind, compression, filtering, interlace = struct.unpack(">IIBBBBB", payload)
            require((depth, kind, compression, filtering, interlace) == (8, 6, 0, 0, 0), "expected noninterlaced RGBA8")
        elif tag == b"IDAT":
            compressed.extend(payload)
        elif tag == b"IEND":
            break
    require(width is not None and height is not None, "PNG dimensions")
    stride = width * 4
    rows = zlib.decompress(compressed)
    require(len(rows) == height * (stride + 1), "PNG scanline length")
    output = bytearray()
    prior = bytearray(stride)
    for y in range(height):
        start = y * (stride + 1)
        mode = rows[start]
        row = bytearray(rows[start+1:start+1+stride])
        require(mode <= 4, "PNG filter")
        if mode:
            for x in range(stride):
                left = row[x-4] if x >= 4 else 0
                above = prior[x]
                diagonal = prior[x-4] if x >= 4 else 0
                if mode == 1:
                    pred = left
                elif mode == 2:
                    pred = above
                elif mode == 3:
                    pred = (left + above) // 2
                else:
                    estimate = left + above - diagonal
                    distances = abs(estimate-left), abs(estimate-above), abs(estimate-diagonal)
                    pred = (left, above, diagonal)[distances.index(min(distances))]
                row[x] = (row[x] + pred) & 255
        output.extend(row)
        prior = row
    return width, height, hashlib.sha256(output).hexdigest()


def selftest_png_decoder():
    # Independently encode five rows, one per PNG filter mode; the expected
    # byte stream is known before filtering. Also exercise the image fixture.
    width, height = 5, 5
    raw = [bytes((y*37 + x*19) % 256 for x in range(width*4)) for y in range(height)]
    filtered = bytearray()
    prior = bytes(width*4)
    for mode, row in enumerate(raw):
        filtered.append(mode)
        for x, value in enumerate(row):
            left = row[x-4] if x >= 4 else 0
            above = prior[x]
            diagonal = prior[x-4] if x >= 4 else 0
            if mode == 0:
                pred = 0
            elif mode == 1:
                pred = left
            elif mode == 2:
                pred = above
            elif mode == 3:
                pred = (left + above)//2
            else:
                estimate = left + above - diagonal
                distances = abs(estimate-left), abs(estimate-above), abs(estimate-diagonal)
                pred = (left, above, diagonal)[distances.index(min(distances))]
            filtered.append((value-pred) & 255)
        prior = row
    data = (b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
            + png_chunk(b"IDAT", zlib.compress(filtered)) + png_chunk(b"IEND", b""))
    require(decode_rgba(data) == (width, height, hashlib.sha256(b"".join(raw)).hexdigest()), "PNG decoder five-filter selftest")
    require(decode_rgba(tiny_png())[:2] == (16, 16), "fixture PNG control")


def run(args, deadline, rss_path, diagnostic=False):
    remaining = deadline - time.monotonic()
    require(remaining > 0, "probe exceeded global time budget")
    env = os.environ.copy()
    for key in ("RENDER_STAGE_TIMING", "RENDER_RASTER_PROFILE", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
        env.pop(key, None)
    env["NO_PROXY"] = "127.0.0.1,localhost"
    if diagnostic:
        env["RENDER_STAGE_TIMING"] = "1"
        env["RENDER_RASTER_PROFILE"] = "1"
    start = time.perf_counter_ns()
    result = subprocess.run(["/usr/bin/time", "-f", "%M", "-o", str(rss_path), *[str(arg) for arg in args]],
                            env=env, capture_output=True, text=True, check=False, timeout=min(90, remaining))
    elapsed = time.perf_counter_ns() - start
    if result.returncode:
        print(result.stderr, flush=True)
    require(result.returncode == 0, f"binary failed: {result.returncode}")
    peak_rss_kib = int(rss_path.read_text().strip())
    require(peak_rss_kib > 0, "invalid measured RSS")
    return result, elapsed, peak_rss_kib


def headless(binary, url, path, dpr, deadline, diagnostic=False):
    result, process_ns, peak_rss_kib = run([binary, "--url", url, "--out", path, "--width", WIDTH, "--height", HEIGHT, "--dpr", dpr, "--wait-ms", 15000, "--print-health"], deadline, path.with_suffix(".rss"), diagnostic)
    health = json.loads(result.stdout)
    require(not health["timed_out"] and health["ready_state"] == "complete", "real page did not settle")
    require(health["surface"] == {"width": WIDTH*dpr, "height": HEIGHT*dpr}, "actual surface size")
    elapsed_ms = health.pop("elapsed_ms")
    if diagnostic:
        print(result.stderr, end="", flush=True)
    return health, elapsed_ms, process_ns, peak_rss_kib, path.read_bytes(), result.stderr


def distribution(samples):
    values = sorted(samples)
    return {"median": statistics.median(values), "p95": values[math.ceil(.95 * len(values))-1], "samples": len(values)}



from conic_fixtures import fixture_pages as conic_pages
from effects_fixtures import fixture_pages as effects_pages


def profile_pages(headless_bin, perf_bin, server, work, pages, deadline):
    activation_failures = []
    for name, body in pages.items():
        for dpr in (1, 2):
            url = f"http://127.0.0.1:{server.server_port}/{name}.html"
            reference = None
            ready_times, process_times, rss_times = [], [], []
            for sample in range(SAMPLES):
                health, ready, process, rss, png, _ = headless(
                    headless_bin, url, work / f"{name}-{dpr}-{sample}.png", dpr, deadline)
                digest = hashlib.sha256(png).hexdigest()
                if reference is None:
                    reference = health, digest, decode_rgba(png)
                require(health == reference[0], f"cold health/geometry changed: {name} DPR{dpr}")
                if digest != reference[1]:
                    require(decode_rgba(png) == reference[2], f"cold decoded pixels changed: {name}")
                ready_times.append(ready)
                process_times.append(process)
                rss_times.append(rss)
                print(f"PROFILE_COLD_SAMPLE fixture={name} dpr={dpr} sample={sample} ready_ms={ready} process_ns={process} peak_rss_kib={rss}", flush=True)
            print(f"PROFILE_DIAGNOSTIC fixture={name} dpr={dpr}", flush=True)
            health, _, _, rss, png, stderr = headless(
                headless_bin, url, work / f"{name}-{dpr}-profile.png", dpr, deadline, True)
            require(health == reference[0], "profile health/geometry changed")
            if hashlib.sha256(png).hexdigest() != reference[1]:
                require(decode_rgba(png) == reference[2], "profile decoded pixels changed")
            if name.startswith("conic_"):
                seen = any(line.startswith("render-raster conic-gradient ") for line in stderr.splitlines())
                expected = name != "conic_no_gradient_control"
                if seen != expected:
                    activation_failures.append(f"{name}/DPR{dpr}")
                print(f"PROFILE_ACTIVATION fixture={name} dpr={dpr} conic_seen={seen} expected={expected}")
            else:
                pop_lines = [line for line in stderr.splitlines() if line.startswith("render-raster pop layers=")]
                scans = [int(match.group(1)) for line in pop_lines
                         if (match := re.search(r"full_scans=(\d+)", line))]
                active = bool(pop_lines) and len(scans) == len(pop_lines)
                if name == "effects_opacity_control":
                    active = active and all(n == 0 for n in scans)
                elif name in {"effects_mask_sparse", "effects_mask_dense", "effects_blur_sparse",
                              "effects_blur_dense", "effects_shadow_sparse", "effects_color_sparse"}:
                    active = active and any(n > 0 for n in scans)
                if not active:
                    activation_failures.append(f"{name}/DPR{dpr}")
                print(f"PROFILE_ACTIVATION fixture={name} dpr={dpr} effect_seen={active} full_scans={scans}")
            print(f"PROFILE_PAGE_EXACT fixture={name} dpr={dpr} pixels={reference[2][0]*reference[2][1]} rgba_sha256={reference[2][2]} geometry={len(reference[0]['geometry'])} diagnostic_rss_kib={rss}", flush=True)
            print(f"PROFILE_COLD_DISTRIBUTION fixture={name} dpr={dpr} ready_ms={distribution(ready_times)} process_ns={distribution(process_times)} peak_rss_kib={distribution(rss_times)}", flush=True)
        html = work / f"{name}.html"
        html.write_bytes(body)
        report, elapsed, rss = run(
            [perf_bin, "--fixture", html, "--iterations", 3, "--warmup", 1,
             "--scroll-steps", 4, "--width", WIDTH, "--height", HEIGHT],
            deadline, work / f"{name}-perf.rss")
        output = json.loads(report.stdout)
        require(output["iterations"] == 3 and output["warmup_iterations"] == 1
                and output["scroll_steps"] == 4 and len(output["results"]) == 1, "warm perf contract")
        print(f"PROFILE_WARM_RETAINED fixture={name} process_ns={elapsed} peak_rss_kib={rss} {json.dumps(output, separators=(',', ':'))}", flush=True)
    require(not activation_failures, f"missing expected primitive/effect activation: {activation_failures}")


def main():
    parser = argparse.ArgumentParser()
    for name in ("headless", "perf", "work-dir"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    for path in (args.headless, args.perf, args.work_dir):
        require(path.is_absolute() and path.exists(), f"invalid absolute input {path}")
    selftest_png_decoder()
    pages = conic_pages()
    effects = {name.removesuffix(".html"): body for name, body in effects_pages().items()}
    require(not (pages.keys() & effects.keys()) and all(name.startswith("effects_") for name in effects), "fixture namespace")
    pages.update(effects)
    require(all(isinstance(body, bytes) for body in pages.values()), "fixture bytes")
    payloads = {f"/{name}.html": body for name, body in pages.items()}

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = payloads.get(self.path)
            if body is None:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="neutral-raster-profile-", dir=args.work_dir) as scratch:
            profile_pages(args.headless, args.perf, server, Path(scratch), pages, time.monotonic() + 1080)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print(f"PROFILE_ONLY_PASS {len(pages)} neutral fixtures; {len(pages)*2*SAMPLES} isolated cold samples; {len(pages)*2} diagnostics; {len(pages)} warm retained reports; no comparative speed claim", flush=True)


if __name__ == "__main__":
    main()
