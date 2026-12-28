#!/usr/bin/env python3
"""Single-run compositor diagnostic; never an acceptance or speedup gate."""
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time

OUT = Path(sys.argv[1])
OUT.mkdir(parents=True, exist_ok=True)
PROFILES = ("debug", "release")
TEST = "compositor::fractional_tests::diagnostic_rotated_integer_cpu_and_wait"
CONTROLS = (
    "compositor::fractional_tests::actual_fractional_cpu_raster_cancellation_does_not_publish",
    "compositor::fractional_tests::invalid_physical_offsets_and_missing_exact_scene_fail_closed",
    "compositor::tests::cancel_after_check_never_presents_or_publishes",
)

def snapshot():
    rows = {}
    with open("/proc/stat", encoding="ascii") as f:
        for line in f:
            fields = line.split()
            if fields and fields[0].startswith("cpu"):
                rows[fields[0]] = [int(x) for x in fields[1:9]]
    return rows

def interval(before, after, cpu):
    ticks = [b-a for a,b in zip(before[cpu], after[cpu])]
    total = sum(ticks)
    if total <= 0 or min(ticks) < 0:
        raise RuntimeError("invalid CPU counters")
    busy = sum(ticks[:3]) + sum(ticks[5:7])
    return {"ticks": total, "busy_pct": 100*busy/total, "steal_pct": 100*ticks[7]/total}

def select_quiet_core(profile):
    before = snapshot()
    time.sleep(5)
    after = snapshot()
    samples = {cpu:interval(before,after,f"cpu{cpu}") for cpu in sorted(os.sched_getaffinity(0))}
    print(f"{profile} preflight {json.dumps(samples)}", flush=True)
    (OUT / f"{profile}-preflight.json").write_text(json.dumps(samples,indent=2))
    eligible = [(values["steal_pct"], values["busy_pct"], cpu) for cpu, values in samples.items()
                if values["steal_pct"] <= 1.0 and values["busy_pct"] <= 5.0]
    if not eligible:
        raise RuntimeError("quiet-core guard rejected this host; no rerun")
    return min(eligible)[2]

def build(profile):
    command = ["cargo", "test", "--locked", "-p", "render-browser", "--lib",
               "--no-run", "--message-format=json"]
    if profile == "release":
        command.append("--release")
    with (OUT / f"{profile}-build.jsonl").open("w") as stdout, (OUT / f"{profile}-build.log").open("w") as stderr:
        code = subprocess.call(command, stdout=stdout, stderr=stderr)
    if code:
        print((OUT / f"{profile}-build.log").read_text()[-16000:], flush=True)
        raise RuntimeError(f"{profile} compile failed: {code}")
    paths = []
    for line in (OUT / f"{profile}-build.jsonl").read_text().splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        if (record.get("reason") == "compiler-artifact" and record.get("executable")
            and record.get("profile", {}).get("test")
            and record.get("target", {}).get("name") == "render_browser"):
            paths.append(record["executable"])
    if len(set(paths)) != 1:
        raise RuntimeError(f"expected one exact render_browser harness, got {paths}")
    return paths[0]

def parse(profile, log):
    rows = []
    for line in (OUT / log).read_text().splitlines():
        if "WORKER_DIAG fixture=" not in line:
            continue
        content = line.split("WORKER_DIAG ",1)[1]
        row = dict(word.split("=",1) for word in content.split())
        assert row["pixels"] == "exact"
        for name in ("perm","index","arm","wall_ns","cpu_ns","queue_ns","outer_ns","last_bands","retained_bytes"):
            row[name] = int(row[name])
        rows.append(row)
    groups = {}
    for row in rows:
        key = tuple(row[name] for name in ("fixture","dpr","perm","index"))
        arm = row["arm"]
        if arm in groups.setdefault(key, {}):
            raise RuntimeError(f"duplicate sample {key}: {arm}")
        groups[key][arm] = row
    if len(groups)!=216 or len(rows)!=648 or any(set(arms)!={0,1,2} for arms in groups.values()):
        raise RuntimeError(f"incomplete triplets: {len(groups)} / {len(rows)}")
    for arms in groups.values():
        assert len({r["last_bands"] for r in arms.values()})==1
        assert len({r["retained_bytes"] for r in arms.values()})==1
    def pct95(values):
        return sorted(values)[(len(values)*95)//100]
    def info(values):
        return {"median_us":round(statistics.median(values)/1000,3),
                "p95_us":round(pct95(values)/1000,3)}
    def summarize(triplets):
        result = {"n":len(triplets)}
        for arm in range(3):
            result[str(arm)] = {field:info([triplet[arm][field] for triplet in triplets])
                for field in ("wall_ns", "cpu_ns", "queue_ns", "outer_ns")}
            result[str(arm)]["unexplained_wall_minus_cpu_minus_queue_ns"] = info(
                [t[arm]["wall_ns"] - t[arm]["cpu_ns"] - t[arm]["queue_ns"] for t in triplets])
        result["token_minus_no_token"] = {field:info([t[1][field]-t[0][field] for t in triplets]) for field in ("wall_ns","cpu_ns","queue_ns")}
        result["worker_minus_token"] = {field:info([t[2][field]-t[1][field] for t in triplets]) for field in ("wall_ns","cpu_ns","queue_ns")}
        return result
    summaries = {"all":summarize(list(groups.values()))}
    for (fixture,dpr,_,_) in groups:
        for phase in ("warm","cold"):
            key = f"{fixture}/{dpr}/{phase}"
            if key in summaries:
                continue
            subset = [v for k,v in groups.items() if k[:2] == (fixture,dpr)
                      and (v[0]["last_bands"] == 0) == (phase == "warm")]
            if subset:
                summaries[key] = summarize(subset)
    for phase in ("warm","cold"):
        subset = [v for v in groups.values() if (v[0]["last_bands"]==0)==(phase=="warm")]
        if subset: summaries[phase] = summarize(subset)
    (OUT / f"{profile}-summary.json").write_text(json.dumps(summaries,indent=2))
    for key in ("all","warm","cold","fixed_sticky/1.5/warm","fixed_sticky/2/warm"):
        if key in summaries:
            print(f"{profile} {key}: {json.dumps(summaries[key])}",flush=True)

def run(profile):
    binary = build(profile)
    for index, control in enumerate(CONTROLS):
        logfile = OUT / f"{profile}-control-{index}.log"
        with logfile.open("w") as log:
            code = subprocess.call([binary, control, "--exact", "--nocapture", "--test-threads=1"], stdout=log, stderr=subprocess.STDOUT)
        print(logfile.read_text()[-4000:], flush=True)
        if code or "1 passed; 0 failed" not in logfile.read_text():
            raise RuntimeError("original cancellation/invalid control failed")
    core = select_quiet_core(profile)
    before = snapshot()
    (OUT / f"{profile}-before.json").write_text(json.dumps(before))
    with (OUT / f"{profile}-triplets.log").open("w") as log:
        code = subprocess.call(["taskset","-c",str(core),binary,TEST,"--exact","--ignored","--nocapture","--test-threads=1"], stdout=log,stderr=subprocess.STDOUT)
    after = snapshot()
    (OUT / f"{profile}-after.json").write_text(json.dumps(after))
    guard = interval(before, after, f"cpu{core}")
    guard["core"] = core
    guard["valid_steal_guard"] = guard["steal_pct"] <= 1.0
    try:
        guard["kernel_sched_schedstats"] = Path("/proc/sys/kernel/sched_schedstats").read_text().strip()
    except OSError:
        guard["kernel_sched_schedstats"] = "unavailable"
    (OUT / f"{profile}-guard.json").write_text(json.dumps(guard,indent=2))
    print(f"{profile} guard: {json.dumps(guard)}", flush=True)
    if code:
        print((OUT / f"{profile}-triplets.log").read_text()[-10000:], flush=True)
        raise RuntimeError(f"diagnostic correctness failed: {code}")
    parse(profile, f"{profile}-triplets.log")
    if not guard["valid_steal_guard"]:
        raise RuntimeError("measurement steal guard failed; raw retained, timing inconclusive, no rerun")
    print(f"{profile}: complete exact triples, steal guard passed; investigate CPU vs wall, not a production gate.",flush=True)

for profile in PROFILES:
    run(profile)
