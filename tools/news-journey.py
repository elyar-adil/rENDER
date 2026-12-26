#!/usr/bin/env python3
"""Actual visible NewsSite journeys on exact official Speedometer 3.1 static exports.

The original exports are never modified. The sole HTTP server is a closed origin
and non-forwarding proxy. No benchmark score, timing comparison, or live sites.
"""
import argparse
import csv
import hashlib
import http.client
import http.server
import io
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess as sp
import sys
import threading
import time
from urllib.parse import urlsplit

MANIFEST = json.loads(Path(__file__).with_name("news-journey-manifest.json").read_text())
WIDTH, CHROME_HEIGHT, HEIGHT = 1180, 96, 684
APPS = {"news-next": "#/home", "news-nuxt": ""}
# Checked against both exact upstream data/en/content.js source files.
LANDMARKS = {"home": ("Breaking News", "Nisl nunc mi ipsum"),
             "us": ("World News", "Sed egestas egestas"),
             "world": ("Global trends", "Sed id semper"),
             "politics": ("What Really Matters", "Libero justo laoreet")}
MIME = {".js": "application/javascript", ".css": "text/css", ".html": "text/html",
        ".jpg": "image/jpeg", ".ico": "image/x-icon"}


def cmd(*args, **kwargs):
    return sp.check_output([str(a) for a in args], text=True, timeout=10, **kwargs).strip()


def gitblob(raw):
    return hashlib.sha1(b"blob " + str(len(raw)).encode() + b"\0" + raw).hexdigest()


def verify_exports(upstream):
    assert cmd("git", "-C", upstream, "rev-parse", "HEAD") == MANIFEST["commit"]
    assert cmd("git", "-C", upstream, "rev-parse", "HEAD^{tree}") == MANIFEST["tree"]
    assert gitblob((upstream / "LICENSE").read_bytes()) == MANIFEST["license"]
    root = upstream / "resources/newssite"
    files = {}
    for app, tree in MANIFEST["distTrees"].items():
        dist = root / app / "dist"
        assert not dist.is_symlink() and not dist.parent.is_symlink()
        assert cmd("git", "-C", upstream, "rev-parse", f"HEAD:resources/newssite/{app}/dist") == tree
        for path in dist.rglob("*"):
            assert not path.is_symlink(), path
            if path.is_dir():
                continue
            key = path.relative_to(root).as_posix()
            meta = MANIFEST["files"][key]
            raw = path.read_bytes()
            assert path.is_file() and len(raw) == meta["size"] and gitblob(raw) == meta["sha"], key
            assert path.suffix in MIME, path
            files["/" + key] = raw
    assert set(files) == {"/" + k for k in MANIFEST["files"]}
    return files


class ClosedHTTP(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, files):
        super().__init__(("127.0.0.1", 0), Handler)
        self.origin = "http://127.0.0.1:" + str(self.server_port)
        self.host = "127.0.0.1:" + str(self.server_port)
        self.files = files
        self.events = []
        self.events_lock = threading.Lock()

    def record(self, method, target, host, code):
        with self.events_lock:
            self.events.append({"method": method, "target": target, "host": host, "status": code})


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *_):
        pass

    def deny(self, code=403):
        self.close_connection = True
        self.server.record(self.command, self.path, self.headers.get("Host"), code)
        self.send_response(code)
        self.send_header("Content-Length", "0")
        self.send_header("Connection", "close")
        self.end_headers()

    def do_CONNECT(self):
        # ureq uses CONNECT for explicit HTTP proxies, including for HTTP
        # loopback URLs. This is NOT a forwarding tunnel. Only the exact
        # existing literal loopback authority is accepted, and the next
        # request is parsed here by the same strict immutable allowlist.
        # No outbound socket, DNS, alternate authority, TLS or nested CONNECT.
        if (getattr(self, "local_connect", False)
                or self.path != self.server.host
                or self.headers.get("Host") != self.server.host
                or self.headers.get("Transfer-Encoding") is not None
                or self.headers.get("Content-Length") not in (None, "0")):
            return self.deny()
        self.local_connect = True
        self.server.record(self.command, self.path, self.headers.get("Host"), 200)
        self.wfile.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        self.wfile.flush()
        self.connection.settimeout(5)
        self.close_connection = False

    def do_POST(self):
        self.deny(405)

    def do_GET(self):
        self.serve()

    def do_HEAD(self):
        self.serve()

    def serve(self):
        # No resolution, network client, redirects, rewrite, file lookup or
        # proxy forwarding, even for a seemingly local arbitrary path.
        original_target = self.requestline.split()[1]
        if original_target.startswith("//"):
            return self.deny()
        try:
            target = urlsplit(self.path)
        except ValueError:
            return self.deny()
        if (self.headers.get("Transfer-Encoding") is not None
                or self.headers.get("Content-Length") not in (None, "0")
                or self.headers.get("Host") != self.server.host or target.query
                or target.fragment or target.username or target.password):
            return self.deny()
        if target.scheme or target.netloc:
            if target.scheme != "http" or target.netloc != self.server.host:
                return self.deny()
        elif not self.path.startswith("/") or self.path.startswith("//"):
            return self.deny()
        raw = self.server.files.get(target.path)
        if raw is None:
            return self.deny(404)
        self.close_connection = True
        self.server.record(self.command, self.path, self.headers.get("Host"), 200)
        self.send_response(200)
        self.send_header("Content-Type", MIME[Path(target.path).suffix])
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()
        if self.command == "GET":
            self.wfile.write(raw)


def canary(server):
    # Actively verify a separate request to each rejection route without
    # ever resolving the invalid hostname or issuing a real external call.
    path = next(iter(server.files))
    checks = [
        ("GET", path, server.host, 200),
        ("HEAD", server.origin + path, server.host, 200),
        ("GET", "http://deny.invalid/style.css", "deny.invalid", 403),
        ("CONNECT", "deny.invalid:443", "deny.invalid:443", 403),
        ("GET", "/unlisted.css", server.host, 404),
        ("GET", "/redirect?url=http://deny.invalid", server.host, 403),
        ("GET", "//deny.invalid/style.css", server.host, 403),
        ("GET", path, "deny.invalid", 403),
        ("POST", path, server.host, 405),
    ]
    for method, target, host, expected in checks:
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        try:
            connection.request(method, target, headers={"Host": host})
            result = connection.getresponse()
            raw = result.read()
            assert result.status == expected, (method, target, result.status)
            assert raw == (server.files[path] if method == "GET" and expected == 200 else b"")
            assert result.getheader("Location") is None
        finally:
            connection.close()
    # Same-connection CONNECT parsing, tested over actual local TCP; no
    # upstream socket exists in the server. After CONNECT, allow only exact
    # local known static bytes. Wrong hosts/paths/nested CONNECT remain denied.
    inside = [
        ("GET", path, server.host, 200),
        ("GET", "/unlisted.css", server.host, 404),
        ("GET", "http://deny.invalid/style.css", "deny.invalid", 403),
        ("GET", path, "deny.invalid", 403),
        ("CONNECT", server.host, server.host, 403),
    ]
    for method, target, host, expected in inside:
        with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as connection:
            connection.sendall(f"CONNECT {server.host} HTTP/1.1\r\nHost: {server.host}\r\n\r\n".encode())
            accepted = b""
            while not accepted.endswith(b"\r\n\r\n"):
                chunk = connection.recv(1)
                assert chunk and len(accepted) < 512, accepted
                accepted += chunk
            assert accepted == b"HTTP/1.1 200 Connection Established\r\n\r\n", accepted
            connection.sendall(f"{method} {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode())
            result = http.client.HTTPResponse(connection)
            result.begin()
            assert result.status == expected, (method, target, result.status)
            raw = result.read()
            assert raw == (server.files[path] if expected == 200 else b"")
            assert result.getheader("Location") is None
    print("Closed origin/proxy canaries PASS", len(checks)+len(inside), flush=True)


def verify_http_bytes(server):
    for path, expected in sorted(server.files.items()):
        connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=5)
        try:
            connection.request("GET", server.origin+path, headers={"Host": server.host})
            response = connection.getresponse()
            assert response.status == 200 and response.read() == expected, path
            assert response.getheader("Content-Type") == MIME[Path(path).suffix], path
            assert response.getheader("Location") is None
        finally:
            connection.close()
    print("Exact closed HTTP asset bytes PASS", len(server.files), flush=True)


def normalized(s):
    return re.sub(r"[^a-z0-9]+", " ", s.lower()).strip()


def contains(text, phrase):
    return normalized(phrase) in normalized(text)


def ocr(path):
    raw = cmd("tesseract", path, "stdout", "-l", "eng", "--psm", "11", "tsv", stderr=sp.DEVNULL)
    words = []
    lines = {}
    for x in csv.DictReader(io.StringIO(raw), delimiter="\t"):
        word = (x.get("text") or "").strip()
        if not word or float(x["conf"]) < 35:
            continue
        item = {"text": word, "x": int(x["left"]), "y": int(x["top"]),
                "w": int(x["width"]), "h": int(x["height"]), "confidence": float(x["conf"])}
        words.append(item)
        key = tuple(x[k] for k in ("page_num", "block_num", "par_num", "line_num"))
        lines.setdefault(key, []).append(item)
    line_items = [{"text": " ".join(w["text"] for w in v), "x": min(w["x"] for w in v),
                   "y": min(w["y"] for w in v)} for v in lines.values()]
    return {"text": "\n".join(l["text"] for l in line_items), "lines": line_items, "words": words}


def center_of_word(frame, word, preferred=None):
    matches = [w for w in frame["words"] if normalized(w["text"]) == normalized(word)]
    if preferred is not None:
        # Find the actual rendered text closest to independent reference
        # control geometry; no click on an invisible or synthetic element.
        matches.sort(key=lambda w: ((w["x"] + w["w"]/2 - preferred[0])**2
                                    + (w["y"] + w["h"]/2 - preferred[1])**2))
    assert matches, f"visible OCR target {word!r} not found"
    if preferred is not None:
        w = matches[0]
        assert w["y"] < 220 and abs(w["x"] + w["w"]/2 - preferred[0]) < 170, (word, w, preferred)
    w = matches[0]
    return (int(w["x"] + w["w"]/2), int(w["y"] + w["h"]/2))


def movement(before, after):
    """OCR text-independent movement: match distinct complete visible lines."""
    from collections import Counter
    aa = {normalized(x["text"]): x for x in before["lines"] if len(normalized(x["text"])) >= 12}
    bb = {normalized(x["text"]): x for x in after["lines"] if len(normalized(x["text"])) >= 12}
    ac = Counter(normalized(x["text"]) for x in before["lines"])
    bc = Counter(normalized(x["text"]) for x in after["lines"])
    shifts = sorted(a["y"] - bb[k]["y"] for k, a in aa.items()
                    if k in bb and ac[k] == bc[k] == 1 and abs(a["x"] - bb[k]["x"]) < 30
                    and 60 < a["y"] - bb[k]["y"] <= HEIGHT)
    # Require two separate lines with mutually agreeing vertical displacement;
    # no positive result from mere redraw/blank image/different text.
    groups = [[v for v in shifts if abs(v - s) <= 8] for s in shifts]
    best = max(groups, key=len, default=[])
    return {"shifts": shifts, "agreed": best, "delta": sum(best)/len(best) if len(best) >= 2 else None}


def save_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")


def window_id(title):
    result = cmd("xwininfo", "-root", "-tree")
    match = re.search(r'(0x[0-9a-f]+) "' + title + r'[^"]*"', result)
    assert match, result
    return match[1]


def actual_chrome(binary, url, app, target, out):
    from playwright.sync_api import sync_playwright
    report = {"app": app, "pages": {}, "console": [], "page_errors": [], "external_blocked": []}
    with sync_playwright() as play:
        browser = play.chromium.launch(executable_path=str(binary), headless=False, args=[
            "--proxy-server=" + target, "--proxy-bypass-list=<-loopback>",
            "--disable-background-networking", "--disable-component-update",
            "--disable-sync", "--disable-quic", "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            "--no-first-run", "--no-default-browser-check",
            "--no-pings", "--dns-prefetch-disable",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1", "--lang=en-US", "--window-position=0,0",
            "--window-size=1180,780"])
        try:
            report["version"] = browser.version
            context = browser.new_context(viewport={"width": WIDTH, "height": HEIGHT},
                                          device_scale_factor=1, locale="en-US", service_workers="block")
            def route(r):
                u = urlsplit(r.request.url)
                if u.scheme == "http" and u.netloc == urlsplit(target).netloc:
                    return r.continue_()
                report["external_blocked"].append(r.request.url)
                r.abort("blockedbyclient")
            context.route("**/*", route)
            page = context.new_page()
            page.on("console", lambda m: report["console"].append({"type": m.type, "text": m.text}))
            page.on("pageerror", lambda e: report["page_errors"].append(str(e)))
            page.goto(url, wait_until="load", timeout=45000)
            page.locator("#navbar-dropdown-toggle").wait_for(state="attached", timeout=45000)
            # Actual visible label, not the hidden benchmark input.click().
            menu = page.locator('label[for="navbar-dropdown-toggle"]')
            def capture(name, section=None):
                # Wait for exact route's actual rendered landmark (not DOM
                # mere membership) then capture headful browser page pixels.
                if section:
                    loc = page.get_by_text(LANDMARKS[section][0], exact=True).first
                    loc.wait_for(state="visible", timeout=10000)
                page.wait_for_timeout(500)
                screenshot = out / ("chrome-" + name + ".png")
                page.screenshot(path=str(screenshot), timeout=20000, animations="allow")
                frame = ocr(screenshot)
                value = {"url": page.url, "ocr": frame, "body": page.locator("body").inner_text()[:1200],
                         "scroll": page.evaluate("""() => ({window:scrollY, root:document.scrollingElement.scrollTop,
                            containers:[...document.querySelectorAll('*')].filter(e=>e.scrollTop>0).map(e=>({tag:e.tagName,id:e.id,top:e.scrollTop})).slice(0,12)})"""),
                         "menu": menu.bounding_box(),
                         "checked": page.locator("#navbar-dropdown-toggle").is_checked(),
                         "us": page.locator("#navbar-navlist-us-link").bounding_box()}
                report["pages"][name] = value
                save_json(out/"chrome.json", report)
                if section:
                    assert contains(frame["text"], LANDMARKS[section][0]), ("reference OCR", section, frame["text"])
                return value
            try:
                first = capture("home", "home")
                # Dismiss cookie toast only through actual visible input if it
                # covers the reading area. Upstream titles/labels are exact.
                cancel = page.get_by_role("button", name="Cancel", exact=True)
                if cancel.count() and cancel.first.is_visible():
                    box = cancel.first.bounding_box()
                    page.mouse.click(box["x"] + box["width"]/2, box["y"] + box["height"]/2)
                    report["dismissed_cookie"] = True
                    first = capture("reading-home", "home")
                else:
                    report["dismissed_cookie"] = False
                page.mouse.move(WIDTH/2, HEIGHT*0.72)
                page.mouse.wheel(0, 320)
                page.wait_for_timeout(750)
                scroll = capture("scroll")
                delta = max(scroll["scroll"]["root"], scroll["scroll"]["window"],
                            *[e["top"] for e in scroll["scroll"]["containers"]], 0)
                assert delta >= 100, ("reference did not scroll", scroll["scroll"])
                report["scroll_delta"] = delta
                report["reading_shift"] = movement(first["ocr"], scroll["ocr"])
                page.mouse.wheel(0, -320)
                page.wait_for_timeout(600)
                restored = capture("scroll-back", "home")
                assert max(restored["scroll"]["root"], restored["scroll"]["window"],
                           *[e["top"] for e in restored["scroll"]["containers"]], 0) < 20
                menu_box = restored["menu"]; assert menu_box
                page.mouse.click(menu_box["x"]+menu_box["width"]/2, menu_box["y"]+menu_box["height"]/2)
                opened = capture("menu")
                assert opened["checked"], "reference dropdown did not open via physical label click"
                more = page.locator("#navbar-navlist-health-link")
                assert more.is_visible(), "reference dropdown content not visible"
                assert any(normalized(w["text"])=="health" and w["y"]<260 for w in opened["ocr"]["words"]), "reference dropdown OCR unconfirmed"
                # Close menu, then visit actual first-level US link.
                page.mouse.click(menu_box["x"]+menu_box["width"]/2, menu_box["y"]+menu_box["height"]/2)
                closed = capture("menu-closed")
                assert not closed["checked"]
                link = closed["us"]; assert link
                page.mouse.click(link["x"]+link["width"]/2, link["y"]+link["height"]/2)
                page.wait_for_url("**#/us", timeout=15000)
                section = capture("us", "us")
                assert contains(section["body"], LANDMARKS["us"][1])
                # Read actual visible story text (if first headline is below fold,
                # real wheel scroll until reference OCR sees it).
                for step in range(1, 5):
                    if contains(section["ocr"]["text"], LANDMARKS["us"][1]):
                        break
                    page.mouse.move(WIDTH/2, HEIGHT*0.72); page.mouse.wheel(0, 320)
                    section = capture(f"us-story-{step}")
                assert contains(section["ocr"]["text"], LANDMARKS["us"][1]), ("reference story OCR", section["ocr"]["text"])
                xid = window_id("The Daily Broadcast.*(?:Chrome|Chromium)")
                cmd("xdotool", "windowfocus", "--sync", xid)
                cmd("xdotool", "key", "alt+Left")
                page.wait_for_url(first["url"], timeout=15000)
                capture("back", "home")
                report["passed"] = True
            except Exception as e:
                report["error"] = repr(e)
                report["passed"] = False
                try:
                    page.screenshot(path=str(out/"chrome-failure.png"), timeout=5000)
                except Exception:
                    pass
            finally:
                save_json(out/"chrome.json", report)
                context.close()
        finally:
            browser.close()
    return report


def actual_native(binary, url, app, target, out, reference):
    from PIL import Image, ImageChops, ImageStat
    profile = (out/"native-profile").resolve()
    profile.mkdir()
    (profile/"proxy.txt").write_text("# rENDER proxy v1\n" + target + "\n")
    env = {**os.environ, "RENDER_PROFILE_DIR": str(profile), "RENDER_DEBUG_FRAME": "1",
           "WINIT_X11_SCALE_FACTOR": "1", "LANG": "en_US.UTF-8"}
    report = {"app": app, "pages": {}, "passed": False}
    with (out/"native.log").open("w") as log:
        process = sp.Popen([str(binary), url], env=env, stdout=log, stderr=sp.STDOUT)
        try:
            deadline = time.monotonic() + 45
            xid = None
            shot = None
            while time.monotonic() < deadline:
                assert process.poll() is None, f"native exited {process.returncode}"
                try:
                    xid = window_id(".*rENDER")
                    break
                except AssertionError:
                    time.sleep(.5)
            assert xid, "native browser window not found"
            assert "saved HTTP proxy applied" in (out/"native.log").read_text(errors="replace"), "native explicit proxy not confirmed"
            cmd("xdotool", "windowmove", xid, 0, 0)
            cmd("xdotool", "windowsize", xid, WIDTH, HEIGHT+CHROME_HEIGHT)
            cmd("xdotool", "windowfocus", "--sync", xid)
            def shot(name):
                path = out / ("native-" + name + ".png")
                cmd("import", "-window", xid, "-depth", "8", path)
                img = Image.open(path).convert("RGB")
                assert img.size == (WIDTH, HEIGHT+CHROME_HEIGHT), img.size
                content = out / ("native-" + name + "-content.png")
                img.crop((0,CHROME_HEIGHT,WIDTH,HEIGHT+CHROME_HEIGHT)).save(content)
                return ocr(content)
            def capture(name, phrase=None, timeout=20):
                start = time.monotonic()
                while True:
                    assert process.poll() is None, f"native exited {process.returncode}"
                    frame = shot(name)
                    if not phrase or contains(frame["text"], phrase):
                        break
                    if time.monotonic()-start > timeout:
                        break
                    time.sleep(.45)
                report["pages"][name] = frame
                save_json(out/"native.json", report)
                if phrase:
                    assert contains(frame["text"], phrase), ("native OCR landmark", phrase, frame["text"])
                return frame
            def click(x, y):
                cmd("xdotool", "mousemove", "--window", xid, x, y+CHROME_HEIGHT)
                cmd("xdotool", "click", 1)
            def wheel(button):
                cmd("xdotool", "mousemove", "--window", xid, WIDTH//2, CHROME_HEIGHT+int(HEIGHT*.72))
                cmd("xdotool", "click", "--repeat", 8, "--delay", 60, button)
            def address():
                # Actual address-field shortcut/copy; no navigation or injected state.
                cmd("xdotool", "key", "ctrl+l", "ctrl+c")
                value = cmd("xclip", "-selection", "clipboard", "-o")
                cmd("xdotool", "key", "Escape")
                return value
            def visual_compare(name, phrase):
                frame = report["pages"][name]
                ref_frame = reference["pages"][name]["ocr"]
                a = [l for l in frame["lines"] if contains(l["text"], phrase)]
                b = [l for l in ref_frame["lines"] if contains(l["text"], phrase)]
                assert a and b, ("frame landmark OCR uncertainty", name, phrase)
                native_img = Image.open(out/("native-"+name+"-content.png")).convert("RGB")
                chrome_img = Image.open(out/("chrome-"+name+".png")).convert("RGB")
                assert native_img.size == chrome_img.size == (WIDTH,HEIGHT)
                def mean_diff(x,y):
                    return sum(ImageStat.Stat(ImageChops.difference(x,y)).mean)/(3*255)
                result = {"raw_rgb_mean_abs":mean_diff(native_img,chrome_img),
                          "coarse_rgb_mean_abs":mean_diff(native_img.resize((64,36)),chrome_img.resize((64,36))),
                          "landmark_native":a[0],"landmark_chrome":b[0],
                          "dx":abs(a[0]["x"]-b[0]["x"]),"dy":abs(a[0]["y"]-b[0]["y"])}
                report.setdefault("visual",{})[name] = result
                save_json(out/"native.json",report)
                # Predeclared broad visual compatibility threshold, not pixel
                # parity: readable landmark placement + coarse scene similarity.
                assert result["dx"]<=80 and result["dy"]<=80 and result["coarse_rgb_mean_abs"]<=.12, ("visual mismatch",name,result)
            first = capture("home", LANDMARKS["home"][0], timeout=90)
            assert reference.get("passed"), "independent Chrome trajectory unverified; native initial frame only"
            report["start_address"] = address()
            assert report["start_address"] == reference["pages"]["home"]["url"], report["start_address"]
            if reference.get("dismissed_cookie"):
                cancel = center_of_word(first, "Cancel")
                click(*cancel); time.sleep(.5)
                first = capture("reading-home", LANDMARKS["home"][0])
            visual_compare("reading-home" if reference.get("dismissed_cookie") else "home", LANDMARKS["home"][0])
            wheel(5); time.sleep(.9)
            scroll = capture("scroll")
            shift = movement(first, scroll)
            report["scroll_movement"] = shift
            if shift["delta"] is None:
                # Alternative independent evidence from actual physical pixels:
                # compare vertically translated nonuniform content patches.
                initial_name = "reading-home" if reference.get("dismissed_cookie") else "home"
                initial_img = Image.open(out/("native-"+initial_name+"-content.png")).convert("L")
                after_img = Image.open(out/"native-scroll-content.png").convert("L")
                scores = []
                for delta in range(max(64,int(reference["scroll_delta"])-80),min(420,int(reference["scroll_delta"])+80)+1,4):
                    y0,y1 = 170, min(HEIGHT-delta-12, 500)
                    if y1-y0<100:
                        continue
                    orig=initial_img.crop((20,y0+delta,WIDTH-30,y1+delta))
                    moved=after_img.crop((20,y0,WIDTH-30,y1))
                    same=initial_img.crop((20,y0,WIDTH-30,y1))
                    if min(ImageStat.Stat(orig).stddev[0],ImageStat.Stat(moved).stddev[0])<20:
                        continue
                    residual=ImageStat.Stat(ImageChops.difference(orig,moved)).mean[0]/255
                    zero=ImageStat.Stat(ImageChops.difference(same,moved)).mean[0]/255
                    scores.append((residual,delta,zero))
                best=min(scores,default=None)
                report["scroll_pixels"]={"best":best,"candidates":len(scores)}
                assert best and best[0]<=.12 and best[2]-best[0]>=.02, ("native scroll movement unconfirmed",shift,best)
                shift["delta"]=best[1]
            assert abs(shift["delta"] - reference["scroll_delta"]) <= 80, ("native scroll mismatch", shift, reference["scroll_delta"])
            wheel(4); time.sleep(.9)
            restored = capture("scroll-back", LANDMARKS["home"][0])
            # Return actual visible landmark to near original screen location.
            restore_y = [l["y"] for l in restored["lines"] if contains(l["text"], LANDMARKS["home"][0])]
            initial_y = [l["y"] for l in first["lines"] if contains(l["text"], LANDMARKS["home"][0])]
            assert restore_y and initial_y and abs(restore_y[0]-initial_y[0]) <= 30, ("scroll restore", restore_y, initial_y)
            def ref_center(name, target_name):
                b = reference["pages"][name][target_name]
                return b["x"]+b["width"]/2,b["y"]+b["height"]/2
            more = center_of_word(restored, "More", ref_center("scroll-back","menu"))
            click(*more); time.sleep(.7)
            opened = capture("menu", "Health")
            # Health must have become visible, not merely present under fold.
            # OCR word near nav area at a distinct position helps disambiguate.
            assert any(normalized(w["text"])=="health" and w["y"]<260 for w in opened["words"])
            click(*more); time.sleep(.7)
            closed = capture("menu-closed")
            assert not any(normalized(w["text"])=="health" and w["y"]<260 for w in closed["words"]), "native menu did not close"
            us = center_of_word(closed, "US", ref_center("menu-closed","us"))
            click(*us)
            section = capture("us", LANDMARKS["us"][0], timeout=60)
            visual_compare("us",LANDMARKS["us"][0])
            report["us_address"] = address()
            assert report["us_address"].endswith("#/us"), report["us_address"]
            for step in range(1,5):
                if contains(section["text"],LANDMARKS["us"][1]):
                    break
                wheel(5); time.sleep(.8)
                section=capture(f"us-story-{step}")
            assert contains(section["text"],LANDMARKS["us"][1]), ("native visible story OCR unconfirmed",section["text"])
            # Real native toolbar Back, exact Linux shell coordinates at DPR1.
            cmd("xdotool", "mousemove", "--window", xid, 28, 69)
            cmd("xdotool", "click", 1)
            capture("back", LANDMARKS["home"][0], timeout=60)
            visual_compare("back",LANDMARKS["home"][0])
            report["back_address"] = address()
            assert report["back_address"] == reference["pages"]["back"]["url"], report["back_address"]
            report["passed"] = True
        except Exception as e:
            report["error"] = repr(e)
            if xid and shot:
                try:
                    shot("failure")
                except Exception:
                    pass
        finally:
            process.terminate()
            try: process.wait(timeout=10)
            except sp.TimeoutExpired:
                process.kill(); process.wait(timeout=10)
            save_json(out/"native.json", report)
            shutil.rmtree(profile)
    return report


def headless_diagnostic(binary, url, target, out):
    # Separate read-only diagnostic; never substituted for visible interaction.
    args = [str(binary), "--url", url, "--proxy", target, "--width", str(WIDTH), "--height", str(HEIGHT),
            "--wait-ms", "45000", "--dump-dom", str(out/"headless-dom.html"),
            "--out", str(out/"headless.png"), "--print-health"]
    with (out/"headless.log").open("w") as log:
        try:
            p = sp.run(args, stdout=log, stderr=sp.STDOUT, timeout=75, check=False)
            return {"exit": p.returncode, "argv": args[1:]}
        except sp.TimeoutExpired:
            return {"timeout": True, "argv": args[1:]}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--upstream", type=Path)
    parser.add_argument("--native", type=Path)
    parser.add_argument("--headless", type=Path)
    parser.add_argument("--chrome", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--self-test", action="store_true")
    a = parser.parse_args()
    if a.self_test:
        # Control only for the closed server and visual displacement checker,
        # clearly not an upstream application substitute.
        assert gitblob(b"test\n") == "9daeafb9864cf43055ae93beb0afd6c7d144bfa4"
        files = {"/control.css": b"body{}"}
    else:
        assert all((a.upstream, a.native, a.headless, a.chrome, a.output))
        files = verify_exports(a.upstream)
        a.output.mkdir(parents=True, exist_ok=False)
        shutil.copyfile(a.upstream/"LICENSE", a.output/"Speedometer-LICENSE")
    server = ClosedHTTP(files)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        canary(server)
        verify_http_bytes(server)
        if a.self_test:
            f = {"lines":[{"text":"distinct visible first line","x":10,"y":500},
                          {"text":"distinct visible next line","x":10,"y":550}]}
            g = {"lines":[{"text":"distinct visible first line","x":11,"y":201},
                          {"text":"distinct visible next line","x":11,"y":250}]}
            assert movement(f,g)["delta"] == 299.5
            assert movement(f,f)["delta"] is None
            print("Pure local control PASS")
            return
        results = {}
        for app, fragment in APPS.items():
            out = a.output/app
            out.mkdir()
            url = f"{server.origin}/{app}/dist/index.html{fragment}"
            try:
                chrome = actual_chrome(a.chrome.resolve(), url, app, server.origin, out)
            except Exception as e:
                chrome = {"passed":False,"error":repr(e)}
                save_json(out/"chrome-launch-failure.json",chrome)
            native = actual_native(a.native.resolve(), url, app, server.origin, out, chrome)
            diagnostic = headless_diagnostic(a.headless.resolve(), url, server.origin, out) if not native["passed"] else None
            results[app] = {"chrome_passed": chrome["passed"], "native_passed": native["passed"],
                            "native_error":native.get("error"),"chrome_error":chrome.get("error"),"headless":diagnostic}
            save_json(a.output/"report.json", results)
            print(app, results[app], flush=True)
        if not all(r["chrome_passed"] and r["native_passed"] for r in results.values()):
            raise SystemExit("Visible journey compatibility NOT established (raw diagnostics retained)")
    finally:
        server.shutdown(); server.server_close(); thread.join(timeout=5)
        if not a.self_test:
            save_json(a.output/"requests.json", server.events)


if __name__ == "__main__":
    main()
