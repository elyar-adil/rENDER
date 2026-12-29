"""Same physical held-HTTP oracle, exact baseline/new ABBA and BAAB.
No private pages, no synthetic replacement of actual native pixels.
"""
import json,os,re,statistics,subprocess,sys,time
from pathlib import Path

base,new,oracle,output=map(Path,sys.argv[1:5])
output.mkdir(parents=True,exist_ok=True)

def cpu_snapshot():
    with open("/proc/stat") as stream:
        return [int(v) for v in stream.readline().split()[1:]]
def steal_percent(before,after):
    delta=[b-a for a,b in zip(before,after)]
    return 100*delta[7]/max(sum(delta[:8]),1)
def run(label,group,index):
    folder=output/f"group-{group}"/f"{index}-{label}"
    folder.mkdir(parents=True)
    env=dict(os.environ,RENDER_PIPELINE_WAKE_TRACE="1")
    before=cpu_snapshot()
    start=time.perf_counter()
    completed=subprocess.run(
        ["xvfb-run","-a","-s","-screen 0 1280x900x24 -nolisten tcp",
         "/usr/bin/python3",str(oracle),str(base if label=="base" else new),str(folder)],
        env=env,capture_output=True,text=True,timeout=90
    )
    elapsed=time.perf_counter()-start
    steal=steal_percent(before,cpu_snapshot())
    (folder/"oracle.stdout.log").write_text(completed.stdout)
    (folder/"oracle.stderr.log").write_text(completed.stderr)
    assert completed.returncode==0,(label,group,completed.stdout,completed.stderr)
    records=[]
    for line in completed.stdout.splitlines():
        try: row=json.loads(line)
        except json.JSONDecodeError: continue
        if isinstance(row,dict) and row.get("browser")=="rENDER": records.append(row)
    assert len(records)==1,records
    row=records[0]
    assert row["window"]==[1180,780] and row["stable_prefix_pixels"]==34000,row
    assert row["css_blocked_unstyled"] and row["three_frames_before_eof"] and row["tail_rendered"] and row["tail_withheld_at_native_first_pixel"],row
    assert row["duplicate_css"]==row["duplicate_image"]==0 and sorted(row["requests"])==["/index","/pic","/style"],row
    log=(folder/"rENDER-browser.log").read_text()
    lags=[int(x) for x in re.findall(r"pipeline-ready delivery_us=(\d+)",log)]
    assert bool(lags)==(label=="new"),(label,lags)
    row.update(label=label,wall_s=elapsed,steal_pct=steal,quiet=steal<=1.0,loadavg=list(os.getloadavg()),event_count=len(lags),event_delivery_us=lags)
    print(json.dumps(row),flush=True)
    return row

groups=[]
for group in range(4):
    order=["base","new","new","base"] if group%2==0 else ["new","base","base","new"]
    rows=[run(label,group,index) for index,label in enumerate(order)]
    groups.append({"id":group,"all_quiet":all(row["quiet"] for row in rows),"rows":rows})
    (output/"paired-raw.json").write_text(json.dumps(groups,indent=2))

summary={"groups":len(groups),"quiet_groups":sum(g["all_quiet"] for g in groups),"exact_native_frames":sum(len(g["rows"]) for g in groups)*4}
for metric in ("after_css_release_ms","image_after_release_ms","dom_after_release_ms"):
    per_group=[]
    for g in groups:
        median=lambda label: statistics.median(row[metric] for row in g["rows"] if row["label"]==label)
        b,n=median("base"),median("new")
        per_group.append({"group":g["id"],"base_ms":b,"new_ms":n,"delta_ms":n-b,"quiet":g["all_quiet"]})
    summary[metric]={"all_groups":per_group,"paired_median_delta_ms":statistics.median(g["delta_ms"] for g in per_group)}
lags=[lag for g in groups for row in g["rows"] for lag in row["event_delivery_us"]]
summary["actual_event_delivery_us"]={"count":len(lags),"median":statistics.median(lags),"p95":sorted(lags)[min(len(lags)-1,int(len(lags)*.95))],"max":max(lags)}
(output/"summary.json").write_text(json.dumps(summary,indent=2))
print(json.dumps({"paired_summary":summary}),flush=True)
