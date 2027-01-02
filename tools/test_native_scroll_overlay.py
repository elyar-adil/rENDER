#!/usr/bin/env python3
"""Actual X11/softbuffer/GPU accepted-scroll overlay pixel gate.

Run under a 2560x2048x24 Xvfb screen with python3-pil + python3-xlib.
The reference is the same native page at the same scroll position after a
real resize out and back (full style/layout/frame composition). The test
does not use headless raster output, an approximate scroll screenshot, or
the app's internal CPU scratch as its observed native pixels.
"""
import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
from threading import Lock, Thread
import time

from PIL import Image
from Xlib import X, display as xdisplay
from Xlib.ext import xtest
from Xlib.error import XError

HEADER = (29, 131, 226)
THUMB = (193, 196, 201)


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def capture(window, x, y, w, h):
    reply = window.get_image(x, y, w, h, X.ZPixmap, 0xFFFFFFFF)
    require(reply is not None and len(reply.data) == w * h * 4, "24-bit X11 BGRX pixels required")
    return Image.frombytes("RGB", (w, h), reply.data, "raw", "BGRX")


def digest(image):
    return hashlib.sha256(image.tobytes()).hexdigest()


def header_origin(window, dpr):
    geometry = window.get_geometry()
    probe = capture(window, 24 * dpr, 0, 1, min(geometry.height, 320 * dpr))
    for y in range(probe.height - 15 * dpr):
        if all(probe.getpixel((0, y + i)) == HEADER for i in range(15 * dpr)):
            return y
    return None


def wait_window(display, process, dpr):
    deadline = time.monotonic() + 30
    root = display.screen().root
    pid_atom = display.intern_atom("_NET_WM_PID", only_if_exists=True)
    while time.monotonic() < deadline:
        require(process.poll() is None, "native process exited before first frame")
        windows = []
        for window in root.query_tree().children:
            try:
                geometry = window.get_geometry()
                if window.get_attributes().map_state != X.IsViewable or geometry.width < 600:
                    continue
                if pid_atom:
                    prop = window.get_full_property(pid_atom, X.AnyPropertyType)
                    if prop is not None and len(prop.value) and int(prop.value[0]) != process.pid:
                        continue
                windows.append(window)
            except XError:
                continue
        require(len(windows) <= 1, "disposable Xvfb window is not isolated")
        if windows:
            origin = header_origin(windows[0], dpr)
            if origin is not None:
                return windows[0], origin
        time.sleep(0.02)
    raise RuntimeError("fixed header never appeared in native window")


def wait_size(window, width, height):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        g = window.get_geometry()
        if (g.width, g.height) == (width, height):
            return
        time.sleep(0.01)
    raise RuntimeError("native window resize was not applied")


def rail(window, origin, dpr):
    h = window.get_geometry().height
    return digest(capture(window, 28 * dpr, origin + 44 * dpr, 1, min(400 * dpr, h - origin - 44 * dpr)))


def whole(window):
    g = window.get_geometry()
    return capture(window, 0, 0, g.width, g.height)


def stable_whole(window):
    deadline = time.monotonic() + 15
    last = None
    repeat = 0
    while time.monotonic() < deadline:
        image = whole(window)
        current = digest(image)
        repeat = repeat + 1 if current == last else 0
        if repeat >= 2:
            return image
        last = current
        time.sleep(0.06)
    raise RuntimeError("native frame did not settle")


def thumb_rows(frame, origin, dpr):
    # Native thumb is drawn in a 7 CSS-px strip with a 2px margin; sample
    # its interior, excluding all authored page colors and antialiased edges.
    x = frame.width - round(5.5 * dpr)
    return [y for y in range(origin, frame.height) if frame.getpixel((x, y)) == THUMB]


def wheel(display, window, origin, dpr):
    g = window.get_geometry()
    x = 120 * dpr
    y = origin + 150 * dpr
    window.set_input_focus(X.RevertToParent, X.CurrentTime)
    xtest.fake_input(display, X.MotionNotify, x=g.x + g.border_width + x, y=g.y + g.border_width + y)
    display.sync()
    before = rail(window, origin, dpr)
    started = time.perf_counter_ns()
    xtest.fake_input(display, X.ButtonPress, detail=5)
    xtest.fake_input(display, X.ButtonRelease, detail=5)
    display.sync()
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if rail(window, origin, dpr) != before:
            return time.perf_counter_ns() - started
        time.sleep(0.002)
    raise RuntimeError("wheel did not update observed native document pixels")


def process_memory_kib(pid):
    # This validator runs on Linux. Read only the launched disposable native
    # browser's actual OS accounting; do not estimate RSS from pixel counts.
    fields = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        name, _, value = line.partition(":")
        if name in ("VmRSS", "VmHWM"):
            fields[name] = int(value.split()[0])
    require(set(fields) == {"VmRSS", "VmHWM"}, "native browser memory accounting missing")
    return {"rss_kib": fields["VmRSS"], "hwm_kib": fields["VmHWM"]}


def fixture(path):
    # A fixed object cannot take the provisional whole-page bitmap shift.
    # Authored rows have distinct colors, and the right strip is white.
    rows = "".join(
        f"<article style='background:rgb({30 + i % 100},{60 + (i * 17) % 120},{40 + (i * 31) % 100})'></article>"
        for i in range(80)
    )
    path.write_text(
        "<!doctype html><meta charset=utf-8><title>Retained native overlay gate</title>"
        "<style>*{box-sizing:border-box}html,body{margin:0;background:#fff}"
        "header{position:fixed;top:0;left:0;width:100%;height:36px;background:rgb(29,131,226);z-index:10}"
        "main{padding-top:36px}article{width:calc(100% - 48px);height:64px}</style>"
        f"<header></header><main>{rows}</main>", encoding="utf-8"
    )


@contextmanager
def serve_fixture(path):
    # The native command-line URL accepts HTTP/HTTPS/data only. Serve the
    # authored fixture unchanged on an ephemeral loopback address, with no
    # external network dependency or filesystem URL exception.
    payload = path.read_bytes()
    requests = []
    lock = Lock()

    class FixtureHandler(BaseHTTPRequestHandler):
        def do_GET(self):
            with lock:
                requests.append({"method": self.command, "path": self.path})
            if self.path != "/retained-overlay.html":
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(payload)

    with ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_address[1]}/retained-overlay.html", requests
        finally:
            server.shutdown()
            thread.join(timeout=5)


def gpu_submission_cap(logs, expect_async=False):
    """Parse queue depth only from actual asynchronous submit records."""
    submitted = [line for line in logs.splitlines() if "GPU drawable submitted:" in line]
    instrumented = [line for line in submitted if "in_flight=" in line]
    if expect_async or instrumented:
        require(submitted and len(instrumented) == len(submitted),
                "actual asynchronous submission depth missing")
        depths = [int(line.rsplit("in_flight=", 1)[1]) for line in instrumented]
        require(all(0 <= depth <= 2 for depth in depths), "GPU outstanding submission cap exceeded")
        return max(depths)
    # The exact synchronous control predates the queue-depth instrumentation.
    # Absence is not a measured zero and must not satisfy the candidate gate.
    return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--dpr", type=int, choices=[1, 2], required=True)
    parser.add_argument("--backend", choices=["softbuffer", "gpu"], default="softbuffer")
    parser.add_argument("--diagnostic", action="store_true", help="enable debug present logs; not clean timing")
    parser.add_argument("--expect-gpu-lazy", action="store_true",
                        help="prove actual GPU-only accepted ownership and subsequent native CPU fallback")
    parser.add_argument("--expect-async", action="store_true",
                        help="require asynchronous GPU queue-depth instrumentation")
    args = parser.parse_args()
    require(not args.expect_async or (args.backend == "gpu" and args.diagnostic),
            "GPU queue-depth proof requires diagnostic GPU backend")
    require(not args.expect_gpu_lazy or (args.backend == "gpu" and args.diagnostic),
            "GPU ownership proof requires diagnostic GPU backend")
    args.out.mkdir(parents=True, exist_ok=True)
    display = xdisplay.Display()
    require(display.has_extension("XTEST"), "XTEST required")
    require(display.screen().root_depth == 24, "24-bit Xvfb required")
    html = args.out / "retained-overlay.html"
    fixture(html)
    with serve_fixture(html) as (url, requests), tempfile.TemporaryDirectory(prefix="profile-", dir=args.out) as home:
        env = dict(os.environ)
        for key in ("WAYLAND_DISPLAY", "RENDER_DEBUG_FRAME", "RENDER_DUMP_FRAME", "RENDER_DEBUG_PRESENT",
                    "RENDER_RASTER_PROFILE", "RENDER_FORCE_SOFTBUFFER", "RENDER_STAGE_TIMING",
                    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env.pop(key, None)
        env.update(HOME=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home, XDG_RUNTIME_DIR=home,
                   RENDER_PROFILE_DIR=str(Path(home) / "profile"), WINIT_UNIX_BACKEND="x11",
                   XDG_SESSION_TYPE="x11", WINIT_X11_SCALE_FACTOR=str(args.dpr), RENDER_CHROME_THEME="light",
                   NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost")
        if args.backend == "softbuffer":
            env["RENDER_FORCE_SOFTBUFFER"] = "1"
        compose_dump = args.out / "full-cpu-compose.ppm"
        if args.diagnostic:
            env.update(RENDER_DEBUG_FRAME="1", RENDER_DEBUG_PRESENT="1",
                       RENDER_DUMP_FRAME=str(compose_dump.resolve()))
        log = args.out / "native.log"
        with log.open("wb") as output:
            process = subprocess.Popen([str(args.browser.resolve()), url],
                                       stdout=output, stderr=output, env=env)
            try:
                window, origin = wait_window(display, process, args.dpr)
                width, height = 1180 * args.dpr, 780 * args.dpr
                window.configure(x=0, y=0, width=width, height=height)
                display.sync()
                wait_size(window, width, height)
                # Normalize real pointer/focus before the first reference,
                # so browser chrome hover state does not differ later.
                window.set_input_focus(X.RevertToParent, X.CurrentTime)
                xtest.fake_input(display, X.MotionNotify, x=120 * args.dpr, y=origin + 150 * args.dpr)
                display.sync()
                initial = stable_whole(window)
                origin = header_origin(window, args.dpr)
                require(origin is not None, "initial fixed header disappeared")
                # Observe DPR from the actual fixed header height rather
                # than assuming the environment setting was honored.
                require(initial.getpixel((24 * args.dpr, origin + 35 * args.dpr)) == HEADER
                        and initial.getpixel((24 * args.dpr, origin + 36 * args.dpr)) != HEADER,
                        "native content DPR/header height mismatch")
                initial_thumb = thumb_rows(initial, origin, args.dpr)
                require(initial_thumb, "initial native full-compose thumb missing")
                initial.save(args.out / "initial.png")
                if args.diagnostic:
                    require(compose_dump.is_file(), "initial full CPU composition was not observed")
                    initial_compose_mtime = compose_dump.stat().st_mtime_ns
                samples = []
                previous_thumb_top = min(initial_thumb)
                for step in range(8):
                    samples.append(wheel(display, window, origin, args.dpr))
                    frame = stable_whole(window)
                    require(frame.crop((0, origin, width - 20 * args.dpr, origin + 36 * args.dpr)).tobytes()
                            == initial.crop((0, origin, width - 20 * args.dpr, origin + 36 * args.dpr)).tobytes(),
                            f"fixed header moved after wheel {step}")
                    rows = thumb_rows(frame, origin, args.dpr)
                    require(rows and min(rows) > previous_thumb_top, f"current native scrollbar thumb missing/stale at wheel {step}")
                    previous_thumb_top = min(rows)
                    frame.save(args.out / f"accepted-{step}.png")
                accepted = frame
                accepted_memory = process_memory_kib(process.pid)
                if args.diagnostic:
                    require(compose_dump.stat().st_mtime_ns == initial_compose_mtime,
                            "static retained scroll redundantly recomposed the entire native CPU window")
                if args.expect_gpu_lazy:
                    logs = log.read_text(errors="replace")
                    current_bytes = width * (height - origin) * 4
                    presents = [line for line in logs.splitlines()
                                if "composited scroll " in line and "present_time_us=Some(" in line]
                    require(len(presents) >= len(samples), "accepted GPU frames missing")
                    require(all(f"rgba_bytes={current_bytes} packed_capacity_bytes=0" in line
                                for line in presents), "GPU accepted frame kept duplicate packed viewport")
                    # A real chrome hover invokes ordinary CPU composition
                    # without scrolling or replacing the document. It must
                    # materialize the latest GPU-owned raw page, not a prior
                    # packed buffer. Compare the actual full CPU dump to the
                    # previously observed native page pixels.
                    g = window.get_geometry()
                    xtest.fake_input(display, X.MotionNotify, x=g.x + 24 * args.dpr, y=g.y + 20 * args.dpr)
                    display.sync()
                    fallback = stable_whole(window)
                    require(fallback.crop((0, origin, width, height)).tobytes()
                            == accepted.crop((0, origin, width, height)).tobytes(),
                            "native CPU fallback changed accepted GPU page pixels")
                    require(compose_dump.stat().st_mtime_ns != initial_compose_mtime,
                            "native CPU fallback did not run")
                    with Image.open(compose_dump) as cpu_fallback:
                        require(cpu_fallback.convert("RGB").crop((0, origin, width, height)).tobytes()
                                == accepted.crop((0, origin, width, height)).tobytes(),
                                "CPU materialization used stale packed pixels")
                    logs = log.read_text(errors="replace")
                    require(f"materialized accepted GPU page rgba_bytes={current_bytes} packed_bytes={current_bytes}"
                            in logs, "actual GPU ownership was not lazily materialized")
                    fallback.save(args.out / "gpu-to-cpu-fallback.png")
                    xtest.fake_input(display, X.MotionNotify, x=g.x + 120 * args.dpr,
                                     y=g.y + origin + 150 * args.dpr)
                    display.sync()
                    require(stable_whole(window).tobytes() == accepted.tobytes(),
                            "restoring native pointer changed exact page/chrome reference")
                if args.diagnostic:
                    before_resize_compose_mtime = compose_dump.stat().st_mtime_ns
                before_resize = rail(window, origin, args.dpr)
                # A real size change triggers full layout and full CPU
                # composition. Wait for each new frame before restoring size.
                window.configure(width=width, height=height + 4)
                display.sync()
                wait_size(window, width, height + 4)
                stable_whole(window)
                window.configure(width=width, height=height)
                display.sync()
                wait_size(window, width, height)
                reference = stable_whole(window)
                require(header_origin(window, args.dpr) == origin, "chrome/content origin changed after restore")
                require(rail(window, origin, args.dpr) == before_resize, "scroll position changed during reference resize")
                reference.save(args.out / "full-compose-reference.png")
                if args.diagnostic:
                    require(compose_dump.stat().st_mtime_ns != before_resize_compose_mtime,
                            "resize reference never ran full CPU composition")
                    with Image.open(compose_dump) as cpu_reference:
                        require(cpu_reference.convert("RGB").tobytes() == reference.tobytes(),
                                "reference native pixels differ from actual full CPU compose")
                require(accepted.tobytes() == reference.tobytes(),
                        "accepted native pixels differ from same-position full native compose")
                ordered = sorted(samples)
                report = dict(backend=args.backend, dpr=args.dpr, diagnostic=args.diagnostic,
                              samples=len(samples), median_ms=statistics.median(samples)/1e6,
                              p95_ms=ordered[math.ceil(.95*len(samples))-1]/1e6,
                              accepted_sha=digest(accepted), full_compose_sha=digest(reference),
                              identical=True, thumb_initial=min(initial_thumb), thumb_final=previous_thumb_top,
                              samples_ms=[sample/1e6 for sample in samples],
                              page_sha=digest(accepted.crop((0, origin, width, height))),
                              content_origin=origin,
                              accepted_memory=accepted_memory,
                              full_reference_memory=process_memory_kib(process.pid))
                logs = log.read_text(errors="replace")
                if args.backend == "gpu":
                    require("GPU presenter: adapter=" in logs, "requested GPU presenter was not installed")
                else:
                    require("RENDER_FORCE_SOFTBUFFER is set" in logs, "requested softbuffer presenter was not installed")
                if args.diagnostic:
                    accepted_presents = [line for line in logs.splitlines() if "composited scroll " in line and "present_time_us=Some(" in line]
                    require(len(accepted_presents) >= len(samples), "dedicated accepted native present not proven in debug log")
                    if args.backend == "gpu":
                        require("GPU upload:" in logs, "requested GPU backend was not observed")
                    report["dedicated_native_presents"] = len(accepted_presents)
                    report["full_cpu_composes_during_wheel"] = 0
                    if args.backend == "gpu":
                        report["max_in_flight"] = gpu_submission_cap(logs, args.expect_async)
                    if args.expect_gpu_lazy:
                        report["gpu_owned_rgba_bytes"] = current_bytes
                        report["gpu_accepted_packed_capacity_bytes"] = 0
                        report["native_cpu_fallback_exact"] = True
                require(any(request["method"] == "GET" and request["path"] == "/retained-overlay.html"
                            for request in requests), "native browser did not request the exact authored HTTP fixture")
                report["fixture_http_requests"] = list(requests)
                (args.out / "result.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
                print(json.dumps(report), flush=True)
            finally:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
    display.close()


if __name__ == "__main__":
    main()
