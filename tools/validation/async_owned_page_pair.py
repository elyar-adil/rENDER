import json,statistics,subprocess,sys
from pathlib import Path
root=Path(sys.argv[1]);groups=[]
for group,fixture in enumerate(["stripes","cards","cards","stripes"]):
    order=["base","new","new","base"] if group%2==0 else ["new","base","base","new"]
    rows=[];reference=None
    for n,label in enumerate(order):
        out=root/f"g{group}-{n}-{label}"
        subprocess.run(["timeout","240","xvfb-run","-a","-s","-screen 0 1600x1000x24 -nolisten tcp","/usr/bin/python3",str(root/"oracle.py"),str(root/label),str(out),"default",fixture,label],check=True)
        row=json.loads((out/"summary.json").read_text())
        exact=[(e["index"],e["offset"],e["window"],e["pixels"],e["page_sha256"]) for e in row["events"]]
        assert len(exact)==40
        if reference is None:reference=exact
        assert exact==reference,"accepted actual native window page pixels diverged"
        assert len(row["busy"])==16
        rows.append(row)
    gs={"group":group,"fixture":fixture,"quiet":all(r["quiet"] for r in rows),"rows":rows,"exact_page_frames":len(reference)*len(rows),"paired":{}}
    for key,fn in [("first_ms",lambda r:r["input_first_ms"]["median"]),("correct_ms",lambda r:r["input_correct_ms"]["median"]),("correct_p95_ms",lambda r:r["input_correct_ms"]["p95"]),("busy_input_ms",lambda r:r["busy_input_ms"]["median"]),("busy_input_p95_ms",lambda r:r["busy_input_ms"]["p95"]),("busy_correct_p95_ms",lambda r:r["busy_correct_ms"]["p95"]),("hwm_kib",lambda r:r["process_hwm_kib"]),("gpu_draws",lambda r:r["gpu_native_frames"]),("close_ms",lambda r:r["close_ms"])]:
        b=statistics.median(fn(r) for r in rows if r["variant"]=="base")
        n=statistics.median(fn(r) for r in rows if r["variant"]=="new")
        gs["paired"][key]={"base":b,"new":n,"delta":n-b,"pct":100*(n/b-1) if b else None}
    gs["coalesced"]=sum(r["async_coalesced"] for r in rows)
    gs["owned_page_enqueues"]=sum(r["async_page_enqueues"] for r in rows)
    gs["owned_page_done"]=sum(r["async_page_done"] for r in rows)
    gs["owned_page_attached"]=sum(r["async_page_attached"] for r in rows)
    groups.append(gs)
    print(json.dumps({k:v for k,v in gs.items() if k!="rows"}),flush=True)
# Explicit synchronous-path sanity control on the very same candidate
# executable with opt-in unset, against its exact baseline screen sequence.
sync_controls=[]
for fixture in ["stripes","cards"]:
    reference=next(r for g in groups if g["fixture"]==fixture for r in g["rows"] if r["variant"]=="base")
    out=root/f"g-sync-{fixture}"
    subprocess.run(["timeout","240","xvfb-run","-a","-s","-screen 0 1600x1000x24 -nolisten tcp","/usr/bin/python3",str(root/"oracle.py"),str(root/"new"),str(out),"default",fixture,"sync"],check=True)
    control=json.loads((out/"summary.json").read_text())
    key=lambda r:[(e["index"],e["offset"],e["window"],e["pixels"],e["page_sha256"]) for e in r["events"]]
    assert key(control)==key(reference),"synchronous fallback accepted native pixels differ"
    sync_controls.append(control)
summary={"groups":groups,"sync_controls":sync_controls,"quiet_groups":sum(g["quiet"] for g in groups),"native_sessions":16,"exact_page_frames":sum(g["exact_page_frames"] for g in groups),"busy_input_samples":256}
(root/"paired-summary.json").write_text(json.dumps(summary,indent=2))
print(json.dumps({k:v for k,v in summary.items() if k not in ("groups","sync_controls")}),flush=True)
