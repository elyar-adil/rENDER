#!/usr/bin/env python3
"""Measurement-only exact cold feed differential; no production gate changes."""
import filecmp
import hashlib
import json
import os
import pathlib
import re
import resource
import subprocess
import sys
import time
import statistics

base, candidate, evidence = map(pathlib.Path, sys.argv[1:])
evidence.mkdir(parents=True, exist_ok=False)
cpus = sorted(os.sched_getaffinity(0))[:2]
assert len(cpus) == 2, "two independent allowed CPUs required"
mask = ",".join(map(str, cpus))
def sample():
    result = {}
    for line in pathlib.Path("/proc/stat").read_text().splitlines():
        xs = line.split()
        if xs[0] in {f"cpu{c}" for c in cpus}:
            result[int(xs[0][3:])] = list(map(int, xs[1:9]))
    assert set(result) == set(cpus)
    return result
def delta(a,b):
    out = {}
    for cpu in cpus:
        d = [y-x for x,y in zip(a[cpu],b[cpu])]
        assert min(d) >= 0 and sum(d) > 0
        total = sum(d)
        out[cpu] = {"busy": (total - d[3] - d[4] - d[7])/total, "steal": d[7]/total}
    return out
def guard(label):
    a=sample()
    time.sleep(1)
    levels=delta(a,sample())
    print("QUIET",label,json.dumps(levels),flush=True)
    assert all(x["busy"] <= .05 and x["steal"] <= .01 for x in levels.values()), "quiet guard failed"
def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f,"sha256").hexdigest()

assert sha(base) != sha(candidate), "distinct exact source binaries required"
print("BINARIES",sha(base),sha(candidate),"CPUS",mask,flush=True)
font = pathlib.Path("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf")
assert font.is_file()
reference = None
runs=[]
for i,arm in enumerate("ABBABAAB"):
    guard(f"before-{i}-{arm}")
    raw = evidence/f"{i}-{arm}-raw"
    raw.mkdir()
    env = os.environ.copy()
    env["COLD_BAND_RAW_DIR"] = str(raw)
    env["RENDER_GRID_PROFILE_FONT"] = str(font)
    log = evidence/f"{i}-{arm}.log"
    stats = evidence/f"{i}-{arm}.time"
    start=sample()
    with log.open("w") as f:
        subprocess.run(["/usr/bin/time","-f","rss_kib=%M user_s=%U sys_s=%S wall_s=%e","-o",str(stats),"taskset","-c",mask,str(base if arm=="A" else candidate),"document::cold_band_input_attribution::cold_band_input_attribution","--ignored","--exact","--nocapture"],env=env,stdout=f,stderr=subprocess.STDOUT,check=True)
    usage=delta(start,sample())
    print("DURING",i,arm,json.dumps(usage),flush=True)
    assert all(x["steal"] <= .01 for x in usage.values()), "measurement steal guard failed"
    guard(f"after-{i}-{arm}")
    frames={}
    pages={}
    for line in log.read_text().splitlines():
        if line.startswith("PREFETCH_PAGE_RESULT "):
            d=dict(v.split("=") for v in line.split()[1:])
            key=(d.pop("case"),d.pop("dpr"))
            assert key not in pages and d["layout_diag"]=="0" and d["raster_diag"]=="0"
            pages[key] = {k:int(v) for k,v in d.items() if k not in {"wall_us","layout_us","raster_us"}}
        if line.startswith("PREFETCH_FRAME_END "):
            d=dict(v.split("=") for v in line.split()[1:])
            key=(d.pop("case"),d.pop("dpr"),d.pop("offset"))
            assert key not in frames and d["exact_pixels"]=="0"
            frames[key]={k:int(v) for k,v in d.items()}
    assert len(frames)==20 and len(pages)==4, "missing actual raw frames or page controls"
    files=sorted(raw.glob("*.rgba"))
    assert len(files)==20
    if reference is None:
        reference=raw
    else:
        for produced in files:
            old=reference/produced.name
            assert old.is_file() and filecmp.cmp(old,produced,shallow=False), ("raw mismatch",produced.name)
            produced.unlink()
        raw.rmdir()
    expected=next((r for r in runs if r["arm"]=="A"),None)
    if expected:
        assert pages==expected['pages'], 'layout or diagnostic control changed'
        for key,frame in frames.items():
            controls=lambda f:{k:v for k,v in f.items() if k not in {"wall_us","pair_delta"}}
            assert controls(frame)==controls(expected["frames"][key]), ("cache work changed",key)
    pairs=sum(v["pair_delta"] for v in frames.values())
    assert (pairs==0 if arm=="A" else pairs>0), ("parallel path not exercised",arm,pairs)
    measured=dict(v.split("=") for v in stats.read_text().split())
    print("ARM",i,arm,"pairs",pairs,"process",measured,flush=True)
    runs.append({"arm":arm,"frames":frames,"pages":pages,"process":measured})
for key in runs[0]["frames"]:
    a=[r["frames"][key]["wall_us"] for r in runs if r["arm"]=="A"]
    b=[r["frames"][key]["wall_us"] for r in runs if r["arm"]=="B"]
    print("FRAME",key,"A",a,"B",b,"median_A_us",statistics.median(a),"median_B_us",statistics.median(b),flush=True)
for arm in "AB":
    rs=[r for r in runs if r["arm"]==arm]
    print("TOTAL",arm,"scroll_us",[sum(f["wall_us"] for f in r["frames"].values()) for r in rs],"rss_kib",[int(r["process"]["rss_kib"]) for r in rs],flush=True)
assert reference is not None
for path in reference.glob("*.rgba"):
    print("RAW_SHA256",path.name,sha(path),flush=True)
    path.unlink()
reference.rmdir()
print("COLD_PARALLEL_DIFFERENTIAL_COMPLETE arms=8 exact_raw_frames=160",flush=True)
