#!/usr/bin/env python3
"""Pair the original and cropped filter paths of one exact release test binary.

Independent generated document fixtures only. Each arm is a fresh bounded
process, alternated serially; the raw RGBA output is hashed independently and
then removed. These are renderer-stage timings, not browser startup or network.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess

TEST = "paint::raster::tests::filter_work_release_benchmark_arm"
REPETITIONS = 6
FIXTURES = ("sparse", "ordinary", "full")
DPRS = (1, 2)
RSS_LIMIT_KB = 768 * 1024
ADDRESS_SPACE_LIMIT_BYTES = 1024 * 1024 * 1024


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def measured_arm(binary, out, fixture, dpr, repetition, arm):
    name = f"{fixture}-dpr{dpr}-{repetition}-{arm}"
    rgba = out / f"{name}.rgba"
    log = out / f"{name}.log"
    rss = out / f"{name}.rss"
    env = dict(os.environ,
               RENDER_FILTER_BENCH_FIXTURE=fixture,
               RENDER_FILTER_BENCH_DPR=str(dpr),
               RENDER_FILTER_BENCH_REFERENCE="1" if arm == "reference" else "0",
               RENDER_FILTER_BENCH_RGBA=str(rgba),
               RUST_TEST_THREADS="1")
    # Avoid profiler overhead and external environment drift in timed arms.
    env.pop("RENDER_RASTER_PROFILE", None)
    env.pop("RENDER_STAGE_TIMING", None)
    cmd = ["timeout", "--signal=TERM", "--kill-after=2s", "25s",
           "/usr/bin/time", "-f", "%M", "-o", str(rss),
           "prlimit", f"--as={ADDRESS_SPACE_LIMIT_BYTES}", "--", str(binary),
           "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"]
    try:
        with log.open("w") as output:
            result = subprocess.run(cmd, env=env, stdout=output,
                                    stderr=subprocess.STDOUT, timeout=30, check=False)
        if result.returncode:
            raise RuntimeError(f"{name}: exit {result.returncode}; see {log.name}")
        matches = re.findall(
            r"filter-bench raster_us=(\d+) total_us=(\d+) crop_count=(\d+) width=(\d+) height=(\d+)",
            log.read_text(),
        )
        if len(matches) != 1:
            raise RuntimeError(f"{name}: expected one real benchmark measurement")
        raster_us, total_us, crop_count, width, height = map(int, matches[0])
        if (width, height) != (1024 * dpr, 600 * dpr):
            raise RuntimeError(f"{name}: wrong physical viewport")
        if not rgba.is_file() or rgba.stat().st_size != width * height * 4:
            raise RuntimeError(f"{name}: incomplete raw surface")
        peak_rss_kb = int(rss.read_text().strip())
        if not 0 < peak_rss_kb <= RSS_LIMIT_KB:
            raise RuntimeError(f"{name}: peak RSS {peak_rss_kb} exceeds bounded budget")
        if raster_us <= 0 or total_us < raster_us:
            raise RuntimeError(f"{name}: invalid timings")
        return dict(fixture=fixture, dpr=dpr, repetition=repetition, arm=arm,
                    raster_us=raster_us, total_us=total_us, peak_rss_kb=peak_rss_kb,
                    crop_count=crop_count, rgba_sha256=digest(rgba), width=width, height=height)
    finally:
        # Logs, per-arm RSS, measurements and hash evidence are durable; each
        # raw synthetic frame can be large and is no longer needed here.
        rgba.unlink(missing_ok=True)


def describe(values):
    ordered = sorted(values)
    return dict(n=len(values), p50=statistics.median(values),
                p95=ordered[math.ceil(0.95 * len(ordered)) - 1], min=ordered[0], max=ordered[-1])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    rows = []
    summary = []
    info = dict(scope="same release test process image; fresh process per arm; real independent generated document raster",
                binary_sha256=digest(binary), repetitions=REPETITIONS, nearest_rank_p95=True,
                rss_limit_kb=RSS_LIMIT_KB, address_space_limit_bytes=ADDRESS_SPACE_LIMIT_BYTES,
                rows=rows, summary=summary)
    def save():
        (out / "measurements.json").write_text(json.dumps(info, indent=2) + "\n")
    save()
    for fixture in FIXTURES:
        for dpr in DPRS:
            for repetition in range(REPETITIONS):
                order = ("reference", "candidate") if repetition % 2 == 0 else ("candidate", "reference")
                for arm in order:
                    row = measured_arm(binary, out, fixture, dpr, repetition, arm)
                    rows.append(row)
                    save()
            group = [row for row in rows if (row["fixture"], row["dpr"]) == (fixture, dpr)]
            if len(group) != REPETITIONS * 2 or len({row["rgba_sha256"] for row in group}) != 1:
                raise RuntimeError(f"{fixture} dpr{dpr}: complete pixel identity required")
            by_arm = {}
            for arm in ("reference", "candidate"):
                selected = [row for row in group if row["arm"] == arm]
                by_arm[arm] = {metric: describe([row[metric] for row in selected])
                               for metric in ("raster_us", "total_us", "peak_rss_kb")}
                by_arm[arm]["crop_counts"] = [row["crop_count"] for row in selected]
            report = dict(fixture=fixture, dpr=dpr, rgba_sha256=group[0]["rgba_sha256"], arms=by_arm)
            summary.append(report)
            save()
            print(json.dumps(report), flush=True)
    # Correctness is a strict gate. A sparse median that fails to improve is
    # also held for investigation; adverse control/p95 data are never hidden.
    sparse = [entry for entry in summary if entry["fixture"] == "sparse"]
    for entry in sparse:
        a = entry["arms"]
        if a["candidate"]["raster_us"]["p50"] >= a["reference"]["raster_us"]["p50"]:
            raise RuntimeError(f"sparse dpr{entry['dpr']}: raster median did not improve")
    if len(rows) != len(FIXTURES) * len(DPRS) * REPETITIONS * 2:
        raise RuntimeError("incomplete benchmark inventory")


if __name__ == "__main__":
    main()
