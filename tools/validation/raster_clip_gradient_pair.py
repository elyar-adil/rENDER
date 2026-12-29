"""Paired actual headless browser and retained-scroll raster measurement.
Authored neutral text/gradient pages, no private recordings or live site claim.
"""
import hashlib,json,os,re,statistics,subprocess,sys,time
from pathlib import Path
from PIL import Image

baseline,candidate,folder=map(Path,sys.argv[1:4])
folder.mkdir(parents=True,exist_ok=True)
CSS="*{box-sizing:border-box}html,body{margin:0;background:#edf2f7;color:#182b45;font:16px sans-serif}header{position:sticky;top:0;height:48px;background:#164e7e;color:white;padding:12px}main{padding:18px}article{margin:9px 0;padding:12px;min-height:110px;border:1px solid #cbd6e2;background:white}h2{font-size:20px;margin:0 0 5px}p{margin:3px 0}aside{position:fixed;right:12px;bottom:12px;background:#164e7e;color:white;padding:10px}"
paragraph="The browser keeps actual layout, text and raster geometry consistent while painting a long document. 浏览器绘制文字和渐变时保持像素正确。"
for scene in ("text","gradient"):
    css=CSS+(".hero{height:340px;margin:10px 0;background:linear-gradient(37deg,#1a73b4,#cadff1)}article:nth-child(3n){background:linear-gradient(123deg,#f7fbff,#adc9e9)}" if scene=="gradient" else "")
    body='<div class="hero"></div>' if scene=="gradient" else ""
    body+="".join(f"<article><h2>Article {i}</h2><p>{paragraph}</p><p>{paragraph}</p></article>" for i in range(100))
    (folder/f"{scene}.html").write_text(f"<!doctype html><meta charset=utf-8><style>{css}</style><header>Reader</header><main>{body}</main><aside>Top</aside>",encoding="utf-8")

def cpu_snapshot():
    with open('/proc/stat') as f:
        return [int(x) for x in f.readline().split()[1:]]
def steal_percent(a,b):
    delta=[y-x for x,y in zip(a,b)]
    return 100*delta[7]/max(sum(delta[:8]),1)

def run(binary,scene,dpr,label):
    png=folder/"frame.png"; stats=folder/"time.txt"
    if png.exists(): png.unlink()
    env=dict(os.environ,RENDER_DEBUG_COMPOSITOR="1",RENDER_DEBUG_COMPOSITOR_SCROLL="1")
    start_cpu=cpu_snapshot(); begin=time.perf_counter()
    call=subprocess.run(["/usr/bin/time","-o",str(stats),"-f","%M %U %S",str(binary),"--url",str(folder/f"{scene}.html"),"--out",str(png),"--width","1180","--height","780","--dpr",str(dpr),"--wait-ms","30000"],capture_output=True,text=True,env=env,check=True,timeout=120)
    wall=time.perf_counter()-begin; steal=steal_percent(start_cpu,cpu_snapshot())
    match=re.search(r"compositor scroll16 median_us=(\d+) p95_us=(\d+) max_us=(\d+)",call.stderr)
    assert match,call.stderr
    peak,user,system=map(float,stats.read_text().split())
    rgba=Image.open(png).convert("RGBA")
    raw_sha=hashlib.sha256(rgba.tobytes()).hexdigest()
    return {"label":label,"wall_s":wall,"rss_kib":peak,"cpu_s":user+system,"steal_pct":steal,"quiet":steal<=1.0,"scroll_median_us":int(match[1]),"scroll_p95_us":int(match[2]),"scroll_max_us":int(match[3]),"raw_rgba_sha256":raw_sha,"size":rgba.size}
records=[]
for scene in ("text","gradient"):
    for dpr in (1.0,2.0,2.015625):
        for group in range(4):
            order=("base","new","new","base") if group%2==0 else ("new","base","base","new")
            rows=[]
            for label in order:
                row=run(baseline if label=="base" else candidate,scene,dpr,label)
                rows.append(row)
            assert len({(row["raw_rgba_sha256"],tuple(row["size"])) for row in rows})==1,(scene,dpr,group)
            record={"fixture":scene,"dpr":dpr,"group":group,"all_pixels_exact":True,"all_quiet":all(row["quiet"] for row in rows),"runs":rows}
            records.append(record)
            print(json.dumps(record),flush=True)
            (folder/"raw.json").write_text(json.dumps(records,indent=2))
for scene in ("text","gradient"):
    for dpr in (1.0,2.0,2.015625):
        subset=[x for x in records if x["fixture"]==scene and x["dpr"]==dpr]
        def ratio(metric):
            ratios=[]
            for x in subset:
                # report all groups, and separately label quiet subset.
                base=statistics.median(r[metric] for r in x["runs"] if r["label"]=="base")
                new=statistics.median(r[metric] for r in x["runs"] if r["label"]=="new")
                ratios.append(new/max(base,1e-9))
            return statistics.median(ratios)
        print(json.dumps({"summary":scene,"dpr":dpr,"quiet_groups":sum(x["all_quiet"] for x in subset),"groups":len(subset),"wall_ratio":ratio("wall_s"),"cpu_ratio":ratio("cpu_s"),"peak_rss_ratio":ratio("rss_kib"),"scroll_p95_ratio":ratio("scroll_p95_us"),"scroll_median_ratio":ratio("scroll_median_us")}),flush=True)
