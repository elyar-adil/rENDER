"""Validate independently authored SVG geometry/solid pixels and report paired phases."""
import hashlib
import json
import math
from pathlib import Path
import re
import statistics
import struct
import sys
import zlib

ROOT = Path(sys.argv[1])


def png_rgba(path):
    """Decode only standard noninterlaced RGB/RGBA 8-bit Chrome screenshots."""
    data = path.read_bytes()
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    offset, payload = 8, bytearray()
    while offset < len(data):
        size, kind = struct.unpack_from(">I4s", data, offset)
        body = data[offset + 8:offset + 8 + size]
        if kind == b"IHDR":
            width, height, depth, color, compression, filtering, interlace = struct.unpack(">IIBBBBB", body)
            assert depth == 8 and color in (2, 6) and compression == filtering == interlace == 0
            channels = 3 if color == 2 else 4
        elif kind == b"IDAT":
            payload.extend(body)
        elif kind == b"IEND":
            break
        offset += size + 12
    encoded = zlib.decompress(payload)
    stride = width * channels
    assert len(encoded) == (stride + 1) * height
    previous, rgba = bytearray(stride), bytearray()
    for y in range(height):
        kind = encoded[y * (stride + 1)]
        row = bytearray(encoded[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for x in range(stride):
            a = row[x - channels] if x >= channels else 0
            b = previous[x]
            c = previous[x - channels] if x >= channels else 0
            if kind == 0:
                predictor = 0
            elif kind == 1:
                predictor = a
            elif kind == 2:
                predictor = b
            elif kind == 3:
                predictor = (a + b) // 2
            elif kind == 4:
                p = a + b - c
                distances = (abs(p - a), abs(p - b), abs(p - c))
                predictor = (a, b, c)[distances.index(min(distances))]
            else:
                raise AssertionError(f"unknown PNG filter {kind}")
            row[x] = (row[x] + predictor) & 255
        if channels == 4:
            rgba.extend(row)
        else:
            for x in range(0, stride, 3):
                rgba.extend(row[x:x + 3])
                rgba.append(255)
        previous = row
    return width, height, bytes(rgba)


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def differences(a, b):
    assert len(a) == len(b)
    return sum(a[i:i + 4] != b[i:i + 4] for i in range(0, len(a), 4))


def stable_solids(raw, dpr):
    width = 160 * dpr
    assert len(raw) == width * width * 4
    blue, white = bytes((22, 70, 173, 255)), bytes((255, 255, 255, 255))
    count = 0
    for row in range(5):
        for col in range(5):
            for x, y, expected in [
                (8, 8, blue), (15, 15, blue), (1, 1, white), (22, 22, white),
                (28, 28, white),
            ]:
                left, top = (col * 32 + x) * dpr, (row * 32 + y) * dpr
                for dy in range(dpr):
                    for dx in range(dpr):
                        pos = ((top + dy) * width + left + dx) * 4
                        assert raw[pos:pos + 4] == expected, (dpr, row, col, x, y, raw[pos:pos + 4])
                        count += 1
    return count


def p95(values):
    return sorted(values)[math.ceil(len(values) * 0.95) - 1]


report = {"scope": "same generic local CSS 160x160 viewport and DPR; 3 fresh processes per arm, second render same Document; Chrome navigation/screenshots separately scoped", "rows": []}
for dpr in (1, 2):
    expected_rects = "\n".join(sorted(f"i{i},{i % 5 * 32},{i // 5 * 32},24,24" for i in range(25)))
    chrome = []
    for pass_no in (0, 1):
        folder = ROOT / f"chrome-d{dpr}"
        assert (folder / f"pass-{pass_no}.csv").read_text() == expected_rects
        width, height, raw = png_rgba(folder / f"pass-{pass_no}.png")
        assert width == height == 160 * dpr
        stable_solids(raw, dpr)
        chrome.append(raw)
    reference = {}
    for mode in ("legacy", "actual"):
        samples = []
        for repetition in (1, 2, 3):
            folder = ROOT / f"d{dpr}-{mode}-{repetition}"
            lines = (folder / "run.log").read_text().splitlines()
            rss = int(re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", (folder / "time.txt").read_text()).group(1))
            passes = [dict(re.findall(r"(\w+)=([\w]+)", line)) for line in lines if line.startswith("svg-used-size mode=")]
            assert len(passes) == 2, (folder, passes)
            for pass_no, metrics in enumerate(passes):
                assert int(metrics["pass"]) == pass_no and metrics["mode"] == mode and int(metrics["dpr"]) == dpr
                assert (folder / f"pass-{pass_no}.csv").read_text() == expected_rects
                raw = (folder / f"pass-{pass_no}.rgba").read_bytes()
                count = stable_solids(raw, dpr)
                if mode == "actual":
                    assert int(metrics["icons"]) == 25
                    assert int(metrics["legacy_pixels"]) == 25 * 960 * 960 * dpr**2
                    assert int(metrics["actual_pixels"]) == 25 * 24 * 24 * dpr**2
                else:
                    assert int(metrics["icons"]) == 0
                reference.setdefault(mode, raw)
                assert raw == reference[mode], (mode, dpr, repetition, pass_no)
                samples.append({"pass": pass_no, "wall_us": int(metrics["wall_us"]), "svg_us": int(metrics["svg_us"]), "layout_us": int(metrics["layout_us"]), "raster_us": int(metrics["raster_us"]), "rss_kib_process": rss, "stable_samples": count, "raw_sha256": digest(raw), "different_pixels_vs_chrome": differences(raw, chrome[pass_no])})
        for pass_no in (0, 1):
            rows = [row for row in samples if row["pass"] == pass_no]
            report["rows"].append({"dpr": dpr, "mode": mode, "pass": pass_no, "samples": rows, **{name: {"p50": statistics.median([r[name] for r in rows]), "p95": p95([r[name] for r in rows])} for name in ("wall_us", "svg_us", "layout_us", "raster_us", "rss_kib_process")}})
    report.setdefault("legacy_actual_differences", {})[str(dpr)] = differences(reference["legacy"], reference["actual"])
    report.setdefault("chrome", {})[str(dpr)] = json.loads((ROOT / f"chrome-d{dpr}" / "timing.json").read_text())
(ROOT / "comparison.json").write_text(json.dumps(report, indent=2))
print(json.dumps(report, indent=2))
