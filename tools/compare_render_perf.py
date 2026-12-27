"""Run alternating pairs of render-perf binaries and keep raw timing reports.

The benchmark covers parsing through CPU raster, without network or JS.
Output counts reveal changes to the workload. Verify pixels separately.
"""

import argparse
import json
from pathlib import Path
import statistics
import subprocess


def measure(binary, args):
    command = [
        str(binary.resolve()), "--fixture", "all",
        "--iterations", str(args.iterations), "--warmup", "1",
        "--scroll-steps", str(args.scroll_steps),
    ]
    report = json.loads(subprocess.check_output(command, timeout=300))
    if report["schema_version"] != 1:
        raise ValueError("Unsupported render-perf report version")
    return report


def summarize(runs):
    groups = {}
    expected = None
    for label, report in runs:
        fixtures = {row["fixture"]: row["source_bytes"] for row in report["results"]}
        shape = (report["viewport"], report["iterations"], report["warmup_iterations"],
                 report["scroll_steps"], fixtures)
        if expected is None:
            expected = shape
        if expected != shape or len(fixtures) != len(report["results"]) or not fixtures:
            raise ValueError("Inconsistent benchmark inputs")
        for row in report["results"]:
            pair = groups.setdefault(row["fixture"], {})
            result = pair.setdefault(label, {"output": row["output"], "samples_us": {}})
            if result["output"] != row["output"]:
                raise ValueError(f"Unstable output for {label} {row['fixture']}")
            for key, timing in [
                ("first_visible", row["first_visible"]),
                ("scroll_render", row["scroll_render"]),
                ("parse", row["parse"]),
                *[(stage, row["stages"][stage]) for stage in ("style", "layout", "display")],
            ]:
                if timing["unit"] != "us":
                    raise ValueError("Unexpected timing unit")
                for stat in ("median", "p95"):
                    result["samples_us"].setdefault(f"{key}_{stat}", []).append(timing[stat])
    for pair in groups.values():
        for result in pair.values():
            result["median_us"] = {
                k: statistics.median(v) for k, v in result.pop("samples_us").items()
            }
        old, new = pair["baseline"]["output"], pair["candidate"]["output"]
        pair["output_changes"] = {
            k: [old.get(k), new.get(k)] for k in sorted(old.keys() | new.keys())
            if old.get(k) != new.get(k)
        }
    return groups


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--pairs", type=int, default=4)
    parser.add_argument("--iterations", type=int, default=6)
    parser.add_argument("--scroll-steps", type=int, default=6)
    args = parser.parse_args()
    if min(args.pairs, args.iterations, args.scroll_steps) < 1:
        parser.error("Counts must be positive")
    runs = []
    for i in range(args.pairs):
        order = ("baseline", "candidate")
        for label in (order if i % 2 == 0 else reversed(order)):
            runs.append((label, measure(getattr(args, label), args)))
    print(json.dumps({"summary": summarize(runs), "runs": runs}, indent=2))


if __name__ == "__main__":
    main()
