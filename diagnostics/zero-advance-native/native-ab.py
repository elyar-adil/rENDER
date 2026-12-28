#!/usr/bin/env python3
"""Measurement-only native headless A/B, exact generic fixtures."""
import hashlib
import json
import os
import pathlib
import re
import resource
import statistics
import subprocess
import sys
import time

root = pathlib.Path(sys.argv[1]).resolve()
binaries = {"A": pathlib.Path(sys.argv[2]).resolve(), "B": pathlib.Path(sys.argv[3]).resolve()}
fixtures = {"dashboard": root / "dashboard.html", "font-math": root / "font-math.html"}
out = pathlib.Path(sys.argv[4]).resolve()
out.mkdir(parents=True, exist_ok=True)
env = os.environ.copy()
for k in list(env):
    if k.startswith("RENDER_"):
        del env[k]

def cpu_snapshot():
    result = {}
    with open("/proc/stat") as f:
        for line in f:
            fields = line.split()
            if fields and re.fullmatch(r"cpu[0-9]+", fields[0]):
                result[int(fields[0][3:])] = [int(v) for v in fields[1:9]]
    return result

def delta(old, new, cpu):
    values = [b-a for a, b in zip(old[cpu], new[cpu])]
    total = sum(values)
    assert total > 0 and all(v >= 0 for v in values), values
    return (100.0 * (total-values[3]-values[4])/total, 100.0 * values[7]/total)

allowed = sorted(os.sched_getaffinity(0))
initial = cpu_snapshot()
time.sleep(1.0)
now = cpu_snapshot()
options = [(delta(initial, now, cpu), cpu) for cpu in allowed]
options = [(value, cpu) for value, cpu in options if value[0] <= 5.0 and value[1] <= 1.0]
assert options, "No quiet available CPU"
(_, cpu) = min(options)
print("chosen_cpu", cpu, "initial", delta(initial, now, cpu), flush=True)

def idle_guard(label):
    old = cpu_snapshot()
    time.sleep(1.0)
    new = cpu_snapshot()
    busy, steal = delta(old, new, cpu)
    print("quiet", label, "busy_pct", busy, "steal_pct", steal, flush=True)
    assert busy <= 5.0 and steal <= 1.0, (label, busy, steal)

def run(arm, name, group, stats=False):
    directory = out / group / name / arm
    directory.mkdir(parents=True, exist_ok=False)
    width, height, dpr = (1280, 800, 2) if name == "dashboard" else (640, 480, 1)
    cli = [str(binaries[arm]), "--url", str(fixtures[name]), "--width", str(width),
           "--height", str(height), "--dpr", str(dpr), "--wait-ms", "10000",
           "--out", str(directory/"image.png"), "--dump-dom", str(directory/"dom.html"),
           "--health", str(directory/"health.json"), "--fail-on-timeout"]
    worker_env = env.copy()
    if stats:
        worker_env.update(RENDER_FONT_STATS="1", RENDER_STAGE_TIMING="1")
    else:
        idle_guard(group + arm + "-before")
    previous = cpu_snapshot()
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    started = time.monotonic_ns()
    with open(directory/"log.txt", "wb") as log:
        subprocess.run(cli, env=worker_env, stdout=log, stderr=log, check=True,
                       preexec_fn=lambda: os.sched_setaffinity(0, {cpu}))
    elapsed = (time.monotonic_ns()-started)/1e6
    after = cpu_snapshot()
    end_usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms = 1000*((end_usage.ru_utime-usage.ru_utime)+(end_usage.ru_stime-usage.ru_stime))
    if not stats:
        _, steal = delta(previous, after, cpu)
        assert steal <= 1.0, (group, arm, "during steal", steal)
        idle_guard(group + arm + "-after")
    health = json.loads((directory/"health.json").read_text())
    ready = health.pop("elapsed_ms")
    assert health["ready_state"] == "complete" and not health["timed_out"], health
    (directory/"normalized.json").write_text(json.dumps(health, sort_keys=True))
    hashes = {f: hashlib.sha256((directory/f).read_bytes()).hexdigest()
              for f in ("image.png", "dom.html", "normalized.json")}
    row = dict(arm=arm, name=name, group=group, wall_ms=elapsed, cpu_ms=cpu_ms,
               ready_ms=ready, hashes=hashes)
    if stats:
        log = (directory/"log.txt").read_text()
        lines = [line for line in log.splitlines() if line.startswith("font-stats ")]
        assert lines, "missing actual SystemFontBackend counters"
        counters = dict((key, int(v)) for key, v in re.findall(r"(\w+)=(\d+)", lines[-1]))
        row["font_stats"] = counters
        row["stage_lines"] = [line for line in log.splitlines() if "stage" in line.lower()]
    print(json.dumps(row), flush=True)
    return row, directory

def equal_contents(a, b):
    for f in ("image.png", "dom.html", "normalized.json"):
        assert (a/f).read_bytes() == (b/f).read_bytes(), (f, a, b)

# Diagnostic counts isolated from uninstrumented clock comparison.
references = {}
for name in fixtures:
    a, ad = run("A", name, "stats", stats=True)
    b, bd = run("B", name, "stats", stats=True)
    equal_contents(ad, bd)
    references[name] = ad
    ac, bc = a["font_stats"], b["font_stats"]
    assert ac["measure_calls"] > bc["measure_calls"], (name, ac, bc)
    for counter in ("shape_calls", "shape_chars", "line_height_calls"):
        assert ac[counter] == bc[counter], (name, counter, ac, bc)

# Fresh processes, alternating order, full output equality for every arm.
results = []
for block in range(3):
    for index, arm in enumerate(("A", "B", "B", "A")):
        row, directory = run(arm, "dashboard", f"ab{block}-{index}")
        equal_contents(references["dashboard"], directory)
        results.append(row)
report = {arm: {key: statistics.median(r[key] for r in results if r["arm"] == arm)
                for key in ("wall_ms", "cpu_ms", "ready_ms")} for arm in ("A", "B")}
print("exact_results", json.dumps(report), flush=True)
(out/"summary.json").write_text(json.dumps({"medians": report, "rows": results}, indent=2))
