#!/usr/bin/env python3
"""Attributable JS-runtime-only measurements; never a browser-wide claim.

One release probe binary, four disable-only tier modes, paired reverse order.
Each sample is an actual JavaScript evaluation with a Rust oracle enforced by
the probe, and the work count/checksum must match exactly across all modes.
Diagnostics run independently, not during measured repetitions. A production
browser's DOM/render/network cost is intentionally outside these timings.
"""
import argparse
import hashlib
import json
import os
import re
import resource
import statistics
import time
import subprocess
from pathlib import Path

MODES = {
    "ast": {"RENDER_JS_NO_BYTECODE": "1"},
    "packed": {"RENDER_JS_NO_FUSION": "1", "RENDER_JS_NO_NUMBER": "1"},
    "fused": {"RENDER_JS_NO_NUMBER": "1"},
    "full": {},
}


def run(binary, mode, samples, diagnostics=False):
    env = os.environ.copy()
    for knob in tuple(env):
        if knob.startswith("RENDER_JS_") or knob.startswith("RENDER_TRACE_NATIVE"):
            env.pop(knob, None)
    env.update(MODES[mode])
    if diagnostics:
        env["RENDER_JS_BYTECODE_STATS"] = "1"
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    started = time.perf_counter()
    r = subprocess.run([str(binary), str(samples)], env=env, text=True,
                       capture_output=True, check=True, timeout=120)
    wall = time.perf_counter() - started
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
    records, construction = {}, {}
    for line in r.stdout.splitlines():
        f = line.split("\t")
        if f[0] == "construct" and len(f) == 3:
            if f[1] in construction:
                raise ValueError("duplicate construction record")
            construction[f[1]] = int(f[2])
        elif f[0] == "call" and len(f) == 6:
            key = (f[1], int(f[2]))
            if key in records:
                raise ValueError("duplicate call record")
            records[key] = (int(f[3]), int(f[4]), f[5])
        else:
            raise ValueError(f"unexpected probe output: {line}")
    cases = {"integer_lcg", "fraction_loop", "branch_loop", "guarded_fields",
             "helper_calls", "object_churn"}
    if set(construction) != cases or set(records) != {
        (case, seed) for case in cases for seed in range(11, samples + 11)
    }:
        raise ValueError("probe did not finish every case")
    if any(steps <= 0 or ns <= 0 or not re.fullmatch(r"[0-9a-f]{16}", checksum)
           for steps, ns, checksum in records.values()):
        raise ValueError("invalid call record")
    return records, construction, r.stderr, {"process_cpu_ms": cpu*1000, "process_wall_ms":wall*1000, "cpu_wall_ratio":cpu/wall}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--binary", required=True, type=Path)
    p.add_argument("--baseline", type=Path, help="exact comparison runtime probe, same source/profile")
    p.add_argument("--baseline-label", default="p94", help="comparison name, e.g. p95_unboxed")
    p.add_argument("--profile-label", default="caller verified equal compiler profile")
    p.add_argument("--fallback-control", action="store_true", help="repeat paired default/forced AST controls; CPU/time cover whole process, object calls separately")
    p.add_argument("--cycles", type=int, default=2)
    p.add_argument("--samples", type=int, default=3)
    p.add_argument("--output", type=Path)
    a = p.parse_args()
    if not 1 <= a.cycles <= 10 or not 1 <= a.samples <= 20:
        p.error("invalid cycles/samples")
    binary = a.binary.resolve(strict=True)
    baseline_binary = a.baseline.resolve(strict=True) if a.baseline else None
    if not re.fullmatch(r"[a-zA-Z0-9_]+", a.baseline_label) or a.baseline_label in (*MODES,):
        p.error("invalid baseline label")
    base, base_ast = a.baseline_label, a.baseline_label + "_ast"
    arms = {mode: (binary, mode) for mode in MODES}
    if baseline_binary:
        arms = {base: (baseline_binary, "full"), base_ast: (baseline_binary, "ast"), **arms}
    if a.fallback_control:
        arms = {name: arm for name, arm in arms.items() if name in (base,base_ast,"ast","full")}
    observations = {m: [] for m in arms}
    baseline = None
    modes = list(arms)
    for cycle in range(a.cycles):
        # Alternate both direction and rotation across cycles; no mode always
        # owns the warmest/coldest point of a pair.
        order = modes if cycle % 2 == 0 else list(reversed(modes))
        for mode in order:
            executable, tier = arms[mode]
            records, construction, _, process = run(executable, tier, a.samples)
            oracle = {k: (steps, checksum)
                      for k, (steps, _, checksum) in records.items()}
            if baseline is None:
                baseline = oracle
            elif oracle != baseline:
                raise RuntimeError(f"step/checksum mismatch in {mode}")
            observations[mode].append((records, construction, process))

    diagnostic_records, _, diagnostics, _ = run(binary, "full", 1, True)
    if {k: (steps, checksum) for k, (steps, _, checksum) in diagnostic_records.items()} != {
        k: v for k, v in baseline.items() if k[1] == 11
    }:
        raise RuntimeError("diagnostic pass changed work or output")
    counts = {field: max(map(int, re.findall(rf"{field}: (\d+)", diagnostics)), default=0)
              for field in ("number_executed", "fused_calls_executed", "guarded_fields_executed")}
    if not all(counts.values()):
        raise RuntimeError(f"expected tier proof missing: {counts}")

    summary = {}
    for case in sorted({"object_churn"} if a.fallback_control else {k[0] for k in baseline}):
        times = {
            mode: statistics.median(ns for records, _, _ in runs
                                    for (name, _), (_, ns, _) in records.items() if name == case)
            for mode, runs in observations.items()
        }
        summary[case] = {
            "median_call_ms": {mode: ns / 1e6 for mode, ns in times.items()},
            "median_definition_ms": {
                mode: statistics.median(construct[case] for _, construct, _ in runs) / 1e6
                for mode, runs in observations.items()
            },
            "ast_over_full": times["ast"] / times["full"],
            "per_process_call_ms": {
                mode: [[ns/1e6 for (name, _), (_,ns,_) in records.items() if name==case]
                       for records, _, _ in runs]
                for mode, runs in observations.items()
            },
            "steps_and_checksums_identical": True,
        }
        if not a.fallback_control:
            summary[case]["packed_over_full"] = times["packed"] / times["full"]
            summary[case]["fused_over_full"] = times["fused"] / times["full"]
        if baseline_binary:
            summary[case][base+"_over_full"] = times[base] / times["full"]
            summary[case][base_ast+"_over_candidate_ast"] = times[base_ast] / times["ast"]
    def sha(path):
        with path.open("rb") as f:
            return hashlib.file_digest(f, "sha256").hexdigest()

    report = {"scope": "synthetic runtime-only, not full browser or Chrome",
              "profile": a.profile_label,
              "candidate_sha256": sha(binary),
              "baseline_sha256": sha(baseline_binary) if baseline_binary else None,
              "baseline_label":base if baseline_binary else None,
              "cycles": a.cycles, "samples_per_cycle": a.samples,
              "fallback_control_only_report": a.fallback_control,
              "process_cpu_wall_all_six_cases": {mode:[process for _,_,process in runs]
                                                  for mode,runs in observations.items()},
              "cases": summary, "diagnostic_max_counters": counts}
    output = json.dumps(report, indent=2)
    print(output)
    if a.output:
        a.output.write_text(output + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
