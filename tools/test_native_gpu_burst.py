#!/usr/bin/env python3
"""Separate native queue stress oracle; does not replace the strict scroll gate.

A synchronous sequential XTest control establishes the final page. The same
12 native wheel inputs are then submitted in a burst (optionally temporarily
unmap the real X11 window). Every resulting frame must equal ordinary native
composition at the same final position. Cross-source final page hashes are
compared by the validation workflow. No claimed scanout or hardware refresh.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from Xlib import X, display as xdisplay
from Xlib.ext import xtest

from test_native_scroll_overlay import (
    HEADER, digest, fixture, header_origin, rail, require, serve_fixture,
    stable_whole, thumb_rows, wait_size, wait_window, wheel,
)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--dpr", type=int, choices=(1, 2), required=True)
    parser.add_argument("--mode", choices=("sequential", "burst", "occluded"), required=True)
    parser.add_argument("--expect-async", action="store_true")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    html = args.out / "retained-overlay.html"
    fixture(html)
    display = xdisplay.Display()
    require(display.has_extension("XTEST") and display.screen().root_depth == 24,
            "actual 24-bit X11 XTEST required")
    with serve_fixture(html) as (url, requests), tempfile.TemporaryDirectory(prefix="profile-", dir=args.out) as home:
        env = dict(os.environ)
        for key in ("WAYLAND_DISPLAY", "RENDER_FORCE_SOFTBUFFER", "RENDER_DUMP_FRAME",
                    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env.pop(key, None)
        env.update(HOME=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home, XDG_RUNTIME_DIR=home,
                   RENDER_PROFILE_DIR=str(Path(home) / "profile"), WINIT_UNIX_BACKEND="x11",
                   XDG_SESSION_TYPE="x11", WINIT_X11_SCALE_FACTOR=str(args.dpr), RENDER_CHROME_THEME="light",
                   NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost",
                   RENDER_DEBUG_PRESENT="1", RENDER_DEBUG_FRAME="1")
        log = args.out / "native.log"
        with log.open("wb") as output:
            proc = subprocess.Popen([str(args.browser.resolve()), url], stdout=output, stderr=output, env=env)
            try:
                window, origin = wait_window(display, proc, args.dpr)
                width, height = 1180 * args.dpr, 780 * args.dpr
                window.configure(x=0, y=0, width=width, height=height)
                display.sync()
                wait_size(window, width, height)
                origin = header_origin(window, args.dpr)
                require(origin is not None, "initial fixed header missing")
                window.set_input_focus(X.RevertToParent, X.CurrentTime)
                xtest.fake_input(display, X.MotionNotify, x=120*args.dpr, y=origin+150*args.dpr)
                display.sync()
                initial = stable_whole(window)
                first_thumb = thumb_rows(initial, origin, args.dpr)
                require(first_thumb, "initial scrollbar missing")
                initial.save(args.out/"initial.png")
                if args.mode == "sequential":
                    for _ in range(12):
                        wheel(display, window, origin, args.dpr)
                        stable_whole(window)
                else:
                    for _ in range(12):
                        xtest.fake_input(display, X.ButtonPress, detail=5)
                        xtest.fake_input(display, X.ButtonRelease, detail=5)
                        display.flush()
                        time.sleep(0.002)
                    display.sync()
                    if args.mode == "occluded":
                        window.unmap()
                        display.sync()
                        require(window.get_attributes().map_state == X.IsUnmapped, "actual window unmap failed")
                        time.sleep(0.25)
                        window.map()
                        display.sync()
                        require(window.get_attributes().map_state == X.IsViewable, "actual window remap failed")
                        window.set_input_focus(X.RevertToParent, X.CurrentTime)
                        xtest.fake_input(display, X.MotionNotify, x=120*args.dpr, y=origin+150*args.dpr)
                        display.sync()
                # Allow asynchronous job completion after the final native input;
                # this is a correctness stress case, not a clean timing result.
                time.sleep(0.7)
                accepted = stable_whole(window)
                require(header_origin(window,args.dpr)==origin, "fixed header moved")
                require(accepted.getpixel((24*args.dpr, origin+35*args.dpr))==HEADER, "fixed header missing")
                thumb = thumb_rows(accepted,origin,args.dpr)
                require(thumb and min(thumb)>min(first_thumb), "burst did not advance scrollbar")
                accepted.save(args.out/"accepted.png")
                before=rail(window,origin,args.dpr)
                window.configure(height=height+4)
                display.sync()
                wait_size(window,width,height+4)
                stable_whole(window)
                window.configure(height=height)
                display.sync()
                wait_size(window,width,height)
                reference=stable_whole(window)
                require(rail(window,origin,args.dpr)==before, "resize changed accepted scroll position")
                reference.save(args.out/"reference.png")
                require(accepted.tobytes()==reference.tobytes(), "burst accepted frame differed from complete native compose")
                logs=log.read_text(errors="replace")
                require("GPU presenter: adapter=" in logs, "GPU presenter did not install")
                submitted=[line for line in logs.splitlines() if "GPU drawable submitted:" in line]
                max_inflight=max((int(line.rsplit("in_flight=",1)[1]) for line in submitted),default=0)
                if args.expect_async:
                    require(submitted and max_inflight<=2, "actual GPU submission cap not proven")
                require(any(r["path"]=="/retained-overlay.html" for r in requests), "fixture not requested")
                report=dict(mode=args.mode,dpr=args.dpr,inputs=12,identical=True,
                            page_sha=digest(accepted.crop((0,origin,width,height))),
                            accepted_sha=digest(accepted),max_in_flight=max_inflight,
                            thumb_initial=min(first_thumb),thumb_final=min(thumb),
                            actual_unmap_remap=args.mode=="occluded")
                (args.out/"result.json").write_text(json.dumps(report,indent=2),encoding="utf-8")
                print(json.dumps(report),flush=True)
            finally:
                proc.terminate()
                try: proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    display.close()


if __name__=="__main__":
    main()
