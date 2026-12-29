import json,statistics,subprocess,sys
from pathlib import Path
root=Path(sys.argv[1])
groups=[]
for group,(mode,scale) in enumerate([("softbuffer",1),("default",1),("softbuffer",2),("default",2)]):
    order=["base","new","new","base"] if group%2==0 else ["new","base","base","new"]
    rows=[];reference=None
    for n,label in enumerate(order):
        out=root/f"g{group}-{n}-{label}"
        subprocess.run(["timeout","240","xvfb-run","-a","-s","-screen 0 2800x2000x24 -nolisten tcp","/usr/bin/python3",str(root/"oracle.py"),str(root/label),str(out),mode,str(scale),label],check=True)
        row=json.loads((out/"summary.json").read_text())
        exact=[(e["index"],e["offset"],e["window"],e["pixels"],e["page_sha256"]) for e in row["events"]]
        assert len(exact)==40
        if reference is None:reference=exact
        assert exact==reference,"accepted native page pixels/placement diverged"
        rows.append(row)
    gs={"group":group,"mode":mode,"scale":scale,"quiet":all(r["quiet"] for r in rows),"rows":rows,"exact_page_frames":len(reference)*len(rows),"paired":{}}
    for key,fn in [("pack_us",lambda r:r["pack_us"]["median"]),("present_us",lambda r:r["present_us"]["median"]),("first_ms",lambda r:r["input_first_ms"]["median"]),("correct_ms",lambda r:r["input_correct_ms"]["median"]),("correct_p95_ms",lambda r:r["input_correct_ms"]["p95"]),("hwm_kib",lambda r:r["process_hwm_kib"]),("duplicate_bytes",lambda r:r["duplicate_softbuffer_bytes"])]:
        b=statistics.median(fn(r) for r in rows if r["variant"]=="base")
        n=statistics.median(fn(r) for r in rows if r["variant"]=="new")
        gs["paired"][key]={"base":b,"new":n,"delta":n-b,"pct":100*(n/b-1) if b else None}
    groups.append(gs)
    print(json.dumps({k:v for k,v in gs.items() if k!="rows"}),flush=True)
summary={"groups":groups,"quiet_groups":sum(g["quiet"] for g in groups),"native_sessions":16,"exact_page_frames":sum(g["exact_page_frames"] for g in groups)}
(root/"paired-summary.json").write_text(json.dumps(summary,indent=2))
print(json.dumps({k:v for k,v in summary.items() if k!="groups"}),flush=True)
