"""Optional exact Chrome screenshot oracle for audited plain HTML reftests.

Uses the same pinned local WPT checkout, manifest comparison rules, static
server, and 800x600 CSS viewport as browser_reftest.py. This is a diagnostic
sample, not a replacement WPT result or an engine implementation. No test
source is changed and all external requests are denied.
"""
import argparse
from collections import Counter
import hashlib
import io
import json
from pathlib import Path
import subprocess

from PIL import Image
from playwright.sync_api import sync_playwright
import browser_reftest as reftest


def capture(browser,host,url):
    errors=[]
    target=host.origin+"/"+url.lstrip("/")
    marker=host.mark()
    ctx=browser.new_context(viewport={"width":800,"height":600},device_scale_factor=1,
                            color_scheme="light",service_workers="block")
    try:
        page=ctx.new_page()
        page.on("pageerror",lambda error:errors.append(str(error)))
        page.on("requestfailed",lambda request:errors.append(f"failed {request.url}"))
        def route(r):
            if r.request.url.startswith(host.origin+"/") or r.request.url.startswith(("data:","blob:","about:")):
                r.continue_()
            else:r.abort()
        page.route("**/*",route)
        page.goto(target,wait_until="load",timeout=15000)
        page.evaluate("() => document.fonts.ready")
        page.evaluate("""() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))""")
        if page.evaluate("() => document.documentElement.classList.contains('reftest-wait')"):
            page.evaluate("""() => document.documentElement.dispatchEvent(new Event('TestRendered',{bubbles:true}))""")
            page.wait_for_function("() => !document.documentElement.classList.contains('reftest-wait')",timeout=15000)
        page.evaluate("""() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))""")
        capture=page.screenshot(timeout=15000)
        image=Image.open(io.BytesIO(capture)).convert("RGB")
        events,finished=host.completed(marker)
        if image.size!=(800,600) or errors or not finished or any(e["status"]!=200 for e in events):
            return None,{"errors":errors[:4],"server_errors":[e for e in events if e["status"]!=200][:4]}
        return image,{"pixel_sha256":hashlib.sha256(image.tobytes()).hexdigest(),"requests":len(events)}
    except Exception as e:
        return None,{"error":str(e)[:400]}
    finally:
        ctx.close()


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--chrome",type=Path,required=True);p.add_argument("--root",type=Path,required=True)
    p.add_argument("--plan",type=Path,required=True);p.add_argument("--block",required=True)
    p.add_argument("--limit",type=int,default=40);p.add_argument("--out",type=Path,required=True)
    a=p.parse_args()
    assert subprocess.check_output(["git","-C",str(a.root),"rev-parse","HEAD"],text=True).strip()=="c7fdee80f3f17b4e9813964916afdfd57ace863f"
    rows=[r for l in a.plan.open() if (r:=json.loads(l))["source"].startswith(a.block.rstrip("/")+"/")
          and r["adapter"]=="browser-reftest"][:a.limit]
    counts=Counter()
    with reftest.server(a.root) as host,sync_playwright() as p,a.out.open("w") as out:
        browser=p.chromium.launch(executable_path=str(a.chrome.resolve()),headless=True,
                                  args=["--no-sandbox","--disable-dev-shm-usage","--disable-background-networking",
                                        "--proxy-server="+host.origin,"--proxy-bypass-list=<-loopback>"])
        print("Chrome",browser.version,"sample",len(rows),flush=True)
        cache={}
        for i,row in enumerate(rows):
            test,proof=capture(browser,host,row["url"]);comparisons=[]
            if test is None:
                status="unverified"
            else:
                for ref in row["browser"]["references"]:
                    if ref["url"] not in cache:cache[ref["url"]]=capture(browser,host,ref["url"])
                    picture,evidence=cache[ref["url"]]
                    if picture is None:
                        comparisons.append(dict(ref,unverified=evidence));continue
                    diff=reftest.compare_pixels(test,picture)
                    comparisons.append(dict(ref,actual=list(diff),equal=reftest.equality(diff,ref["fuzzy"]),health=evidence))
                if any("unverified" in cmp for cmp in comparisons):status="unverified"
                else:
                    matches=[cmp["equal"] for cmp in comparisons if cmp["relation"]=="=="]
                    mismatches=[not cmp["equal"] for cmp in comparisons if cmp["relation"]=="!="]
                    status="pass" if (any(matches) if matches else True) and all(mismatches) else "fail"
            counts[status]+=1
            out.write(json.dumps(dict(source=row["source"],id=row["id"],outcome=status,
                                      test=proof,comparisons=comparisons))+"\n");out.flush()
            if i==0 or (i+1)%10==0:print(i+1,dict(counts),flush=True)
        browser.close()
    print("sample only",dict(counts))
if __name__=="__main__":main()
