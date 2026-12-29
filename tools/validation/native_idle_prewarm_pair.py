import json,statistics,subprocess,sys
from pathlib import Path
root=Path(sys.argv[1]);groups=[]
for g,scenario in enumerate(["idle","urgent","urgent","idle"]):
    order=["base","new","new","base"] if g%2==0 else ["new","base","base","new"]
    rows=[];reference=None
    for i,label in enumerate(order):
        out=root/f"g{g}-{i}-{label}"
        subprocess.run(["timeout","180","xvfb-run","-a","-s","-screen 0 1600x1000x24 -nolisten tcp","/usr/bin/python3",str(root/"oracle.py"),str(root/label),str(out),scenario,"cards",label],check=True)
        row=json.loads((out/"summary.json").read_text())
        if reference is None:reference=row["frame_hash"]
        assert row["frame_hash"]==reference,"actual accepted card page raw pixels differ"
        rows.append(row)
    summary=dict(group=g,scenario=scenario,quiet=all(r["quiet"] for r in rows),native_sessions=len(rows),paired={},rows=rows)
    for k in ["initial_visible_ms","first_ms","correct_ms","render_us","hwm_kib"]:
        b=statistics.median(r[k] for r in rows if r["variant"]=="base")
        n=statistics.median(r[k] for r in rows if r["variant"]=="new")
        summary["paired"][k]=dict(base=b,new=n,delta=n-b,pct=100*(n/b-1) if b else None)
    summary["new_actual_warmed"]=sum(r["warmed"] for r in rows if r["variant"]=="new")
    summary["new_actual_cancelled"]=sum(r["cancelled"] for r in rows if r["variant"]=="new")
    groups.append(summary)
    print(json.dumps({k:v for k,v in summary.items() if k!="rows"}),flush=True)
summary=dict(groups=groups,quiet_groups=sum(g["quiet"] for g in groups),native_sessions=sum(g["native_sessions"] for g in groups),exact_page_frames=16)
(root/"paired-summary.json").write_text(json.dumps(summary,indent=2))
print(json.dumps({k:v for k,v in summary.items() if k!="groups"}),flush=True)
