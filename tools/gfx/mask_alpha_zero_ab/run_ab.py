"""Paired actual production release mask-alpha-zero A/B; neutral synthetic pages only."""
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
SAMPLES = 7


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


def decode_rgba(data, sample_coords=()):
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
    result = (width, height, hashlib.sha256(output).hexdigest())
    if sample_coords:
        return result, [tuple(output[(y*width+x)*4:(y*width+x)*4+4])
                        for x, y in sample_coords]
    return result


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



from fixtures import fixture_pages

POSITIVE = "effects_mask_sparse_valid"
REGRESSION_LIMIT = 1.03
POSITIVE_RATIO = 0.8
WARM_BLOCKS = 2
MALFORMED_MASK = "effects_mask_sparse"
VALID_MASK = "effects_mask_sparse_valid"
EXPECTED_MASK_HASHES = {
    MALFORMED_MASK: "0525dfda2f64b68380830d09217bddb25568bf0f4299a5f7ad8f34f4326d2670",
    VALID_MASK: "c82d92464a7214613b130c054a5d61602327e47f13c861f57e6a6c395e6edae3",
}


def ratio(candidate, baseline):
    require(baseline > 0, "zero baseline timing or memory")
    return candidate / baseline


def duration_ms(value):
    m = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?)(ns|µs|μs|us|ms|s)", value)
    require(m is not None, f"unsupported raster profile duration {value!r}")
    return float(m[1]) * {"ns": 1e-6, "µs": 1e-3, "μs": 1e-3, "us": 1e-3, "ms": 1, "s": 1000}[m[2]]


def profile_effects(stderr, fixture):
    lines = [line for line in stderr.splitlines() if line.startswith("render-raster pop layers=")]
    require(lines, f"actual stacking pop profile absent for {fixture}")
    scans, layers, effects = [], [], []
    for line in lines:
        scan = re.search(r"full_scans=(\d+)", line)
        layer = re.search(r"layers=(\d+)", line)
        effect = re.search(r"effects=([^ ]+)", line)
        require(scan and layer and effect, "incomplete effect profile")
        scans.append(int(scan[1]))
        layers.append(int(layer[1]))
        effects.append(duration_ms(effect[1]))
    require(sum(layers) > 0, f"no actual stacking layer for {fixture}")
    if fixture == "effects_opacity_control":
        require(sum(scans) == 0, "opacity-only control unexpectedly has a filter/mask")
    else:
        require(sum(scans) > 0, f"effect did not activate for {fixture}")
    return {"effects_ms": sum(effects), "layers": sum(layers), "full_scans": sum(scans)}


def compare_page(reference, health, png, label):
    digest = hashlib.sha256(png).hexdigest()
    if reference is None:
        return health, digest, decode_rgba(png)
    require(health == reference[0], f"health/geometry/diagnostics mismatch {label}")
    # Identical encoded PNG bytes imply identical decoded pixels. Decode
    # any nonidentical encoding independently before accepting it.
    if digest != reference[1]:
        require(decode_rgba(png) == reference[2], f"decoded raw RGBA mismatch {label}")
    return reference


def compare_perf_shape(report, reference, fixture, backend):
    require(report["iterations"] == 3 and report["warmup_iterations"] == 1
            and report["scroll_steps"] == 4 and len(report["results"]) == 1,
            "actual render-perf contract")
    item = report["results"][0]
    shape = {k: item[k] for k in ("fixture", "source_bytes", "output")}
    # The exact historical malformed fixture had 28 HTML tokenizer errors
    # in the independently observed baseline, but zero render diagnostics.
    # The actual old/new compiled Document parser outputs must already have
    # matched ordered error codes and offsets before this benchmark starts.
    # No other fixture, including the separate valid mask, may have errors.
    expected_html_errors = 28 if fixture == MALFORMED_MASK else 0
    require(shape["output"]["diagnostics"] == 0 and shape["output"]["html_errors"] == expected_html_errors,
            f"unexpected warm diagnostics {fixture}/{backend}: {shape['output']}")
    if fixture == MALFORMED_MASK:
        print(f"MASK_WARM_HTML_LIMITATION fixture={fixture} backend={backend} html_errors=28 diagnostics=0; historical malformed control, not full mask support", flush=True)
    if reference is not None:
        require(shape == reference, f"warm geometry/diagnostics mismatch {fixture}/{backend}")
    return shape, {
        "raster": item["stages"]["raster"]["median"],
        "scroll": item["scroll_render"]["median"],
        "first_visible": item["first_visible"]["median"],
        "raster_p95": item["stages"]["raster"]["p95"],
        "scroll_p95": item["scroll_render"]["p95"],
    }


def paired_pages(args, server, work, pages, deadline):
    failures = []
    cold_count = profile_count = warm_count = 0
    html_binaries = {"old": args.baseline_headless, "new": args.candidate_headless}
    perf_binaries = {"old": args.baseline_perf, "new": args.candidate_perf}

    def gate(label, value, limit):
        print(f"MASK_GATE {label} ratio={value:.6f} limit={limit:.6f} pass={value <= limit}", flush=True)
        if value > limit:
            failures.append((label, value, limit))

    for name, body in pages.items():
        for dpr in (1, 2):
            url = f"http://127.0.0.1:{server.server_port}/{name}.html"
            reference = None
            samples = {backend: {"ready_ms": [], "process_ns": [], "peak_rss_kib": []}
                       for backend in html_binaries}
            for sample in range(SAMPLES):
                order = ("old", "new") if (sample + dpr) % 2 == 0 else ("new", "old")
                for backend in order:
                    health, ready, process, rss, png, _ = headless(
                        html_binaries[backend], url,
                        work / f"{name}-{dpr}-{backend}-{sample}.png", dpr, deadline)
                    if reference is None and name in {"mask_dense_raster", "mask_dense_opaque"}:
                        # Prove the new dense controls actually render visible
                        # masked content, rather than a missing image doing no work.
                        coords = [(x*dpr, y*dpr) for x, y in ((10, 10), (65, 53), (102, 68),
                                                             (155, 89), (272, 156))]
                        _, colors = decode_rgba(png, coords)
                        require(any(color != colors[0] for color in colors[1:]),
                                f"masked dense content not visible: {name}/DPR{dpr}")
                        print(f"MASK_DENSE_CONTROL_VISIBLE fixture={name} dpr={dpr} colors={colors}", flush=True)
                    reference = compare_page(reference, health, png, f"{name}/DPR{dpr}/{backend}/{sample}")
                    samples[backend]["ready_ms"].append(ready)
                    samples[backend]["process_ns"].append(process)
                    samples[backend]["peak_rss_kib"].append(rss)
                    cold_count += 1
                    print(f"MASK_COLD_SAMPLE fixture={name} dpr={dpr} backend={backend} sample={sample} ready_ms={ready} process_ns={process} peak_rss_kib={rss}", flush=True)

            profiles = {}
            for backend in ("old", "new"):
                print(f"MASK_DIAGNOSTIC fixture={name} dpr={dpr} backend={backend}", flush=True)
                health, _, _, rss, png, stderr = headless(
                    html_binaries[backend], url,
                    work / f"{name}-{dpr}-{backend}-profile.png", dpr, deadline, True)
                reference = compare_page(reference, health, png, f"{name}/DPR{dpr}/{backend}/profile")
                profiles[backend] = profile_effects(stderr, name)
                profile_count += 1
                print(f"MASK_PROFILE fixture={name} dpr={dpr} backend={backend} {json.dumps(profiles[backend],separators=(',',':'))}", flush=True)
            require(profiles["old"]["layers"] == profiles["new"]["layers"]
                    and profiles["old"]["full_scans"] == profiles["new"]["full_scans"],
                    f"effect/layer activation changed {name}/DPR{dpr}")
            print(f"MASK_PAGE_EXACT fixture={name} dpr={dpr} pixels={reference[2][0]*reference[2][1]} rgba_sha256={reference[2][2]} geometry={len(reference[0]['geometry'])}", flush=True)
            summary = {backend: {key: distribution(values) for key, values in sample.items()}
                       for backend, sample in samples.items()}
            print(f"MASK_COLD_DISTRIBUTION fixture={name} dpr={dpr} {json.dumps(summary,separators=(',',':'))}", flush=True)
            ready_ratio = ratio(summary["new"]["ready_ms"]["median"], summary["old"]["ready_ms"]["median"])
            process_ratio = ratio(summary["new"]["process_ns"]["median"], summary["old"]["process_ns"]["median"])
            rss_ratio = ratio(summary["new"]["peak_rss_kib"]["median"], summary["old"]["peak_rss_kib"]["median"])
            print(f"MASK_ACTUAL_EFFECT_RATIO fixture={name} dpr={dpr} old_ms={profiles['old']['effects_ms']:.6f} new_ms={profiles['new']['effects_ms']:.6f}", flush=True)
            if name == POSITIVE:
                gate(f"{name}/DPR{dpr}/cold_ready", ready_ratio, POSITIVE_RATIO)
                gate(f"{name}/DPR{dpr}/cold_process", process_ratio, POSITIVE_RATIO)
                gate(f"{name}/DPR{dpr}/diagnostic_effect", ratio(profiles["new"]["effects_ms"], profiles["old"]["effects_ms"]), POSITIVE_RATIO)
            else:
                gate(f"{name}/DPR{dpr}/cold_ready", ready_ratio, REGRESSION_LIMIT)
                gate(f"{name}/DPR{dpr}/cold_process", process_ratio, REGRESSION_LIMIT)
            gate(f"{name}/DPR{dpr}/peak_RSS", rss_ratio, REGRESSION_LIMIT)

        html = work / f"{name}.html"
        html.write_bytes(body)
        warm = {backend: {} for backend in perf_binaries}
        shape_ref = None
        for block in range(WARM_BLOCKS):
            order = ("old", "new") if block % 2 == 0 else ("new", "old")
            for backend in order:
                report, process, rss = run(
                    [perf_binaries[backend], "--fixture", html, "--iterations", 3, "--warmup", 1,
                     "--scroll-steps", 4, "--width", WIDTH, "--height", HEIGHT],
                    deadline, work / f"{name}-{backend}-{block}-perf.rss")
                value = json.loads(report.stdout)
                # Preserve the observed report even when an exact gate fails.
                print(f"MASK_WARM_RAW fixture={name} backend={backend} block={block} {json.dumps(value,separators=(',',':'))}", flush=True)
                shape, measures = compare_perf_shape(value, shape_ref, name, backend)
                shape_ref = shape
                for key, metric in measures.items():
                    warm[backend].setdefault(key, []).append(metric)
                warm_count += 1
                print(f"MASK_WARM_BLOCK fixture={name} backend={backend} block={block} process_ns={process} peak_rss_kib={rss} {json.dumps(value,separators=(',',':'))}", flush=True)
        limit = POSITIVE_RATIO if name == POSITIVE else REGRESSION_LIMIT
        for key in ("raster", "scroll", "first_visible"):
            gate(f"{name}/warm/{key}", ratio(statistics.median(warm["new"][key]), statistics.median(warm["old"][key])), limit)

    require(cold_count == len(pages)*2*SAMPLES*2 and profile_count == len(pages)*2*2
            and warm_count == len(pages)*WARM_BLOCKS*2, "incomplete paired measurement counts")
    print(f"MASK_COMPLETE fixtures={len(pages)} cold={cold_count} profiles={profile_count} warm={warm_count} gate_failures={len(failures)}", flush=True)
    require(not failures, f"strict comparative gates failed: {failures}")
    print("MASK_ALPHA_ZERO_REAL_AB_PASS all decoded RGBA/health/geometry/diagnostics exact; actual release binaries, separate diagnostic profiles, strict gates", flush=True)


def verify_parser_proof(path, pages):
    proof = json.loads(path.read_text())
    require(set(proof) == {"fixture_sha256", "old", "new"}, "missing actual parser proof")
    require(proof["fixture_sha256"] == EXPECTED_MASK_HASHES, "mask proof fixture hashes")
    for name, expected in EXPECTED_MASK_HASHES.items():
        require(hashlib.sha256(pages[name]).hexdigest() == expected, "mask fixture bytes changed")
    old, new = proof["old"], proof["new"]
    require(isinstance(old, list) and len(old) == 2 and old == new,
            "ordered actual old/new HTML parser code/offset evidence differs or unavailable")
    observed = {item["fixture"]: item for item in old}
    require(set(observed) == {MALFORMED_MASK, VALID_MASK}, "actual parser fixture scope")
    for name, expected_count in ((MALFORMED_MASK, 28), (VALID_MASK, 0)):
        item = observed[name]
        require(item["source_bytes"] == len(pages[name]) and len(item["errors"]) == expected_count,
                f"unexpected actual historical/valid parser error count {name}")
        require(all(isinstance(e, dict) and set(e) == {"code", "offset"}
                    and isinstance(e["code"], str) and bool(e["code"])
                    and isinstance(e["offset"], int) and 0 <= e["offset"] <= item["source_bytes"]
                    for e in item["errors"]), "incomplete actual parser code/offset evidence")
        print(f"MASK_HTML_ERROR_TYPES_EXACT fixture={name} count={expected_count} {json.dumps(item['errors'],separators=(',',':'))}", flush=True)
    print("MASK_HISTORICAL_MASK_LIMITATION original malformed control retained; valid mask control tested separately; no raster-mask support claim from local render-perf", flush=True)


def main():
    parser = argparse.ArgumentParser()
    for name in ("baseline-headless", "candidate-headless", "baseline-perf", "candidate-perf", "work-dir", "parser-proof"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    args = parser.parse_args()
    for p in (args.baseline_headless, args.candidate_headless, args.baseline_perf, args.candidate_perf, args.work_dir, args.parser_proof):
        require(p.is_absolute() and p.exists(), f"invalid absolute input {p}")
    require(hashlib.file_digest(args.baseline_headless.open("rb"), "sha256").digest()
            != hashlib.file_digest(args.candidate_headless.open("rb"), "sha256").digest(), "headless binary not distinct")
    require(hashlib.file_digest(args.baseline_perf.open("rb"), "sha256").digest()
            != hashlib.file_digest(args.candidate_perf.open("rb"), "sha256").digest(), "perf binary not distinct")
    selftest_png_decoder()
    pages = fixture_pages()
    expected = {
        "effects_blur_sparse": "d907d144c5d904955a3ebf166bd50e2e20e4e5d6096ce450124c5e1585de8b75",
        "effects_blur_dense": "37d04593dc67e0cf030328b895ef62812ac174bbef6714d1fd51b31941241591",
        "effects_shadow_sparse": "3dea7dfea65432b6e4cc8e3b4245d3efdb91d1ed75ac96f5698914c17133a8e4",
        "effects_mixed_nested": "c7487d9df9bd311cf545ff26e21ff0382d67018b568579a701077721fdf1461f",
        "color_mixed_spatial": "0458de8fefc5b547cb08019a97517111c3019e793f68ade7ff8e20ec8e278d30",
        "effects_opacity_control": "1c514febe25b75c23289e44791e0e82a6fad28862f83b46c4f6333419f4121df",
        "effects_mask_sparse": "0525dfda2f64b68380830d09217bddb25568bf0f4299a5f7ad8f34f4326d2670",
        "effects_mask_sparse_valid": "c82d92464a7214613b130c054a5d61602327e47f13c861f57e6a6c395e6edae3",
        "effects_mask_dense": "83cec42c1ecdef5402def3cb38beb458ea8fe4d5ecc47a091a0daad8175888bc",
        "effects_color_sparse": "e6ae55f7d862f9b9ab771722831ae03b5403704f110e9b902f6f66492abf9786",
        "mask_dense_raster": "ecd232f11c64feffe9bc4819c43c0878cd2645c1ae65eae9949bbfa480d30da4",
        "mask_dense_opaque": "4a3bd5623825fd00c0a66db6a47ed6477e2194f9711cb99c633395bc292b1cd1",
    }
    require({name: hashlib.sha256(body).hexdigest() for name, body in pages.items()} == expected,
            "exact neutral fixture set and bytes")
    require(all(isinstance(body, bytes) and b"http://" not in body and b"https://" not in body for body in pages.values()), "fixture locality")
    verify_parser_proof(args.parser_proof, pages)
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
        with tempfile.TemporaryDirectory(prefix="neutral-mask-ab-", dir=args.work_dir) as scratch:
            paired_pages(args, server, Path(scratch), pages, time.monotonic() + 1800)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


if __name__ == "__main__":
    main()
