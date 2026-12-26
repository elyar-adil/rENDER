"""Actual native Linux X11 input-to-observed-pixel measurement under Xvfb.

This is not headless compositor timing, not a physical display latency
measurement, and not a macOS claim. A private disposable profile is used.
"""
from __future__ import annotations

import hashlib
import json
import math
import os
import re
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

from PIL import Image, ImageChops
from Xlib import X, display as xdisplay
from Xlib.ext import xtest
from Xlib.error import XError

from fixtures import ACTIVE, READY, MARKER_X, MARKER_Y, MARKER_W, MARKER_H, RAIL_X, RAIL_SAMPLE_Y, rail_color

POLL_SECONDS = 0.002
NATIVE_STARTS = 3
DIAGNOSTIC_STARTS = 3
ASSET_POLL_SECONDS = .01
ASSET_REFERENCE = json.loads(Path(__file__).with_name("asset_reference.json").read_text())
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




def asset_matches(window, origin, name):
    g=window.get_geometry()
    require((g.width,g.height-origin)==(1180,684),"known visible assets viewport mismatch")
    image=capture(window,0,origin,g.width,g.height-origin)
    references=ASSET_REFERENCE[name]
    return [hashlib.sha256(image.crop(tuple(item["rect"])).tobytes()).hexdigest()==item["sha256"]
            for item in references]


def observe_assets(window, origin, name, started, js_ready):
    first_ns=None
    first_count=None
    t0=time.monotonic()
    while time.monotonic()-t0<30:
        matches=asset_matches(window,origin,name)
        now=time.perf_counter_ns()
        count=sum(matches)
        if first_ns is None and count:
            first_ns=now-started
            first_count=count
        if all(matches):
            return {"first_observed_after_js_marker_ns":first_ns,
                    "first_observation_asset_count":first_count,
                    "all_visible_assets_ns":now-started,
                    "js_marker_ns":js_ready,"exact_visible_assets":len(matches),
                    "poll_sleep_ms":ASSET_POLL_SECONDS*1000}
        time.sleep(ASSET_POLL_SECONDS)
    raise RuntimeError(f"visible assets did not match known exact pixels for {name}: {matches}")


_STAGE_FIELDS=("ua-parse","collect-sheets","install-font-faces","cascade","inline-svg-discovery",
               "formatting","inline-svg","layout","display","raster")
_STAGE_UNITS={"ns":1e-6,"µs":1e-3,"ms":1.0,"s":1000.0}


def parse_stage_batches(raw):
    # Only exact full-render stage records, no nested/double-counted cascade-match,
    # transition or animation lines. Multiple full frames are retained separately.
    groups=[]; pending=None
    for line in raw.decode("utf-8",errors="strict").splitlines():
        m=re.fullmatch(r"stage ([a-z-]+): ([0-9]+(?:\.[0-9]+)?)(ns|µs|ms|s)",line)
        if not m or m[1] not in _STAGE_FIELDS:
            continue
        k=m[1];value=float(m[2])*_STAGE_UNITS[m[3]]
        if k=="ua-parse":
            require(pending is None,"overlapping/incomplete render profile group")
            pending={}
        require(pending is not None and k not in pending,f"unmatched/duplicate stage {k}")
        pending[k]=value
        if k=="raster":
            require(set(pending)==set(_STAGE_FIELDS),f"incomplete full-render stages {pending}")
            groups.append(pending);pending=None
    require(pending is None and groups,"no complete full render profile in click interval")
    return groups



def parse_generation_records(raw):
    lines=raw.decode("utf-8",errors="strict").splitlines()
    require(not any("UX_GEN_TRACE_LIMIT" in line for line in lines),"generation trace truncated")
    records=[]
    for line in lines:
        if not line.startswith("UX_GEN_TRACE "):continue
        tokens=line[len("UX_GEN_TRACE "):].split()
        record=dict(token.split("=",1) for token in tokens)
        require(len(record)==len(tokens) and {"seq","t_us","event"}<=set(record),"malformed trace record")
        for key in ("seq","t_us"):
            record[key]=int(record[key])
        records.append(record)
    # Cross-thread stderr writes may interleave; sequence is allocated before
    # timestamping, so event order uses monotonic timestamps and sequence tie-break.
    records.sort(key=lambda e:(e["t_us"],e["seq"]))
    require(records and len({e["seq"] for e in records})==len(records),"missing/duplicate generation trace records")
    queued=[r for r in records if r["event"]=="input_queued"]
    input_kinds=[r["kind"] for r in queued]
    expected=["pointerdown","mousedown","pointerup","mouseup","click"]
    require([x for x in input_kinds if x in expected]==expected,
            f"native event sequence differs: {input_kinds}")
    outcomes={r["task"]:r for r in records if r["event"]=="input_result"}
    require(all(r["task"] in outcomes for r in queued),"missing watched native input result")
    starts=[r for r in records if r["event"]=="worker_start"]
    finishes={r["generation"]:r for r in records if r["event"]=="worker_finish"}
    accepted={r["generation"]:r for r in records if r["event"]=="commit_accepted"}
    installed={r["generation"]:r for r in records if r["event"]=="commit_installed"}
    discarded={r["generation"] for r in records if r["event"] in ("commit_discard","commit_error")}
    presents={r["generation"] for r in records if r["event"]=="present_return" and r["retry"]=="false"}
    require(starts and all(r["generation"] in finishes for r in starts),"unmatched full worker start/finish")
    require(all(r["generation"] in accepted or r["generation"] in discarded for r in starts),"unmatched full worker commit")
    clicked=next(r for r in queued if r["kind"]=="click")
    click_result=outcomes[clicked["task"]]
    for start in starts:
        gen=start["generation"]
        if gen in accepted:
            require(gen in installed,"accepted generation not installed")
    require(any(r["generation"] in presents and r["generation"] in installed
                and int(accepted[r["generation"]]["output_revision"])>=int(click_result["revision"]) for r in starts),
            "no observed accepted/present-return generation at click result revision")
    frames=[]
    for r in starts:
        gen=r["generation"]
        frames.append({"gen":int(gen),"snapshot_revision":int(r["snapshot_revision"]),"active":int(r["active"]),
                       "worker_start_us":r["t_us"],"worker_finish_us":finishes[gen]["t_us"],
                       "accepted":accepted.get(gen),"installed":installed.get(gen),"present_return":gen in presents,
                       "discarded":gen in discarded})
    return {"records":records,"frames":frames,"click_result_revision":int(click_result["revision"]),
            "click_result_us":click_result["t_us"]}


def quiet_log_size(log):
    last=log.stat().st_size; since=time.monotonic();deadline=since+8
    while time.monotonic()<deadline:
        current=log.stat().st_size
        if current!=last:last=current;since=time.monotonic()
        if time.monotonic()-since>=.3:return current
        time.sleep(.025)
    raise RuntimeError("native diagnostic log did not quiesce")


def state_record(display, window):
    g=window.get_geometry()
    pointer=window.query_pointer()
    focus=display.get_input_focus().focus
    return {"geometry":[g.x,g.y,g.width,g.height,g.border_width],
            "pointer":[pointer.root_x,pointer.root_y,pointer.win_x,pointer.win_y,pointer.mask],
            "focus":int(getattr(focus,"id",focus))}


def full_snapshot(window, origin, scratch, name, sample, phase):
    # Return the exact image that was stable on three consecutive captures,
    # and preserve its lossless bytes before any assertion can fail.
    deadline=time.monotonic()+8
    last=None
    same=0
    while time.monotonic()<deadline:
        g=window.get_geometry()
        image=capture(window,0,origin,g.width,g.height-origin)
        raw=image.tobytes()
        fingerprint=(image.width,image.height,hashlib.sha256(raw).hexdigest())
        same=same+1 if fingerprint==last else 0
        if same>=2:
            path=scratch/f"{name}-{sample}-native-{phase}"
            image.save(path.with_suffix(".png"))
            path.with_suffix(".rgb").write_bytes(raw)
            emit("UX_NATIVE_CAPTURE",fixture=name,sample=sample,phase=phase,
                 dimensions=[image.width,image.height],rgb_sha256=fingerprint[2])
            return image,fingerprint
        last=fingerprint
        time.sleep(.05)
    raise RuntimeError(f"native content did not settle: {phase}")


def pixel_diff(before, after):
    if before.size!=after.size:
        return {"same_dimensions":False,"before":list(before.size),"after":list(after.size)}
    difference=ImageChops.difference(before,after)
    channels=difference.split()
    mask=ImageChops.lighter(ImageChops.lighter(channels[0],channels[1]),channels[2]).point(lambda v:255 if v else 0)
    w,h=before.size
    return {"same_dimensions":True,"bbox":mask.getbbox(),"pixels":mask.histogram()[255],
            "top80":mask.crop((0,0,w,min(80,h))).histogram()[255],
            "body":mask.crop((0,min(80,h),w,h)).histogram()[255],
            "right32":mask.crop((max(w-32,0),0,w,h)).histogram()[255]}


def normalize_before_baseline(display, window, x, y):
    g=window.get_geometry()
    # Only this disposable Xvfb window is affected. Ordinary native focus
    # and pointer events occur before measuring any click latency.
    window.set_input_focus(X.RevertToParent,X.CurrentTime)
    xtest.fake_input(display,X.MotionNotify,x=g.x+g.border_width+x,y=g.y+g.border_width+y)
    display.sync()
    time.sleep(.5)
    state=state_record(display,window)
    require(state["focus"]==window.id and state["pointer"][2:4]==[x,y] and state["pointer"][4]==0,
            f"unable to establish clean native input state: {state}")
    return state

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


def native_pass(binary: Path, url: str, scratch: Path, name: str, sample: int, diagnostic=False):
    display = xdisplay.Display()
    require(display.has_extension("XTEST"), "XTEST not available")
    require(display.screen().root_depth == 24, "Xvfb depth must be 24")
    with tempfile.TemporaryDirectory(prefix="profile-", dir=scratch) as home:
        profile = Path(home)
        log = scratch / f"{name}-{sample}-native.stderr"
        env = dict(os.environ)
        for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy",
                    "all_proxy", "WAYLAND_DISPLAY", "RENDER_STAGE_TIMING", "RENDER_DEBUG_FRAME",
                    "RENDER_RASTER_PROFILE", "RENDER_DEBUG_FRAGMENT", "RENDER_LAYOUT_PROFILE",
                    "RENDER_CLICK_GENERATION_TRACE"):
            env.pop(key, None)
        env.update(HOME=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home,
                   RENDER_PROFILE_DIR=str(profile/"profile"), NO_PROXY="127.0.0.1,localhost",
                   XDG_SESSION_TYPE="x11", WINIT_UNIX_BACKEND="x11", XDG_RUNTIME_DIR=home)
        if diagnostic:
            env["RENDER_STAGE_TIMING"]="1"
            env["RENDER_CLICK_GENERATION_TRACE"]="1"
        with log.open("wb") as out:
            started = time.perf_counter_ns()
            process = subprocess.Popen([str(binary), url], env=env, stdout=out, stderr=out)
            try:
                window, origin = window_for_process(display, process, time.monotonic()+30)
                first_visible = time.perf_counter_ns()-started
                assets=observe_assets(window,origin,name,started,first_visible)
                emit("UX_ASSETS_READY",fixture=name,sample=sample,diagnostic=diagnostic,**assets)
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
                raw_start_state=state_record(display,window)
                raw_start_image,raw_start_digest=full_snapshot(window,origin,scratch,name,sample,"before-normalization")
                baseline_state=normalize_before_baseline(display,window,marker_x,marker_y_)
                initial_image,initial=full_snapshot(window,origin,scratch,name,sample,"initial")
                require(state_record(display,window)==baseline_state,"initial capture input state changed")
                require(all(asset_matches(window,origin,name)),"baseline lost a known visible thumbnail")
                emit("UX_NATIVE_INPUT_BASELINE",fixture=name,sample=sample,before=raw_start_state,
                     baseline=baseline_state,normalization_diff=pixel_diff(raw_start_image,initial_image))
                require(pixel(window,marker_x,marker_y_)==READY and pixel(window,status_x,marker_y_)==READY,
                        "normalization changed ready markers")
                initial_body = stable_digest(window, origin, time.monotonic()+8, exclude_top=80)
                expanded_body = None
                first_expanded=None
                calibrated = []
                for _ in range(50):
                    before = time.perf_counter_ns()
                    pixel(window, marker_x, marker_y_)
                    calibrated.append(time.perf_counter_ns()-before)
                clicks = []
                grouped_stages=[]
                for i in range(CLICKS):
                    expected = ACTIVE if i%2 == 0 else READY
                    offset=quiet_log_size(log) if diagnostic else None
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
                    if i==0 or i==CLICKS-1 or (expected==READY and body!=initial_body) or (expected==ACTIVE and expanded_body not in (None,body)):
                        click_image,click_digest=full_snapshot(window,origin,scratch,name,sample,f"click-{i+1}")
                        if i==0:first_expanded=click_digest
                        emit("UX_NATIVE_CLICK_CAPTURE",fixture=name,sample=sample,click=i+1,
                             state=state_record(display,window),diff=pixel_diff(initial_image,click_image))
                    if expected == ACTIVE:
                        require(body != initial_body, "expanded body did not visibly change")
                        if expanded_body is None:
                            expanded_body = body
                        require(body == expanded_body, "expanded body pixels were not repeatable")
                    else:
                        require(body == initial_body, "collapsed body pixels did not restore")
                    if diagnostic:
                        end=quiet_log_size(log)
                        with log.open("rb") as stream:
                            stream.seek(offset)
                            raw=stream.read(end-offset)
                        groups=parse_stage_batches(raw)
                        trace=parse_generation_records(raw)
                        require(len(groups)==len(trace["frames"])==1,"candidate must issue exactly one complete full render")
                        frame=trace["frames"][0]
                        changes=[e for e in trace["records"] if e["event"]=="active_chain"]
                        require(len(changes)==2 and changes[0]["old"]=="0" and int(changes[0]["new"])>0
                                and changes[1]["old"]==changes[0]["new"] and changes[1]["new"]=="0"
                                and all(e["invalidate"]=="false" for e in changes),"active state not updated without redundant render")
                        require(frame["active"]==0 and frame["snapshot_revision"]==trace["click_result_revision"]
                                and frame["present_return"],"candidate single frame not current click revision")
                        emit("UX_CLICK_GENERATION_TRACE",fixture=name,sample=sample,click=i+1,**trace)
                        grouped_stages.append(groups)
                        emit("UX_CLICK_STAGE_BATCH",fixture=name,sample=sample,click=i+1,
                             direction="expand" if expected==ACTIVE else "collapse",
                             stages_ms=groups,visible_ns=clicks[-1],scope="diagnostic only; stage groups observed in quiescent click interval, not causal queue attribution")
                final_state=state_record(display,window)
                after_image,after_clicks=full_snapshot(window,origin,scratch,name,sample,"after-clicks")
                verified_final_state=state_record(display,window)
                emit("UX_NATIVE_RESTORE_COMPARE",fixture=name,sample=sample,
                     baseline_state=baseline_state,final_state=final_state,verified_final_state=verified_final_state,
                     raw_before_vs_after=pixel_diff(raw_start_image,after_image),
                     same_state_diff=pixel_diff(initial_image,after_image),
                     before_normalization_sha=raw_start_digest[2],initial_sha=initial[2],after_sha=after_clicks[2])
                require(final_state==baseline_state and verified_final_state==baseline_state,
                        "even click sequence changed native pointer/focus/geometry state")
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
                _,final=full_snapshot(window,origin,scratch,name,sample,"after-scrolls")
                require(final != initial, "scroll did not visibly change content")
                emit("UX_NATIVE_PASS", fixture=name, sample=sample, dpr=1,
                     first_js_ready_visible_ms=first_visible/1e6,
                     readback_calibration=distribution(calibrated), polling_sleep_ms=POLL_SECONDS*1000,
                     click_ns=clicks, wheel_ns=scrolls, scroll_indices=indices,
                     initial=initial, expanded_body=expanded_body, after_clicks=after_clicks, final=final)
                require(first_expanded is not None,"expanded raw capture missing")
                if not diagnostic:require(b"stage ua-parse:" not in log.read_bytes() and b"UX_GEN_TRACE" not in log.read_bytes(),"headline printed diagnostic stages")
                else: require(b"UX_GEN_TRACE_LIMIT" not in log.read_bytes(),"trace limit reached")
                return {"first":first_visible, "assets":assets,"stages":grouped_stages,"clicks":clicks, "scrolls":scrolls,
                        "first_expanded":first_expanded,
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


def run_native(binary, urls, scratch, diagnostic=False):
    count=DIAGNOSTIC_STARTS if diagnostic else NATIVE_STARTS
    summaries={}
    for name in ("mixed_news", "mixed_dashboard"):
        runs = [native_pass(binary, urls[name], scratch, name, i, diagnostic) for i in range(count)]
        require(all((x["indices"],x["initial"],x["expanded_body"],x["final"]) ==
                    (runs[0]["indices"],runs[0]["initial"],runs[0]["expanded_body"],runs[0]["final"]) for x in runs),
                f"native screenshot or scroll sequence changed across starts: {name}")
        summaries[name]=runs
        emit("UX_NATIVE_SUMMARY", fixture=name, starts=len(runs), diagnostic=diagnostic,
             all_visible_assets=distribution([x["assets"]["all_visible_assets_ns"] for x in runs]),
             first_observed_asset_after_js_marker=distribution([x["assets"]["first_observed_after_js_marker_ns"] for x in runs]),
             scope="Linux Xvfb actual native XTest input to observed content pixels, DPR1",
             startup=distribution([x["first"] for x in runs]),
             click=distribution([v for x in runs for v in x["clicks"]]),
             wheel=distribution([v for x in runs for v in x["scrolls"]]),
             readback_calibration=distribution([v for x in runs for v in x["calibration"]]),
             raw_content_exact=True, scroll_indices=runs[0]["indices"])

    return summaries
