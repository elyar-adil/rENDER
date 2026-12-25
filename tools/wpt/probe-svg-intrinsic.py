#!/usr/bin/env python3
"""Bounded generic SVG native gate: exact pinned WPT and solid-pixel controls."""
import argparse
import html.parser
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
from threading import Thread
import zlib

PIN = "c7fdee80f3f17b4e9813964916afdfd57ace863f"
CASES = [f"svg/coordinate-systems/outer-svg-intrinsic-size-{i:03}.html" for i in range(1, 6)]
REFERENCE = "css/reference/ref-filled-green-100px-square.xht"
REQUIRED = {
    "no sizing attributes set", "specified width", "modified specified width",
    "specified width and height", "specified width and modified specified height",
    "specified height", "modified specified height",
    "no specified sizing attrs (after setting & removing them)",
    "adding specified width, in presence of specified viewBox",
    "modifiying specified viewBox, in presence of specified width",
    "adding specified height, in presence of specified viewBox",
    "modifiying specified viewBox, in presence of specified height",
}
BOTH_AUTO = {
    "set a 10x8 viewBox", "modified viewBox to 50x20",
    "removing specified width, in presence of specified viewBox",
}
SIZES = {
    "b1": (44, 44), "b2": (44, 44), "b3": (44, 44), "b4": (44, 44), "b5": (44, 44),
    "w": (24, 24), "h": (24, 24), "both": (24, 24),
    "css-percent": (44, 44), "attr-percent": (44, 44),
    "aspect": (80, 20), "one-attr": (80, 20), "relative": (32, 16), "max": (36, 36),
}
# Independent Chromium 156, actual 800x600 CSS viewport at DPR 1 and 2.
# Coordinates are CSS pixels, border boxes, with the mutation read synchronously.
RATIO_ONLY_GEOMETRY = {
    "plain": [0, 0, 500, 400], "edges": [30, 423, 486, 249],
    "maxw": [0, 695, 120, 60], "maxh": [0, 755, 80, 40],
    "minw": [0, 795, 600, 300], "minh": [0, 1095, 600, 300],
    "conflict": [0, 1395, 200, 40], "borderbox": [0, 1435, 120, 66],
    "bodyratio": [0, 1501, 800, 400], "mutate": [0, 1901, 500, 400],
    "inline": [0, 2301, 500, 400], "mutation": [0, 1901, 500, 375],
}
BLUE, CONTROL = (37, 99, 235, 255), (224, 232, 240, 255)
HARNESS = re.compile(r'<script\s+src\s*=\s*["\']?/resources/testharness\.js["\']?\s*>\s*</script>')
SINK = """<script>setup({output:false});
add_completion_callback(function(tests,status) {
  var records=[];
  for(var i=0;i<tests.length;i++) {
    records.push({name:tests[i].name,status:tests[i].status,message:tests[i].message});
  }
  document.documentElement.setAttribute("data-svg-wpt-results",JSON.stringify({status:status.status,tests:records}));
});</script>"""


def require(ok, message):
    if not ok:
        raise ValueError(message)


def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    return a if pa <= pb and pa <= pc else b if pb <= pc else c


def decode_png(path):
    """Bounded PNG reader for the emitted 8-bit noninterlaced RGB/RGBA screenshots."""
    require(path.stat().st_size <= 32 * 1024 * 1024, "PNG encoded budget")
    raw = path.read_bytes()
    require(raw[:8] == b"\x89PNG\r\n\x1a\n", "PNG signature")
    pos, header, compressed, ended = 8, None, bytearray(), False
    while pos + 12 <= len(raw):
        n = struct.unpack_from(">I", raw, pos)[0]
        typ = raw[pos + 4:pos + 8]
        end = pos + 12 + n
        require(end <= len(raw), "PNG truncated chunk")
        body = raw[pos + 8:pos + 8 + n]
        require((zlib.crc32(typ + body) & 0xffffffff) == struct.unpack_from(">I", raw, end - 4)[0],
                "PNG CRC")
        if typ == b"IHDR":
            require(pos == 8 and n == 13, "PNG invalid IHDR")
            header = struct.unpack(">IIBBBBB", body)
        elif typ == b"IDAT":
            require(header is not None, "PNG IDAT before header")
            compressed.extend(body)
        elif typ == b"IEND":
            require(n == 0 and end == len(raw), "PNG invalid end")
            ended = True
            break
        pos = end
    require(ended and header is not None, "PNG incomplete")
    w, h, depth, color, compression, filtration, interlace = header
    require(1 <= w <= 4096 and 1 <= h <= 4096 and depth == 8 and color in (2, 6)
            and (compression, filtration, interlace) == (0, 0, 0), "unsupported PNG format")
    channels = 3 if color == 2 else 4
    stride = w * channels
    expected = (stride + 1) * h
    require(expected <= 64 * 1024 * 1024, "PNG decoded budget")
    inflater = zlib.decompressobj()
    data = inflater.decompress(compressed, expected + 1)
    require(len(data) == expected and inflater.eof and not inflater.unconsumed_tail
            and not inflater.unused_data, "PNG invalid scanline payload")
    rows = bytearray()
    up = bytearray(stride)
    for y in range(h):
        p = y * (stride + 1)
        kind = data[p]
        row = bytearray(data[p + 1:p + 1 + stride])
        require(kind <= 4, "PNG unsupported filter")
        if kind:
            for x in range(stride):
                left = row[x - channels] if x >= channels else 0
                above, upper_left = up[x], up[x - channels] if x >= channels else 0
                prediction = (left if kind == 1 else above if kind == 2 else
                              (left + above) // 2 if kind == 3 else paeth(left, above, upper_left))
                row[x] = (row[x] + prediction) & 255
        rows.extend(row)
        up = row
    return w, h, channels, rows


def pixel(image, x, y):
    w, h, channels, data = image
    require(0 <= x < w and 0 <= y < h, "pixel outside raster")
    index = (y * w + x) * channels
    values = tuple(data[index:index + channels])
    return values if channels == 4 else values + (255,)


def png_self_test():
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body) & 0xffffffff)
    for channels in (3, 4):
        w, h = 3, 5
        rows = [bytearray((x * 31 + y * 73) % 256 for x in range(w * channels))
                for y in range(h)]
        filtered = bytearray()
        for y, row in enumerate(rows):
            filtered.append(y)
            above = rows[y - 1] if y else bytearray(len(row))
            for x, value in enumerate(row):
                left = row[x - channels] if x >= channels else 0
                ul = above[x - channels] if x >= channels else 0
                pred = (0, left, above[x], (left + above[x]) // 2, paeth(left, above[x], ul))[y]
                filtered.append((value - pred) & 255)
        image = (b"\x89PNG\r\n\x1a\n" +
                 chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2 if channels == 3 else 6, 0, 0, 0)) +
                 chunk(b"IDAT", zlib.compress(filtered)) + chunk(b"IEND", b""))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "probe.png"
            path.write_bytes(image)
            require(decode_png(path) == (w, h, channels, bytearray().join(rows)), "all PNG filters")
            path.write_bytes(image[:-1] + bytes([image[-1] ^ 1]))
            try:
                decode_png(path)
            except ValueError:
                pass
            else:
                raise ValueError("PNG CRC self-test accepted corrupt data")
    print("PNG decoder RGB/RGBA, all five filters and CRC self-test PASS")


class HtmlObserver(html.parser.HTMLParser):
    def __init__(self, attr):
        super().__init__()
        self.attr, self.value = attr, None

    def handle_starttag(self, tag, attrs):
        if tag == "html" and self.attr in dict(attrs):
            self.value = json.loads(dict(attrs)[self.attr])


def observe(path, attr):
    parser = HtmlObserver(attr)
    parser.feed(path.read_text(encoding="utf-8"))
    return parser.value


def verify_pin(root):
    require(subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"],
                                    text=True).strip() == PIN, "wrong WPT revision")
    paths = CASES + [REFERENCE, "svg/coordinate-systems/support/simple.svg",
                     "resources/testharness.js", "resources/testharnessreport.js"]
    for p in paths:
        require((root / p).read_bytes() == subprocess.check_output(
            ["git", "-C", str(root), "show", f"{PIN}:{p}"]), f"modified WPT input: {p}")


def serve(root):
    class Handler(SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=root, **kwargs)

        def do_GET(self):
            name = self.path.split("?", 1)[0].lstrip("/")
            if name in CASES[:2]:
                data = (root / name).read_text(encoding="utf-8")
                marker = HARNESS.search(data)
                if marker is None:
                    self.send_error(400, "No official harness tag")
                    return
                body = (data[:marker.end()] + SINK + data[marker.end():]).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            else:
                super().do_GET()

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    Thread(target=server.serve_forever, daemon=True).start()
    return server


def native(binary, url, out, label, width, height, dpr, wait=10000, diagnostic_health=False):
    png, dom, log = (out / (label + suffix) for suffix in (".png", ".dom.html", ".log"))
    try:
        result = subprocess.run([
            str(binary), "--url", url, "--width", str(width), "--height", str(height),
            "--dpr", str(dpr), "--wait-ms", str(wait), "--proxy", "direct", "--print-health",
            "--out", str(png), "--dump-dom", str(dom),
        ], capture_output=True, text=True, timeout=30)
        log.write_text(result.stdout + "\n" + result.stderr, encoding="utf-8")
        require(result.returncode == 0 and png.is_file() and dom.is_file(), f"{label}: native failed")
        health = json.loads(result.stdout.strip().splitlines()[-1])
        if not diagnostic_health:
            require_native_health(health, label)
        return health, png, dom
    except subprocess.TimeoutExpired as e:
        raw = lambda value: value.encode() if isinstance(value, str) else value or b""
        log.write_bytes(raw(e.stdout) + b"\n" + raw(e.stderr))
        raise ValueError(f"{label}: native timeout") from e


def require_native_health(health, label, completed_harness=False):
    require(health["ready_state"] == "complete" and
            health["scripts_failed"] == 0 and health["scripts_threw"] == 0,
            f"{label}: incomplete native health")
    require(not health["timed_out"] or completed_harness,
            f"{label}: incomplete native idle health")


def assess_inline(gate, require_both_auto=False):
    require(gate and gate["status"] == 0, "official inline SVG testharness not completed")
    tests = gate["tests"]
    status = {test["name"]: test["status"] for test in tests}
    require(len(tests) == len(status) and set(status) == REQUIRED | BOTH_AUTO,
            "official inline SVG test population changed")
    require(all(status[name] == 0 for name in REQUIRED), "targeted official inline SVG test failed")
    require(all(status[name] in (0, 1) for name in BOTH_AUTO), "both-auto diagnostic incomplete")
    if require_both_auto:
        require(all(status[name] == 0 for name in BOTH_AUTO), "targeted both-auto official inline SVG test failed")
    return {name: status[name] for name in sorted(BOTH_AUTO)}


def inline_assessment_self_test():
    tests = [{"name": n, "status": 0} for n in sorted(REQUIRED)] + [
        {"name": n, "status": 1} for n in sorted(BOTH_AUTO)]
    require(len(assess_inline({"status": 0, "tests": tests})) == 3, "assessment self-test")
    try:
        assess_inline({"status": 0, "tests": tests}, require_both_auto=True)
    except ValueError:
        pass
    else:
        raise ValueError("both-auto gate accepted the previous three actual failures")
    require(len(assess_inline({"status": 0, "tests": [{**t, "status": 0} for t in tests]},
                              require_both_auto=True)) == 3, "complete 15-case assessment self-test")
    invalid = [
        {"status": 1, "tests": tests},
        {"status": 0, "tests": tests[:-1]},
        {"status": 0, "tests": tests + [tests[0]]},
        {"status": 0, "tests": [{**tests[0], "status": 1}] + tests[1:]},
        {"status": 0, "tests": tests[:-1] + [{**tests[-1], "status": 2}]},
    ]
    for gate in invalid:
        try:
            assess_inline(gate)
        except ValueError:
            pass
        else:
            raise ValueError("assessment self-test accepted incomplete/failed targeted results")
    health = {"ready_state": "complete", "scripts_failed": 0, "scripts_threw": 0, "timed_out": True}
    require_native_health(health, "self-test", completed_harness=True)
    for status, complete in [(health, False), ({**health, "scripts_failed": 1}, True),
                             ({**health, "scripts_threw": 1}, True),
                             ({**health, "ready_state": "loading"}, True)]:
        try:
            require_native_health(status, "self-test", completed_harness=complete)
        except ValueError:
            pass
        else:
            raise ValueError("health self-test accepted incomplete/failed observation")
    print("Official harness exact population, failure and separate idle-health self-test PASS")


def wpt_gate(binary, root, out, reports, require_both_auto=False):
    verify_pin(root)
    server = serve(root)
    try:
        origin = f"http://127.0.0.1:{server.server_port}/"
        for p in CASES + [REFERENCE]:
            label = Path(p).name
            try:
                health, png, dom = native(binary, origin + p, out, label, 800, 600, 1,
                                          diagnostic_health=True)
                result = observe(dom, "data-svg-wpt-results") if p in CASES[:2] else None
                reports[p] = {"health": health, "official": result, "png": png.name,
                              "idle_timed_out": health["timed_out"]}
            except (ValueError, OSError, KeyError) as e:
                reports[p] = {"error": str(e)}
            print("SVG WPT", p, "result", reports[p].get("official"),
                  "diagnostic", reports[p].get("error"), flush=True)
        # External object/data image cases are separate diagnostics, not a
        # claimed baseline or no-regression gate for this inline SVG change.
        ref = reports.get(REFERENCE, {})
        if "png" in ref:
            try:
                reference = decode_png(out / ref["png"])
            except (ValueError, OSError) as e:
                ref["diagnostic_error"] = str(e)
            else:
                for p in CASES[2:]:
                    item = reports[p]
                    if "png" in item:
                        try:
                            actual = decode_png(out / item["png"])
                            require(actual[:2] == reference[:2], "reftest dimensions")
                            w, h = actual[:2]
                            item["diagnostic_pixel_difference"] = sum(
                                pixel(actual, x, y) != pixel(reference, x, y)
                                for y in range(h) for x in range(w))
                        except (ValueError, OSError) as e:
                            item["diagnostic_error"] = str(e)
        inline = reports[CASES[0]]
        both_auto = assess_inline(inline.get("official"), require_both_auto=require_both_auto)
        require_native_health(inline["health"], "official 001", completed_harness=True)
        print("Official 001 targeted: " + ("15/15" if require_both_auto else "12/12") + "; both-auto:", both_auto,
              "idle timed out:", inline["idle_timed_out"], flush=True)
    finally:
        server.shutdown()
        server.server_close()


def chrome_reference(chrome, fixture, out, dpr):
    png = out / f"chrome-dpr{dpr}.png"
    dom = out / f"chrome-dpr{dpr}.dom.html"
    helper = Path(__file__).resolve().parent / "capture-svg-chrome.mjs"
    result = subprocess.run(["node", str(helper), str(chrome), fixture.as_uri(),
                             str(out / f"chrome-dpr{dpr}"), str(dpr)],
                            capture_output=True, text=True, timeout=30)
    (out / f"chrome-dpr{dpr}.log").write_text(result.stdout + "\n" + result.stderr, encoding="utf-8")
    require(result.returncode == 0 and png.is_file() and dom.is_file(), "hosted Chromium CDP screenshot failed")
    report = observe(dom, "data-svg-controls")
    require(report and report["dpr"] == dpr, "Chromium missing actual viewport/DPR")
    width, height = report["width"], report["height"]
    require((width, height) == (800, 600), "Chromium fixture viewport")
    image = decode_png(png)
    require(image[:2] == (width * dpr, height * dpr), "Chromium screenshot viewport/DPR differs")
    return report, image


def controls_gate(binary, chrome, fixture, out, reports):
    version = subprocess.check_output([str(chrome), "--version"], text=True, timeout=10).strip()
    require("Chrome" in version or "Chromium" in version, "hosted Chromium executable required")
    reports["chrome_version"] = version
    for dpr in (1, 2):
        reference, chrome_image = chrome_reference(chrome, fixture, out, dpr)
        width, height = reference["width"], reference["height"]
        health, png, _ = native(binary, fixture.as_uri(), out, f"native-dpr{dpr}",
                                width, height, dpr, wait=1500)
        require(health["viewport"] == {"width": width, "height": height, "dpr": dpr},
                "native actual viewport/DPR differs")
        actual = decode_png(png)
        require(actual[:2] == chrome_image[:2], "native screenshot dimensions differ")
        records = [e for e in health["geometry"] if e["id"] in SIZES]
        r = {e["id"]: [e["x"], e["y"], e["width"], e["height"]] for e in records}
        c = reference["geometry"]
        require(len(records) == len(r) and set(r) == set(c) == set(SIZES),
                "missing or ambiguous geometry identifiers")
        samples = {}
        reports[f"dpr{dpr}"] = {"viewport": [width, height], "native_geometry": r,
                               "chrome_geometry": c, "solid_samples": samples}
        for name, size in SIZES.items():
            require(all(math.isfinite(v) for v in r[name] + c[name]), "nonfinite geometry")
            require(tuple(c[name][2:]) == size, f"Chrome {name} unexpected independent geometry")
            require(all(abs(x - y) <= 0.01 for x, y in zip(r[name], c[name])),
                    f"DPR {dpr} {name} geometry native={r[name]} Chrome={c[name]}")
            x, y, w, h = c[name]
            if name in ("b1", "b2", "b3"):
                css_x, css_y, expected = x + 2, y + 2, CONTROL
            elif not name.startswith("b") or name == "both":
                css_x, css_y, expected = x + w / 2, y + h / 2, BLUE
            else:
                continue
            px, py = int(css_x * dpr), int(css_y * dpr)
            native_pixel, chrome_pixel = pixel(actual, px, py), pixel(chrome_image, px, py)
            samples[name] = {"point": [px, py], "native": native_pixel, "chrome": chrome_pixel}
            require(native_pixel == chrome_pixel == expected, f"DPR {dpr} {name} solid pixel")
        print(f"Generic SVG controls DPR{dpr}: {len(SIZES)} geometry matches, "
              f"{len(samples)} solid pixel matches", flush=True)


def ratio_only_gate(binary, chrome, fixture, out, reports):
    out.mkdir()
    for dpr in (1, 2):
        reference, chrome_image = chrome_reference(chrome, fixture, out, dpr)
        health, png, dom = native(binary, fixture.as_uri(), out, f"native-dpr{dpr}",
                                  800, 600, dpr, wait=1500)
        actual_image = decode_png(png)
        actual = observe(dom, "data-svg-controls")
        require(health["viewport"] == {"width": 800, "height": 600, "dpr": dpr},
                "ratio-only native actual viewport/DPR differs")
        require(actual and (actual["width"], actual["height"], actual["dpr"]) == (800, 600, dpr),
                "ratio-only native DOM viewport/DPR differs")
        require(actual_image[:2] == chrome_image[:2] == (800 * dpr, 600 * dpr),
                "ratio-only native screenshot dimensions differ")
        native_geometry, chrome_geometry = actual["geometry"], reference["geometry"]
        reports[f"dpr{dpr}"] = {"native_geometry": native_geometry, "chrome_geometry": chrome_geometry}
        require(set(native_geometry) == set(chrome_geometry) == set(RATIO_ONLY_GEOMETRY),
                "ratio-only missing or ambiguous geometry identifiers")
        for name, expected in RATIO_ONLY_GEOMETRY.items():
            r, c = native_geometry[name], chrome_geometry[name]
            require(len(r) == len(c) == 4 and all(math.isfinite(v) for v in r+c),
                    f"ratio-only {name}: invalid geometry")
            require(all(abs(x-y) <= 0.01 for x,y in zip(c, expected)),
                    f"DPR{dpr} ratio-only {name}: changed independent Chrome geometry {c}")
            require(all(abs(x-y) <= 0.01 for x,y in zip(r,c)),
                    f"DPR{dpr} ratio-only {name}: native={r} Chrome={c}")
        # The native DOM recorded the synchronous geometry before and after
        # mutation; the final independently reported native paint geometry
        # must agree with the new dimensions, not the old cached box.
        rendered = [e for e in health["geometry"] if e["id"] == "mutate"]
        require(len(rendered) == 1, "ratio-only final native rendered mutation missing")
        final = [rendered[0][key] for key in ("x", "y", "width", "height")]
        require(all(abs(x-y) <= 0.01 for x,y in zip(final, chrome_geometry["mutation"])),
                f"ratio-only stale native rendered mutation {final}")
        reports[f"dpr{dpr}"]["native_final_rendered_mutation"] = final
        print(f"Generic ratio-only SVG DPR{dpr}: 12 geometry matches, final rendered mutation matches",
              flush=True)


def main():
    if sys.argv[1:] == ["--self-test"]:
        png_self_test()
        inline_assessment_self_test()
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--suite", type=Path, required=True)
    parser.add_argument("--chrome", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--require-both-auto", action="store_true",
                        help="require all 15 original inline SVG assertions")
    args = parser.parse_args()
    root, out, binary, chrome = (p.resolve() for p in (args.suite, args.out, args.binary, args.chrome))
    out.mkdir(parents=True, exist_ok=False)
    reports = {"scope": "generic inline SVG; external cases diagnostic only", "wpt": {},
               "controls": {}, "ratio_only_controls": {}}
    errors = []
    try:
        png_self_test()
        inline_assessment_self_test()
        try:
            controls_gate(binary, chrome, Path(__file__).resolve().parent / "fixtures/svg-intrinsic-controls.html",
                          out, reports["controls"])
        except (ValueError, OSError, KeyError, subprocess.SubprocessError) as e:
            errors.append(f"controls: {e}")
        if args.require_both_auto:
            try:
                ratio_only_gate(binary, chrome, Path(__file__).resolve().parent / "fixtures/svg-ratio-only-controls.html",
                                out / "ratio-only", reports["ratio_only_controls"])
            except (ValueError, OSError, KeyError, subprocess.SubprocessError) as e:
                errors.append(f"ratio-only controls: {e}")
        try:
            wpt_gate(binary, root, out, reports["wpt"], require_both_auto=args.require_both_auto)
        except (ValueError, OSError, KeyError, subprocess.SubprocessError) as e:
            errors.append(f"official WPT: {e}")
    finally:
        reports["errors"] = errors
        (out / "summary.json").write_text(json.dumps(reports, indent=2), encoding="utf-8")
    if errors:
        raise SystemExit("\n".join(errors))


if __name__ == "__main__":
    main()
