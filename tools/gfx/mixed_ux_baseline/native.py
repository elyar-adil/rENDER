"""Actual native Linux X11 input-to-observed-pixel measurement under Xvfb.

This is not headless compositor timing, not a physical display latency
measurement, and not a macOS claim. A private disposable profile is used.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

from PIL import Image
from Xlib import X, display as xdisplay
from Xlib.ext import xtest
from Xlib.error import XError

from fixtures import ACTIVE, READY, MARKER_X, MARKER_Y, MARKER_W, MARKER_H, RAIL_X, RAIL_SAMPLE_Y, rail_color

POLL_SECONDS = 0.002
NATIVE_STARTS = 3
CLICKS = 12
WHEEL_STEPS = 16
PALETTE = {rail_color(i): i for i in range(512)}


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def distribution(samples):
    ordered = sorted(samples)
    return {"samples": len(ordered), "median_ms": statistics.median(ordered)/1e6,
            "p95_ms": ordered[math.ceil(.95*len(ordered))-1]/1e6, "max_ms": ordered[-1]/1e6}


def emit(label, **values):
    print(label, json.dumps(values, separators=(",", ":")), flush=True)


def capture(window, x, y, width, height):
    reply = window.get_image(x, y, width, height, X.ZPixmap, 0xffffffff)
    require(reply is not None and len(reply.data) == width*height*4,
            "Xvfb 24-bit BGRX capture expected")
    return Image.frombytes("RGB", (width, height), reply.data, "raw", "BGRX")


def pixel(window, x, y):
    return capture(window, x, y, 1, 1).getpixel((0, 0))


def marker_y(window):
    g = window.get_geometry()
    if g.width < 200 or g.height < 240:
        return None
    image = capture(window, MARKER_X+MARKER_W//2, 0, 1, min(g.height, 240))
    run = 0
    for i in range(image.height):
        run = run+1 if image.getpixel((0, i)) == READY else 0
        if run == MARKER_H:
            origin = i-run+1-MARKER_Y
            if origin >= 0:
                return origin
    return None


def window_for_process(display, process, deadline):
    root = display.screen().root
    pid_atom = display.intern_atom("_NET_WM_PID", only_if_exists=True)
    while time.monotonic() < deadline:
        require(process.poll() is None, "native application exited before ready marker")
        candidates = []
        for window in root.query_tree().children:
            try:
                g = window.get_geometry()
                a = window.get_attributes()
                if a.map_state != X.IsViewable or g.width < 600 or g.height < 400:
                    continue
                if pid_atom:
                    prop = window.get_full_property(pid_atom, X.AnyPropertyType)
                    if prop is not None and len(prop.value) and int(prop.value[0]) != process.pid:
                        continue
                candidates.append(window)
            except XError:
                continue
        require(len(candidates) <= 1, "more than one eligible Xvfb native window")
        if candidates:
            window = candidates[0]
            try:
                origin = marker_y(window)
                if origin is not None:
                    return window, origin
            except XError:
                pass
        time.sleep(POLL_SECONDS)
    raise RuntimeError("native JS-ready marker did not appear before deadline")


def content_digest(window, origin, exclude_top=0):
    g = window.get_geometry()
    image = capture(window, 0, origin+exclude_top, g.width, g.height-origin-exclude_top)
    return (image.width, image.height, hashlib.sha256(image.tobytes()).hexdigest())


def stable_digest(window, origin, deadline, exclude_top=0):
    last = None
    same = 0
    while time.monotonic() < deadline:
        current = content_digest(window, origin, exclude_top)
        same = same+1 if current == last else 0
        if same >= 2:
            return current
        last = current
        time.sleep(.05)
    raise RuntimeError("native content did not settle to repeatable pixels")


def send_button(display, window, x, y, button):
    g = window.get_geometry()
    # Xvfb runs with no window manager. The eligible window is a direct root
    # child, so get_geometry coordinates are absolute apart from border width.
    screen_x, screen_y = g.x+g.border_width+x, g.y+g.border_width+y
    xtest.fake_input(display, X.MotionNotify, x=screen_x, y=screen_y)
    display.sync()
    started = time.perf_counter_ns()
    xtest.fake_input(display, X.ButtonPress, detail=button)
    xtest.fake_input(display, X.ButtonRelease, detail=button)
    display.sync()
    return started


def wait_pixel(window, x, y, predicate, deadline):
    while time.monotonic() < deadline:
        current = pixel(window, x, y)
        if predicate(current):
            return current, time.perf_counter_ns()
        time.sleep(POLL_SECONDS)
    raise RuntimeError(f"expected native pixel did not appear at {x},{y}")


def settle_pixel(window, x, y, deadline):
    last = None
    since = time.monotonic()
    while time.monotonic() < deadline:
        current = pixel(window, x, y)
        if current != last:
            last, since = current, time.monotonic()
        elif time.monotonic()-since >= .06:
            return current
        time.sleep(POLL_SECONDS)
    raise RuntimeError("native scroll did not settle")


def native_pass(binary: Path, url: str, scratch: Path, name: str, sample: int):
    display = xdisplay.Display()
    require(display.has_extension("XTEST"), "XTEST not available")
    require(display.screen().root_depth == 24, "Xvfb depth must be 24")
    with tempfile.TemporaryDirectory(prefix="profile-", dir=scratch) as home:
        profile = Path(home)
        log = scratch / f"{name}-{sample}-native.stderr"
        env = dict(os.environ)
        for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy",
                    "all_proxy", "WAYLAND_DISPLAY", "RENDER_STAGE_TIMING", "RENDER_DEBUG_FRAME"):
            env.pop(key, None)
        env.update(HOME=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home,
                   RENDER_PROFILE_DIR=str(profile/"profile"), NO_PROXY="127.0.0.1,localhost",
                   XDG_SESSION_TYPE="x11", WINIT_UNIX_BACKEND="x11", XDG_RUNTIME_DIR=home)
        with log.open("wb") as out:
            started = time.perf_counter_ns()
            process = subprocess.Popen([str(binary), url], env=env, stdout=out, stderr=out)
            try:
                window, origin = window_for_process(display, process, time.monotonic()+30)
                first_visible = time.perf_counter_ns()-started
                marker_x = MARKER_X+MARKER_W//2
                marker_y_ = origin+MARKER_Y+MARKER_H//2
                status_x = 108
                marker_row = capture(window, 0, marker_y_, 160, 1)
                require(all(marker_row.getpixel((x,0)) == READY for x in range(MARKER_X,MARKER_X+MARKER_W)),
                        "native marker CSS scale must be exactly one")
                require(marker_row.getpixel((MARKER_X-1,0)) != READY and
                        marker_row.getpixel((MARKER_X+MARKER_W,0)) != READY,
                        "native marker edges not exact")
                require(pixel(window, marker_x, marker_y_) == READY, "ready action pixel")
                require(pixel(window, status_x, marker_y_) == READY, "ready secondary pixel")
                initial = stable_digest(window, origin, time.monotonic()+8)
                initial_body = stable_digest(window, origin, time.monotonic()+8, exclude_top=80)
                expanded_body = None
                calibrated = []
                for _ in range(50):
                    before = time.perf_counter_ns()
                    pixel(window, marker_x, marker_y_)
                    calibrated.append(time.perf_counter_ns()-before)
                clicks = []
                for i in range(CLICKS):
                    expected = ACTIVE if i%2 == 0 else READY
                    before = send_button(display, window, marker_x, marker_y_, 1)
                    _, after = wait_pixel(window, marker_x, marker_y_, lambda p: p == expected,
                                          time.monotonic()+8)
                    _, after_status = wait_pixel(window, status_x, marker_y_, lambda p: p == expected,
                                                 time.monotonic()+2)
                    require(pixel(window, marker_x, marker_y_) == expected, "click marker reverted")
                    clicks.append(max(after, after_status)-before)
                    # Outside the timing window, independently prove the normal
                    # body pixels below both fixed markers really reflowed.
                    body = stable_digest(window, origin, time.monotonic()+8, exclude_top=80)
                    if expected == ACTIVE:
                        require(body != initial_body, "expanded body did not visibly change")
                        if expanded_body is None:
                            expanded_body = body
                        require(body == expanded_body, "expanded body pixels were not repeatable")
                    else:
                        require(body == initial_body, "collapsed body pixels did not restore")
                after_clicks = stable_digest(window, origin, time.monotonic()+8)
                require(after_clicks == initial, "even click sequence did not restore exact content")
                rail_y = origin+RAIL_SAMPLE_Y
                rail = pixel(window, RAIL_X, rail_y)
                require(rail in PALETTE, f"scroll rail not visible: {rail}")
                indices = [PALETTE[rail]]
                scrolls = []
                for _ in range(WHEEL_STEPS):
                    before = send_button(display, window, 400, origin+300, 5)
                    _, after = wait_pixel(window, RAIL_X, rail_y, lambda p: p != rail,
                                          time.monotonic()+8)
                    rail = settle_pixel(window, RAIL_X, rail_y, time.monotonic()+3)
                    require(rail in PALETTE and PALETTE[rail] > indices[-1],
                            f"wheel event did not advance scroll rail: {rail}, prior={indices[-1]}")
                    indices.append(PALETTE[rail])
                    require(pixel(window, marker_x, marker_y_) == READY, "fixed marker moved on scroll")
                    scrolls.append(after-before)
                final = stable_digest(window, origin, time.monotonic()+8)
                require(final != initial, "scroll did not visibly change content")
                emit("UX_NATIVE_PASS", fixture=name, sample=sample, dpr=1,
                     first_js_ready_visible_ms=first_visible/1e6,
                     readback_calibration=distribution(calibrated), polling_sleep_ms=POLL_SECONDS*1000,
                     click_ns=clicks, wheel_ns=scrolls, scroll_indices=indices,
                     initial=initial, expanded_body=expanded_body, after_clicks=after_clicks, final=final)
                return {"first":first_visible, "clicks":clicks, "scrolls":scrolls,
                        "indices":indices, "initial":initial, "expanded_body":expanded_body,
                        "final":final, "calibration":calibrated}
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
                display.close()


def run_native(binary, urls, scratch):
    for name in ("mixed_news", "mixed_dashboard"):
        runs = [native_pass(binary, urls[name], scratch, name, i) for i in range(NATIVE_STARTS)]
        require(all((x["indices"],x["initial"],x["expanded_body"],x["final"]) ==
                    (runs[0]["indices"],runs[0]["initial"],runs[0]["expanded_body"],runs[0]["final"]) for x in runs),
                f"native screenshot or scroll sequence changed across starts: {name}")
        emit("UX_NATIVE_SUMMARY", fixture=name, starts=len(runs),
             scope="Linux Xvfb actual native XTest input to observed content pixels, DPR1",
             startup=distribution([x["first"] for x in runs]),
             click=distribution([v for x in runs for v in x["clicks"]]),
             wheel=distribution([v for x in runs for v in x["scrolls"]]),
             readback_calibration=distribution([v for x in runs for v in x["calibration"]]),
             raw_content_exact=True, scroll_indices=runs[0]["indices"])
