"""Neutral actual-browser A/B probe for exact conic gradient clip interiors.

Both release binaries come from reviewed sibling worktrees on the same host.
No live site, captured page, credentials, dependencies or external HTTP calls.
Headless internal elapsed time is distinct from process/PNG I/O time, and
raster profilers run only in separately labeled diagnostic invocations.
"""
import argparse
import hashlib
import http.server
import json
import math
import os
from pathlib import Path
import statistics
import struct
import subprocess
import tempfile
import threading
import time
import zlib

WIDTH, HEIGHT = 1180, 780
SAMPLES = 5


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def document(body, extra_css):
    return ("<!doctype html><html><head><meta charset='utf-8'><style>"
            "html,body{margin:0;background:#fff;color:#172b4b;font:16px sans-serif}"
            "*{box-sizing:border-box}#fixture{position:relative;width:100%;min-height:1250px}"
            ".panel{position:relative;width:100%;height:680px}.layer{position:absolute;top:0;left:0;width:100%;height:100%}"
            ".card{margin:12px 20px;padding:18px;height:96px;background:#e5edf8}"
            + extra_css + "</style></head><body><main id='fixture'>" + body + "</main></body></html>").encode()


def linear_pages():
    layers = "".join(f"<div class='layer' id='layer{i}' style='background:rgba({13*i+17},{23*i+31},{27*i+7},{(21*i+80)/255:.7f})'></div>" for i in range(8))
    cards = "".join(f"<article class='card' id='card{i}'>Neutral feed item {i}</article>" for i in range(9))
    layered = document("<section class='panel' id='stack'>" + layers + "<div id='overlay' style='position:absolute;top:42px;left:36px;width:210px;height:240px;background:rgba(16,207,143,.68)'></div></section>" + cards, "")
    mixed = document("<section id='mixed'><article id='rounded'><div id='offscreen'><div id='translucent'>Alpha control</div><img id='picture' src='/tiny.png' width='112' height='112'></div><div id='shade'>Rounded fractional clip and text</div></article></section>" + cards,
                     "#mixed{height:660px;padding:18.5px;background:#b9cbe0}#rounded{position:relative;width:90%;height:560px;overflow:hidden;border-radius:23.5px;background:rgba(31,102,220,.45)}#offscreen{opacity:.62;position:absolute;left:14.25px;top:23.5px;width:84%;height:75%;background:rgba(222,80,29,.61);transform:translate(2.5px,3.75px)}#translucent{margin:10.5px;padding:13px;background:rgba(10,183,99,.4)}#shade{position:absolute;left:185.5px;top:290px;width:70%;height:180px;background:linear-gradient(90deg,rgba(25,90,170,.4),rgba(190,20,80,.72));border-radius:18px;padding:23px}#picture{margin:8px}")
    opaque = document("<section class='panel' id='opaque'><div class='layer' style='background:#3264bb'></div><div style='position:absolute;left:38px;top:130px;width:400px;height:260px;background:#e2b239'></div></section>" + cards, "")
    return {"layered": layered, "mixed": mixed, "opaque": opaque}


def conic_document(body: str, css: str) -> bytes:
    cards = "".join(f"<article class='card' id='feed{i}'>Neutral panel {i}</article>" for i in range(9))
    return (
        "<!doctype html><html><head><meta charset='utf-8'><style>"
        "html,body{margin:0;background:#f8fafc;color:#20304b;font:16px sans-serif}"
        "*{box-sizing:border-box}main{position:relative;min-height:1450px}"
        ".panel{position:relative;width:100%;height:650px}"
        ".card{margin:12px 20px;padding:18px;height:96px;background:#e4edf4}"
        + css
        + "</style></head><body><main id='root'>"
        + body
        + cards
        + "</main></body></html>"
    ).encode("utf-8")


def conic_pages() -> dict[str, bytes]:
    panel = "<section class='panel' id='gradient'></section>"
    short = conic_document(panel, "#gradient{background:conic-gradient(#284eaf,#98d6e1 50%,#284eaf)}")
    long_stops = ",".join(
        f"rgba({(i*31+19)%256},{(i*47+59)%256},{(i*67+11)%256},1) {i*100/63:.8f}%"
        for i in range(64)
    )
    long = conic_document(panel, "#gradient{background:conic-gradient(from 0deg," + long_stops + ")}")
    repeating = conic_document(
        panel,
        "#gradient{background:repeating-conic-gradient(from 725deg at 37.25% 49.5%,"
        "rgba(25,100,201,.37) 0deg,rgba(211,88,31,.82) 18deg,rgba(25,100,201,.37) 33deg)}",
    )
    rounded = conic_document(
        "<section id='outer'><div id='gradient'></div></section>",
        "#outer{position:relative;width:92%;height:650px;margin:10px;overflow:hidden;"
        "border-radius:44px;background:#b6cadf}#gradient{position:absolute;left:13.5px;"
        "top:17.25px;width:94%;height:92%;border-radius:28.5px;"
        "background:conic-gradient(from 28deg at 45% 52%,rgba(20,40,180,.5),"
        "rgba(220,150,37,.9) 45%,rgba(20,40,180,.5))}",
    )
    polygon = conic_document(
        "<section id='outer'><div id='gradient'></div></section>",
        "#outer{position:relative;width:92%;height:650px;margin:10px;overflow:hidden;"
        "border-radius:31px}#gradient{width:100%;height:100%;"
        "clip-path:polygon(4% 0%,96% 3%,93% 91%,2% 100%);"
        "background:conic-gradient(from -15deg at 53% 42%,#304ba4,#7ecca0 50%,#304ba4)}",
    )
    control = conic_document(
        panel + "<div id='overlay'></div>",
        "#gradient{background:#b6cadf}#overlay{position:absolute;left:12px;top:10px;"
        "width:94%;height:510px;background:rgba(45,122,200,.55)}",
    )
    return {
        "conic_short_opaque": short,
        "conic_long_stops": long,
        "conic_repeating_alpha": repeating,
        "conic_nested_rounded": rounded,
        "conic_polygon": polygon,
        "conic_no_gradient_control": control,
    }


def effect_document(content: str, css: str = "") -> bytes:
    return ("""<!doctype html><html><head><meta charset="utf-8"><style>
*{box-sizing:border-box}
html,body{margin:0;padding:0}
body{background:#e7eef4}
.stage{position:relative;width:100%;height:960px;overflow:hidden}
.tile{position:absolute;width:64px;height:47px;border-radius:6px;background:#297cba;opacity:.83}
.chip{position:absolute;left:9px;top:8px;width:20px;height:17px;border-radius:4px;background:#c6f2d8}
.pin{position:absolute;right:8px;bottom:7px;width:13px;height:10px;background:#f5bf72}
.panel{position:absolute;width:270px;height:144px}
.panel>.tile{left:13.25px;top:16.5px}
.outer{position:absolute;width:180px;height:117px;border-radius:8px;overflow:hidden;opacity:.72;transform:rotate(-6deg);background:#d5e2e9}
.outer>.tile{left:12.5px;top:17px}
.outer>.tile.second{left:145px;top:75px}
""" + css + "</style></head><body><main class='stage'>" + content + "</main></body></html>").encode("utf-8")


def _tiles(kind: str) -> str:
    result = []
    for i in range(30):
        x, y = 22 + (i % 6) * 151, 25 + (i // 6) * 103
        hue = ["#317cca", "#a65d8c", "#52a487", "#cf794c", "#5d77a2"][i % 5]
        # Some fractional placements and clipped edges without any SVG/text.
        if i == 0:
            x = -18
        if i == 29:
            x = 900
        transform = "transform:translate(.5px,1.25px)" if i % 5 == 0 else ""
        effect = {
            "opacity": "",
            "blur": f"filter:blur({[1.75, 3.5, 5.25][i % 3]}px)",
            "shadow": f"filter:drop-shadow({[-8, 5, 9][i % 3]}px {[4,-6,7][i % 3]}px {[1.5,3.25,5][i % 3]}px #243e68a8)",
            "color": "filter:brightness(1.17) grayscale(.25) saturate(1.35)",
        }[kind]
        result.append(f"<div class='tile' style='left:{x}px;top:{y}px;background:{hue};{transform};{effect}'><i class='chip'></i><i class='pin'></i></div>")
    return "".join(result)


def _mixed_nested() -> bytes:
    result = []
    for i in range(12):
        x,y = 18 + (i % 4) * 225, 18 + (i // 4) * 177
        child = "filter:blur(3.25px) drop-shadow(5px -4px 2px #30456f99)"
        if i % 2 == 0:
            child += ";mask-image:linear-gradient(20deg,transparent,#000 30%,#000 72%,transparent);mask-size:48.5px 34.25px;mask-repeat:repeat"
        result.append(f"<div class='outer' style='left:{x}px;top:{y}px;transform:translate(.5px,1.25px) rotate(-6deg)'><div class='tile' style='{child}'><i class='chip'></i></div><div class='tile second' style='filter:drop-shadow(-6px 7px 2px #354266aa);background:#d06e80'></div></div>")
    result.append("<div class='tile' style='left:-19px;top:572px;filter:blur(7px);mask-image:radial-gradient(ellipse,#000,transparent)'></div>")
    result.append("<div class='tile' style='left:1500px;top:55px;filter:blur(8px)'></div>")
    return effect_document("".join(result))



def fixture_pages():
    pages = linear_pages()
    pages.update(conic_pages())
    pages["effects_opacity_control"] = effect_document(_tiles("opacity"))
    pages["effects_mixed_nested"] = _mixed_nested()
    return pages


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


def run(args, deadline, diagnostic=False):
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
    result = subprocess.run([str(arg) for arg in args], env=env, capture_output=True, text=True, check=False, timeout=min(45, remaining))
    elapsed = time.perf_counter_ns() - start
    if result.returncode:
        print(result.stderr, flush=True)
    require(result.returncode == 0, f"binary failed: {result.returncode}")
    return result, elapsed


def headless(binary, url, path, dpr, deadline, diagnostic=False):
    result, process_ns = run([binary, "--url", url, "--out", path, "--width", WIDTH, "--height", HEIGHT, "--dpr", dpr, "--wait-ms", 5000, "--print-health"], deadline, diagnostic)
    health = json.loads(result.stdout)
    require(not health["timed_out"] and health["ready_state"] == "complete", "real page did not settle")
    require(health["surface"] == {"width": WIDTH*dpr, "height": HEIGHT*dpr}, "actual surface size")
    elapsed_ms = health.pop("elapsed_ms")
    if diagnostic:
        print(result.stderr, end="", flush=True)
    return health, elapsed_ms, process_ns, path.read_bytes(), result.stderr


def distribution(samples):
    values = sorted(samples)
    return {"median": statistics.median(values), "p95": values[math.ceil(.95 * len(values))-1], "samples": len(values)}


def regression(label, baseline, candidate, floor, regressions):
    limit = baseline + max(baseline * .03, floor)
    passed = candidate <= limit
    print(f"CONIC_INTERIOR_PERF_GATE {label} baseline={baseline} candidate={candidate} limit={limit} passed={passed}")
    if not passed:
        regressions.append(label)


def paired_headless(binaries, server, work, deadline, regressions):
    for index, name in enumerate(fixture_pages()):
        for dpr in (1, 2):
            url = f"http://127.0.0.1:{server.server_port}/{name}.html"
            reference = None
            health_times = [[], []]
            process_times = [[], []]
            for sample in range(SAMPLES + 1):
                order = (0, 1) if (index + dpr + sample) % 2 == 0 else (1, 0)
                for backend in order:
                    output = work / f"{name}-{dpr}-{backend}.png"
                    health, elapsed_ms, process_ns, png, _ = headless(binaries[backend], url, output, dpr, deadline)
                    if name == "mixed":
                        require(health["images_loaded"] >= 1, "mixed fixture failed to exercise actual image")
                    if reference is None:
                        reference = health, hashlib.sha256(png).hexdigest(), decode_rgba(png)
                    require(health == reference[0], f"health or geometry changed: {name} dpr={dpr}")
                    if hashlib.sha256(png).hexdigest() != reference[1]:
                        require(decode_rgba(png) == reference[2], "decoded RGBA mismatch")
                    if sample:
                        health_times[backend].append(elapsed_ms)
                        process_times[backend].append(process_ns)
                        print(f"OPAQUE_ROW_PAGE_SAMPLE fixture={name} dpr={dpr} backend={backend} pair={sample} ready_ms={elapsed_ms} process_ns={process_ns}")
            # Independent diagnostic profiling only, not in measured sample series.
            for backend in (0, 1):
                print(f"OPAQUE_ROW_PAGE_PROFILE fixture={name} dpr={dpr} backend={backend}", flush=True)
                health, _, _, png, stderr = headless(binaries[backend], url, work / f"profile-{name}-{dpr}-{backend}.png", dpr, deadline, True)
                require(health == reference[0], "diagnostic health mismatch")
                proof_lines = [line for line in stderr.splitlines() if line.startswith("render-raster conic-interior ")]
                if backend == 0:
                    require(not proof_lines, "unexpected baseline conic proof")
                if backend == 1 and name.startswith("conic_") and name != "conic_no_gradient_control":
                    require(proof_lines, f"actual {name} page did not exercise conic")
                    eligible = proven = 0
                    for line in proof_lines:
                        values = dict(value.split("=", 1) for value in line.split()[2:])
                        require(values["eligible"] in {"true", "false"}, "invalid eligibility diagnostic")
                        amount = int(values["proven_cells"])
                        require(amount >= 0 and (values["eligible"] == "true" or amount == 0), "invalid proof diagnostic")
                        eligible += values["eligible"] == "true"
                        proven += amount
                    if name == "conic_nested_rounded":
                        require(proven > 0, "actual nested rounded conic did not prove any cells")
                    else:
                        require(proven == 0 and eligible == 0, f"unexpected proof in negative conic fixture {name}")
                    print(f"CONIC_INTERIOR_ACTIVATION fixture={name} dpr={dpr} eligible={eligible} proven_cells={proven} draws={len(proof_lines)}")
                if backend == 1 and (not name.startswith("conic_") or name == "conic_no_gradient_control"):
                    require(not proof_lines, f"non-conic control unexpectedly invoked conic path: {name}")
                if hashlib.sha256(png).hexdigest() != reference[1]:
                    require(decode_rgba(png) == reference[2], "diagnostic decoded RGBA mismatch")
                print(f"OPAQUE_ROW_PAGE_SUMMARY fixture={name} dpr={dpr} backend={backend} ready_ms={distribution(health_times[backend])} process_ns={distribution(process_times[backend])}")
            regression(f"fixture={name} dpr={dpr} stage=ready_ms",
                       statistics.median(health_times[0]), statistics.median(health_times[1]), 2, regressions)
            print(f"OPAQUE_ROW_PAGE_EXACT fixture={name} dpr={dpr} pixels={reference[2][0]*reference[2][1]} rgba_sha256={reference[2][2]} geometry={len(reference[0]['geometry'])}")


def paired_perf(binaries, work, pages, deadline, regressions):
    for index, (name, content) in enumerate(pages.items()):
        html = work / f"{name}.html"
        html.write_bytes(content)
        reference = None
        raster_times, scroll_times = [[], []], [[], []]
        for block in range(2):
            order = (0, 1) if (index + block) % 2 == 0 else (1, 0)
            for backend in order:
                result, _ = run([binaries[backend], "--fixture", html, "--iterations", 3, "--warmup", 1, "--scroll-steps", 4, "--width", WIDTH, "--height", HEIGHT], deadline)
                report = json.loads(result.stdout)
                require(report["iterations"] == 3 and report["warmup_iterations"] == 1 and report["scroll_steps"] == 4 and len(report["results"]) == 1, "render-perf sample contract")
                result_row = report["results"][0]
                output = result_row["output"]
                raster_times[backend].append(result_row["stages"]["raster"]["median"])
                scroll_times[backend].append(result_row["scroll_render"]["median"])
                if reference is None:
                    reference = output
                require(output == reference, f"paint/layout/diagnostic shape changed: {name}")
                print(f"OPAQUE_ROW_PERF_BLOCK fixture={name} block={block} backend={backend} {json.dumps(report, separators=(',', ':'))}", flush=True)
        for stage, times in (("raster_us", raster_times), ("scroll_us", scroll_times)):
            regression(f"fixture={name} stage={stage} block_median",
                       statistics.median(times[0]), statistics.median(times[1]), 50, regressions)


def main():
    parser = argparse.ArgumentParser()
    for name in ("baseline-headless", "candidate-headless", "baseline-perf", "candidate-perf", "work-dir"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    for p in (args.baseline_headless, args.candidate_headless, args.baseline_perf, args.candidate_perf, args.work_dir):
        require(p.is_absolute() and p.exists(), f"invalid absolute input {p}")
    selftest_png_decoder()
    pages = fixture_pages()
    payloads = {f"/{name}.html": ("text/html; charset=utf-8", content) for name, content in pages.items()}
    payloads["/tiny.png"] = ("image/png", tiny_png())

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            response = payloads.get(self.path)
            if response is None:
                self.send_error(404)
                return
            content_type, content = response
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(content)))
            self.end_headers()
            self.wfile.write(content)
        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="opaque-row-", dir=args.work_dir) as scratch:
            work = Path(scratch)
            deadline = time.monotonic() + 1000
            regressions = []
            paired_headless([args.baseline_headless, args.candidate_headless], server, work, deadline, regressions)
            paired_perf([args.baseline_perf, args.candidate_perf], work, pages, deadline, regressions)
            require(not regressions, f"material regression in {regressions}")
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print("CONIC_INTERIOR_REAL_PAGE_PASS twenty-two DPR/fixture exact decoded RGBA+geometry cases, 220 measured headless samples, 44 paired render-perf blocks; synthetic HTML only")


if __name__ == "__main__":
    main()
