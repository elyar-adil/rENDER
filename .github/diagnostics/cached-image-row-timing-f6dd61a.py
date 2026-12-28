#!/usr/bin/env python3
"""Exact source A/B of cached image rows. Timing is not a production gate."""
import json, os, pathlib, re, statistics as st, subprocess, sys, time, hashlib, shutil
D=pathlib.Path(sys.argv[1])
D.mkdir(parents=True,exist_ok=False)
out=D/"evidence"
out.mkdir()
for name, command in [("rustc", ["rustc","-Vv"]),("uname",["uname","-a"]),("lscpu",["lscpu"])]:
    (out/f"{name}.txt").write_bytes(subprocess.check_output(command))
binary_dir=D/"binaries"
binary_dir.mkdir()
bins={"A":binary_dir/"baseline","B":binary_dir/"candidate"}
test="paint::raster::cached_image_row_tests::warmed_document_image_replay_measurement"
base="0266528627bfa164f2ee54a3f2a2e2303ca139c9"
raster=pathlib.Path("crates/render-core/src/paint/raster.rs")
test_file=pathlib.Path("crates/render-core/src/paint/raster/cached_image_row_tests.rs")
def git_blob(content):
    return subprocess.check_output(["git","hash-object","--stdin"],input=content).decode().strip()
def assert_blob(file, expected):
    assert git_blob(file.read_bytes())==expected, f"unexpected source {file}"
assert_blob(raster,"25d7c3f83b2225139d7bced9bccb5a11b9ff598c")
assert_blob(test_file,"b843876cea9ca6dd1c3c047f6a3833132dc95633")
original=test_file.read_text()
tail='''                "CACHED_IMAGE_WARM dpr={dpr} run={run} ns={elapsed} hash={expected_hash:016x}"
            );
        }
    }
}
'''
new_tail='''                "CACHED_IMAGE_WARM dpr={dpr} run={run} ns={elapsed} hash={expected_hash:016x}"
            );
        }
        // Diagnostic-only raw buffer, written after timing. Each timed frame
        // has already been compared to this entire expected Surface.
        if let Some(dir) = std::env::var_os("RENDER_CACHED_IMAGE_RAW_DIR") {
            let mut rgba = Vec::with_capacity(expected.pixels().len() * 4);
            for pixel in expected.pixels() {
                rgba.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
            }
            std::fs::write(std::path::PathBuf::from(dir).join(format!("dpr-{dpr}.rgba")), rgba)
                .expect("diagnostic raw evidence");
        }
    }
}
'''
assert original.endswith(tail) and original.count(tail)==1
augmented=original[:-len(tail)]+new_tail
test_file.write_text(augmented)
(out/"test-only-dump.patch").write_bytes(subprocess.check_output(["git","diff","--",str(test_file)]))
augmented_blob=git_blob(test_file.read_bytes())
print("identical augmented test blob",augmented_blob,flush=True)

def build(arm):
    assert git_blob(test_file.read_bytes())==augmented_blob
    stdout=out/f"{arm}-build.jsonl"; stderr=out/f"{arm}-build.log"
    with stdout.open("w") as a,stderr.open("w") as b:
        code=subprocess.call(["cargo","test","--locked","--release","-p","render-core","--lib","--no-run","--message-format=json"],stdout=a,stderr=b)
    if code:
        print(stderr.read_text()[-15000:],flush=True)
        raise RuntimeError(f"{arm} compile failed")
    paths=[]
    for line in stdout.read_text().splitlines():
        try:record=json.loads(line)
        except json.JSONDecodeError:continue
        if (record.get("reason")=="compiler-artifact" and record.get("executable")
            and record.get("profile",{}).get("test") and record.get("target",{}).get("name")=="render_core"):
            paths.append(record["executable"])
    if len(set(paths))!=1: raise RuntimeError(f"expected one core test executable, got {paths}")
    shutil.copy2(paths[0],bins[arm])
    print(arm,"production raster blob",git_blob(raster.read_bytes()),"binary sha256",hashlib.sha256(bins[arm].read_bytes()).hexdigest(),flush=True)

build("B")
baseline=subprocess.check_output(["git","show",f"{base}:{raster.as_posix()}"])
assert git_blob(baseline)=="b1abce63244a0ee9ceda05c352ce86870b5261a7"
marker=b"#[cfg(test)]\nmod color_filter_sparse_tests;"
assert baseline.count(marker)==1
raster.write_bytes(baseline.replace(marker,b"#[cfg(test)]\nmod cached_image_row_tests;\n"+marker))
assert git_blob(test_file.read_bytes())==augmented_blob
(out/"baseline-test-inclusion.patch").write_bytes(subprocess.check_output(["git","diff",base,"--",str(raster)]))
build("A")
control_rows=[]
for arm in ("A","B"):
    logfile=out/f"{arm}-release-controls.log"
    env=os.environ.copy()
    for key in ("RENDER_CACHED_IMAGE_RAW_DIR","RENDER_CACHED_IMAGE_MEASURE","RENDER_RASTER_PROFILE"):env.pop(key,None)
    with logfile.open("w") as log:
        code=subprocess.call([str(bins[arm]),"paint::raster::cached_image_row_tests","--test-threads=1","--nocapture"],env=env,stdout=log,stderr=subprocess.STDOUT)
    raw=logfile.read_text()
    if code or "6 passed; 0 failed" not in raw:
        print(raw[-5000:],flush=True)
        raise RuntimeError(f"{arm} control failure")
    rows=re.findall(r"(OFFSCREEN_(?:DOCUMENT|SCROLL|ROTATED|COLD_BAND)[^\n]*|CACHED_IMAGE_WARM[^\n]*|CACHED_IMAGE_SCALAR[^\n]*)",raw)
    control_rows.append([re.sub(r" ns=\d+"," ns=<time>",line) for line in rows])
    print(arm,"6 exact controls; matched evidence rows",len(rows),flush=True)
assert len(control_rows[0])==31 and control_rows[0]==control_rows[1],"control hashes/counters differ"
print("all control hashes and counters equal; start guarded timing",flush=True)
def snapshot():
    rows={}
    for l in pathlib.Path("/proc/stat").read_text().splitlines():
        f=l.split()
        if f and f[0].startswith("cpu"):
            rows[f[0]]=list(map(int,f[1:9]))
    return rows
def delta(a,b,key):
    d=[y-x for x,y in zip(a[key],b[key])]
    if sum(d)<=0 or min(d)<0: raise RuntimeError("invalid /proc/stat counter")
    busy=sum(d[:3])+sum(d[5:7])
    return {"ticks":sum(d),"busy_ticks":busy,"steal_ticks":d[7],
            "busy_pct":100*busy/sum(d),"steal_pct":100*d[7]/sum(d)}
a=snapshot(); time.sleep(5); b=snapshot()
pre={k:delta(a,b,f"cpu{k}") for k in sorted(os.sched_getaffinity(0))}
(out/"preflight.json").write_text(json.dumps(pre,indent=2))
eligible=[(v["steal_pct"],v["busy_pct"],k) for k,v in pre.items() if v["steal_pct"]<=1 and v["busy_pct"]<=5]
if not eligible:
    print("REJECT: no quiet core",json.dumps(pre))
    sys.exit(2)
core=min(eligible)[2]; print("preflight",core,pre[core],flush=True)
records=[]; initial=snapshot()
env=os.environ.copy(); env["RENDER_CACHED_IMAGE_MEASURE"]="1"
env.pop("RENDER_RASTER_PROFILE",None)
raw_reference={}
raw_digests={}
for index, arm in enumerate("ABBA"*3):
    label=f"{index:02d}-{arm}"
    a=snapshot()
    log=out/(label+".log"); metrics=out/(label+".time")
    raw_dir=out/"raw"/label
    raw_dir.mkdir(parents=True)
    arm_env=env.copy()
    arm_env["RENDER_CACHED_IMAGE_RAW_DIR"]=str(raw_dir)
    started=time.monotonic()
    with log.open("w") as f:
        proc=subprocess.Popen(["taskset","-c",str(core),str(bins[arm]),test,"--exact","--nocapture","--test-threads=1"],env=arm_env,stdout=f,stderr=subprocess.STDOUT)
        _,status,usage=os.wait4(proc.pid,0)
        proc.returncode=os.waitstatus_to_exitcode(status)
    elapsed=time.monotonic()-started
    metric={"rss_kib":usage.ru_maxrss,"user_s":usage.ru_utime,"sys_s":usage.ru_stime,"elapsed_s":elapsed}
    metrics.write_text(json.dumps(metric))
    b=snapshot()
    raw=log.read_text()
    if proc.returncode or "1 passed; 0 failed" not in raw:
        raise RuntimeError(f"{label} correctness failed: {raw[-1000:]}")
    match=re.findall(r"CACHED_IMAGE_WARM dpr=([\d.]+) run=(\d+) ns=(\d+) hash=([0-9a-f]+)",raw)
    if len(match)!=72:raise RuntimeError(f"{label} incomplete samples")
    data={}
    for dpr,run,ns,h in match:
        data.setdefault(dpr,{})[int(run)]=(int(ns),h)
    if any(len(v)!=24 for v in data.values()):raise RuntimeError("duplicate or absent frames")
    for dpr,size in [("1",320*180*4),("1.5",480*270*4),("2",640*360*4)]:
        raw_bytes=(raw_dir/f"dpr-{dpr}.rgba").read_bytes()
        if len(raw_bytes)!=size: raise RuntimeError("unexpected raw buffer size")
        old_raw=raw_reference.setdefault(dpr,raw_bytes)
        if old_raw!=raw_bytes:raise RuntimeError(f"raw pixels changed on {label} DPR{dpr}")
        raw_digests[f"{label}/{dpr}"]=hashlib.sha256(raw_bytes).hexdigest()
    record={"arm":arm,"label":label,"data":data,"metrics":metric,"guard":delta(a,b,f"cpu{core}")}
    records.append(record)
    print(label,record["guard"],metric,flush=True)
    (out/"records.json").write_text(json.dumps(records))
final=snapshot()
overall=delta(initial,final,f"cpu{core}")
own=sum(float(r["metrics"]["user_s"])+float(r["metrics"]["sys_s"]) for r in records)
hz=os.sysconf("SC_CLK_TCK")
overall["busy_seconds"]=overall["busy_ticks"]/hz
overall["process_cpu_seconds"]=own
overall["unaccounted_busy_seconds"]=max(0,overall["busy_seconds"]-own)
valid=overall["steal_pct"]<=1.0 and not any(r["guard"]["steal_ticks"]>0 for r in records) and overall["unaccounted_busy_seconds"]<=max(.08,own*.1)
summary={"guard":overall,"valid":valid,"paired":{},"exact_raw_bytes":raw_digests,"rss_kib_instrumented_not_a_memory_claim":{}}
for arm in "AB":
    summary["rss_kib_instrumented_not_a_memory_claim"][arm]=[int(r["metrics"]["rss_kib"]) for r in records if r["arm"]==arm]
for dpr in ("1","1.5","2"):
    pairs=[]
    for block in range(3):
        r=records[block*4:block*4+4]
        for a,b in [(r[0],r[1]),(r[3],r[2])]:
            for k in range(24):
                old,ha=a["data"][dpr][k]; new,hb=b["data"][dpr][k]
                if ha!=hb:raise RuntimeError("raw hash changed")
                pairs.append((old,new,ha))
    old=st.median(x for x,y,h in pairs); new=st.median(y for x,y,h in pairs)
    summary["paired"][dpr]={"n":len(pairs),"old_median_us":old/1000,"new_median_us":new/1000,
                             "paired_delta_median_us":st.median(y-x for x,y,h in pairs)/1000,
                             "faster":sum(y<x for x,y,h in pairs),"hashes":sorted(set(h for x,y,h in pairs))}
(out/"summary.json").write_text(json.dumps(summary,indent=2))
print(json.dumps(summary,indent=2))
if not valid:sys.exit(3)
