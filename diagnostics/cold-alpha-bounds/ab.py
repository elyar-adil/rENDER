#!/usr/bin/env python3
"""Guarded exact actual core and native retained alpha-scan comparison."""
import hashlib
import json
import os
import pathlib
import re
import resource
import shutil
import statistics
import subprocess
import sys
import time

binaries=pathlib.Path(sys.argv[1]).resolve()
fixture=pathlib.Path(sys.argv[2]).resolve()
root=pathlib.Path(sys.argv[3]).resolve()
root.mkdir(parents=True,exist_ok=True)
current=root/"current"; current.mkdir()
core=current/"core";core.mkdir()
reference=root/"reference"
reference.mkdir()
env={k:v for k,v in os.environ.items() if not k.startswith("RENDER_")}
def snapshot():
    result={}
    for line in pathlib.Path("/proc/stat").read_text().splitlines():
        fields=line.split()
        if fields and re.fullmatch(r"cpu[0-9]+",fields[0]):
            result[int(fields[0][3:])]=[int(v) for v in fields[1:9]]
    return result
def delta(a,b,cpu):
    v=[y-x for x,y in zip(a[cpu],b[cpu])]
    total=sum(v)
    assert total>0 and all(x>=0 for x in v),(cpu,v)
    return 100*(total-v[3]-v[4])/total,100*v[7]/total
a=snapshot();time.sleep(1);b=snapshot()
choices=sorted((delta(a,b,cpu),cpu) for cpu in os.sched_getaffinity(0))
choices=[(stats,cpu) for stats,cpu in choices if stats[0]<=5 and stats[1]<=1]
assert choices,"no quiet selectable CPU"
initial,cpu=choices[0]
print("selected",cpu,initial,flush=True)
def guard(name):
    a=snapshot();time.sleep(1);b=snapshot()
    busy,steal=delta(a,b,cpu)
    print("quiet",name,"busy",busy,"steal",steal,flush=True)
    assert busy<=5 and steal<=1,(name,busy,steal)
def run(cli, extra_env, log, name):
    child_env=env.copy();child_env.update(extra_env)
    before=snapshot()
    usage=resource.getrusage(resource.RUSAGE_CHILDREN)
    started=time.monotonic_ns()
    with log.open("wb") as f:
        subprocess.run([str(c) for c in cli],env=child_env,stdout=f,stderr=f,
                       preexec_fn=lambda:os.sched_setaffinity(0,{cpu}),check=True)
    wall=(time.monotonic_ns()-started)/1e6
    after=snapshot()
    end=resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms=1000*(end.ru_utime-usage.ru_utime+end.ru_stime-usage.ru_stime)
    _,steal=delta(before,after,cpu)
    print("during",name,"steal",steal,flush=True)
    assert steal<=1,(name,steal)
    return wall,cpu_ms
def exact_files(directory,label,names):
    reference_dir=reference/label
    if not reference_dir.exists():
        reference_dir.mkdir()
        for f in names:
            shutil.copy2(directory/f,reference_dir/f)
    else:
        assert sorted(p.name for p in reference_dir.iterdir())==sorted(names)
        for f in names:
            assert (reference_dir/f).read_bytes()==(directory/f).read_bytes(),(label,f)
def native(arm,label,debug):
    mode="debug" if debug else "normal"
    folder=current/mode;folder.mkdir(exist_ok=True)
    dump=folder/"scroll";dump.mkdir(exist_ok=True)
    extra={}
    if debug:
        extra=dict(RENDER_DEBUG_COMPOSITOR="1",RENDER_DEBUG_COMPOSITOR_SCROLL="1",
                   RENDER_DEBUG_COMPOSITOR_COMPARE="1",RENDER_DEBUG_COMPOSITOR_DUMP=str(dump))
    log=root/f"{label}-{mode}.log"
    wall,cpu_ms=run([binaries/f"native-{arm}","--url",fixture,"--width","640","--height","480","--dpr","2",
                    "--wait-ms","10000","--out",folder/"image.png","--dump-dom",folder/"dom.html",
                    "--health",folder/"health.json","--fail-on-timeout"],extra,log,label+"-"+mode)
    health=json.loads((folder/"health.json").read_text())
    ready=health.pop("elapsed_ms")
    assert health["ready_state"]=="complete" and not health["timed_out"],health
    (folder/"normalized.json").write_text(json.dumps(health,sort_keys=True))
    exact_files(folder,mode,["image.png","dom.html","normalized.json"])
    row=dict(wall_ms=wall,cpu_ms=cpu_ms,ready_ms=ready)
    if debug:
        text=log.read_text()
        scroll=re.findall(r"compositor scroll16 median_us=(\d+) p95_us=(\d+) max_us=(\d+)",text)
        controls=re.findall(r"compositor scroll=(\S+) mismatched_pixels=(\d+) max_channel_delta=(\d+) composited_us=\d+ bounds=(.*?) samples=",text)
        assert len(scroll)==1 and len(controls)==3,(scroll,controls)
        names=sorted(p.name for p in dump.glob("*.png"))
        assert len(names)==6,names
        exact_files(dump,"native-scroll",names)
        row["scroll_median_us"],row["scroll_p95_us"],row["scroll_max_us"]=[int(x) for x in scroll[0]]
        row["controls"]=controls
    return row
results=[]
reference_stats=None
reference_native=None
for block in range(3):
    for index,arm in enumerate(("A","B","B","A")):
        label=f"{block}-{index}-{arm}"
        guard(label+"-before")
        log=root/f"{label}-core.log"
        run([binaries/f"core-{arm}","document::cold_fixed_trim_measurement::cold_fixed_trim_measurement",
             "--exact","--ignored","--nocapture","--test-threads=1"],
            {"RENDER_GRID_PROFILE_FONT":"/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
             "RENDER_GRID_PROFILE_OUT":str(core)},log,label+"-core")
        files=sorted(p.name for p in core.iterdir() if p.suffix in (".rgba",".txt"))
        assert len(files)==32,len(files)
        exact_files(core,"core",files)
        text=log.read_text()
        scroll=re.findall(r"GRID_CASE_SCROLL name=(\S+) offset=(\S+) exact_pixel_differences=(\d+) bands=(\d+) render_us=(\d+)",text)
        stats=re.findall(r"TRIM_CACHE_STATS name=(\S+) offset=(\S+) frames=(\d+) rasterized=(\d+) last=(\d+) cached_bands=(\d+) cached_bytes=(\d+) evicted=(\d+)",text)
        assert len(scroll)==12 and all(r[2]=="0" for r in scroll),scroll
        assert len(stats)==12,stats
        if reference_stats is None:
            reference_stats=stats
        else:
            assert reference_stats==stats,"retained cache geometry/work changed"
        page=re.findall(r"GRID_CASE_RESULT name=(\S+) parse_us=\d+ wall_us=(\d+) style_us=\d+ formatting_us=\d+ layout_us=(\d+) display_us=\d+ raster_us=(\d+) fragments=\d+ layout_diag=(\d+) raster_diag=(\d+)",text)
        assert len(page)==4 and all(r[4:]==("0","0") for r in page),page
        normal=native(arm,label,False)
        debug=native(arm,label,True)
        if reference_native is None:
            reference_native=debug["controls"]
        else:
            assert reference_native==debug["controls"],"actual native scroll controls changed"
        guard(label+"-after")
        row=dict(label=label,arm=arm,cold={r[0]:int(r[4]) for r in scroll if r[1]=="0"},
                 warm={r[0]+"-"+r[1]:int(r[4]) for r in scroll if r[1]!="0"},
                 page={r[0]:[int(r[1]),int(r[2]),int(r[3])] for r in page},
                 native_normal=normal,native_debug=debug)
        results.append(row)
        print(json.dumps(row),flush=True)
summary={}
for arm in ("A","B"):
    rows=[r for r in results if r["arm"]==arm]
    summary[arm]=dict(cold={case:statistics.median(r["cold"][case] for r in rows) for case in rows[0]["cold"]},
                      warm={case:statistics.median(r["warm"][case] for r in rows) for case in rows[0]["warm"]},
                      native_normal={key:statistics.median(r["native_normal"][key] for r in rows) for key in ("wall_ms","cpu_ms","ready_ms")},
                      native_debug={key:statistics.median(r["native_debug"][key] for r in rows) for key in ("scroll_median_us","scroll_p95_us","scroll_max_us")})
print("MATCHED_MEDIANS",json.dumps(summary),flush=True)
(root/"summary.json").write_text(json.dumps({"medians":summary,"rows":results,"cache_stats":reference_stats,"native_scroll_controls":reference_native},indent=2))
manifest=[]
for path in sorted(reference.rglob("*")):
    if path.is_file():
        manifest.append(hashlib.sha256(path.read_bytes()).hexdigest()+"  "+str(path.relative_to(reference)))
(root/"exact-output-sha256.txt").write_text("\n".join(manifest)+"\n")
