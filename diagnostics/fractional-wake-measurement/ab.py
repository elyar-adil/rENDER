#!/usr/bin/env python3
import json
import os
import pathlib
import re
import resource
import subprocess
import sys
import time

binary = pathlib.Path(sys.argv[1]).resolve()
out = pathlib.Path(sys.argv[2]).resolve()
out.mkdir(parents=True, exist_ok=True)
test = "compositor::fractional_tests::actual_fractional_worker_matrix_matches_full_raw_reference"

def snapshot():
    result = {}
    with open("/proc/stat") as f:
        for line in f:
            v = line.split()
            if v and re.fullmatch(r"cpu[0-9]+", v[0]):
                result[int(v[0][3:])] = [int(x) for x in v[1:9]]
    return result

def delta(a, b, cpu):
    v = [y-x for x,y in zip(a[cpu], b[cpu])]
    total = sum(v)
    assert total > 0 and all(x >= 0 for x in v), v
    return (100*(total-v[3]-v[4])/total, 100*v[7]/total)

allowed = sorted(os.sched_getaffinity(0))
a = snapshot()
time.sleep(1)
b = snapshot()
choices = sorted((delta(a,b,cpu),cpu) for cpu in allowed)
choices = [(stats,cpu) for stats,cpu in choices if stats[0] <= 5 and stats[1] <= 1]
assert len(choices) >= 2, "two idle cores unavailable"
cpus = {cpu for _,cpu in choices[:2]}
print("measurement CPUs", sorted(cpus), "initial", choices[:2], flush=True)

def guard(label):
    a = snapshot()
    time.sleep(1)
    b = snapshot()
    vals = {cpu:delta(a,b,cpu) for cpu in cpus}
    print("quiet",label,vals,flush=True)
    assert all(busy <= 5 and steal <= 1 for busy,steal in vals.values()), vals

def quantile(values):
    values = sorted(values)
    return [values[len(values)//2],values[min(len(values)*95//100,len(values)-1)]]

raw_re = re.compile(r"FRACTIONAL_WORKER fixture=(\S+) dpr=(\S+) index=(\d+) offset_css=(\S+) physical=(\S+) fractional=(\S+) old_mismatch=(\d+) mismatch=(\d+) bands_delta=(\d+) full_us=(\d+) old_band_us=(\d+) candidate_worker_us=(\d+) geometry=(\d+) health_exact=(\S+)")
control_re = re.compile(r"FRACTIONAL_INTEGER_CONTROL fixture=(\S+) dpr=(\S+) index=(\d+) offset_css=(\S+) exact_pixels=(\S+) exact_band_work=(\S+) old_us=(\d+) candidate_us=(\d+)")

results = []
reference = None
for i, mode in enumerate(("poll","wake","wake","poll")):
    guard(f"{i}-{mode}-before")
    env = {k:v for k,v in os.environ.items() if not k.startswith("RENDER_")}
    env["RENDER_FRACTIONAL_WAIT_DIAGNOSTIC"] = mode
    before = snapshot()
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    path = out / f"{i}-{mode}.log"
    with path.open("wb") as log:
        p = subprocess.run([str(binary), test, "--exact", "--nocapture", "--test-threads=1"],
                           env=env, stdout=log, stderr=log,
                           preexec_fn=lambda: os.sched_setaffinity(0,cpus))
    after = snapshot()
    wall = time.monotonic()-start
    end = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_seconds = end.ru_utime-usage.ru_utime+end.ru_stime-usage.ru_stime
    assert all(delta(before,after,cpu)[1] <= 1 for cpu in cpus), "steal during test"
    guard(f"{i}-{mode}-after")
    log = path.read_text()
    assert f"FRACTIONAL_MEASUREMENT_WAIT_MODE={mode}" in log, mode
    raw = raw_re.findall(log)
    controls = control_re.findall(log)
    assert len(raw) == 144 and len(controls) == 72, (mode,len(raw),len(controls))
    assert all(r[7]=="0" and r[13]=="true" for r in raw), mode
    assert all(r[4]=="true" and r[5]=="true" for r in controls), mode
    assert any(r[5]=="true" and int(r[6])>0 for r in raw), "fractional mismatch control"
    signature = ([r[:9]+r[12:] for r in raw],[r[:6] for r in controls])
    if reference is None:
        reference = signature
    else:
        assert reference == signature, "mode changed exact raw/geometry/band/health work"
    old = quantile([int(r[6]) for r in controls])
    worker = quantile([int(r[7]) for r in controls])
    median_ok = worker[0] <= old[0]*103//100+80
    p95_ok = worker[1] <= old[1]*110//100+250
    assert (p.returncode == 0) == (median_ok and p95_ok), (mode,p.returncode,old,worker)
    if p.returncode != 0:
        assert "integer band median regression" in log or "integer band p95 regression" in log, "unexpected failure"
    else:
        assert "FRACTIONAL_WORKER_COMPLETE" in log, "completion missing"
    cold = [{"fixture":r[0],"dpr":r[1],"old_us":int(r[6]),"worker_us":int(r[7])}
            for r in controls if r[2]=="0"]
    row = dict(arm=mode, index=i, old_median_us=old[0],old_p95_us=old[1],
               worker_median_us=worker[0],worker_p95_us=worker[1],
               median_gate=median_ok,p95_gate=p95_ok,exit_code=p.returncode,
               raw_exact=144,integer_exact=72,wall_seconds=wall,cpu_seconds=cpu_seconds,cold=cold)
    results.append(row)
    print(json.dumps(row),flush=True)
(out/"summary.json").write_text(json.dumps(results,indent=2))
