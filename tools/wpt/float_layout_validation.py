"""Independent exact geometry and official float-block comparisons."""
import argparse
import collections
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import subprocess

import browser_reftest

# No original site captures, fonts, or markup appear in these fixtures.
FIXTURES = {
    "float-size": (
        '''<!doctype html><style>html,body,div{display:block;margin:0;padding:0}
.parent{display:flow-root;width:200px}.left{float:left;width:110px;height:50px}
.auto{float:left;margin:0 5%;padding:0 5%;font:10px/10px monospace}
.auto span{display:inline-block;width:40px;height:10px;vertical-align:top}
</style><div class=parent><div class=left id=first></div><div class=auto id=auto><span></span> <span></span> <span></span> <span></span> <span></span></div></div>''',
        ["first", "auto"],
        [[0, 0, 110, 50], [10, 50, 180, 20]],
        [[0, 0, 110, 50], [120, 0, 70, 50]],
    ),
    "float-order": (
        '''<!doctype html><style>html,body,div{display:block;margin:0;padding:0}
.parent{display:flow-root;width:100px}.right{float:right;height:20px}.left{float:left}
</style><div class=parent><div class=right id=first style="width:70px"></div><div class=right id=second style="width:50px"></div><div class=right id=third style="width:20px"></div></div><div class=parent><div class=left id=short style="width:60px;height:10px"></div><div class=right id=tall style="width:40px;height:40px"></div><div class=left id=next style="width:50px;height:20px"></div></div>''',
        ["first","second","third","short","tall","next"],
        [[30,0,70,20],[50,20,50,20],[30,20,20,20],[0,40,60,10],[60,40,40,40],[0,50,50,20]],
        [[30,0,70,20],[50,20,50,20],[10,0,20,20],[0,40,60,10],[60,40,40,40],[0,80,50,20]],
    ),
    "responsive-height": (
        '''<!doctype html><html style="font-size:2vw"><style>html,body,div{margin:0;padding:0}#child{font-size:150%;line-height:1.5}</style><body><div id=child>Abc</div></body></html>''',
        ["child"],
        [[0,0,1200,54]],
        None,  # The original exact Core test, not this platform font path, exposes the ULP.
    ),
}


class Probe(HTMLParser):
    def __init__(self, data):
        super().__init__()
        self.result = None
        self.feed(data.decode("utf-8"))

    def handle_starttag(self, tag, attributes):
        if tag == "html":
            self.result = json.loads(dict(attributes).get("data-probe", "null"))


def neutral(args):
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    source = out / "authored"
    source.mkdir(exist_ok=True)
    for name, (markup, ids, _, _) in FIXTURES.items():
        script = ("<script>function sample(){var ids="+json.dumps(ids)+
                  ";document.documentElement.setAttribute('data-probe',JSON.stringify(ids.map(function(x){var r=document.getElementById(x).getBoundingClientRect();return [r.x,r.y,r.width,r.height]})));}sample();window.addEventListener('load',sample);</script>")
        (source / f"{name}.html").write_text(markup+script, encoding="utf-8")
    env = {k:v for k,v in os.environ.items()
           if k.lower() not in {"http_proxy","https_proxy","all_proxy","no_proxy"}}
    report = {}
    errors = []
    with browser_reftest.server(source) as host:
        for name, (_, _, expected, previous) in FIXTURES.items():
            report[name] = {}
            url = host.origin + f"/{name}.html"
            width = 1200 if name == "responsive-height" else 1180
            for kind, executable in [("chrome",args.chrome),("baseline",args.baseline),("candidate",args.candidate)]:
                dst = out / f"{name}-{kind}.html"
                if kind == "chrome":
                    cmd = [str(executable.resolve()),"--headless","--no-sandbox","--disable-gpu",
                           f"--window-size={width},690","--force-device-scale-factor=2",
                           "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
                           "--dump-dom",url]
                else:
                    cmd = [str(executable.resolve()),"--url",url,"--proxy",host.origin,
                           "--width",str(width),"--height","690","--dpr","2","--wait-ms","2000",
                           "--dump-dom",str(dst),"--health",str(out/f"{name}-{kind}-health.json"),"--fail-on-timeout"]
                process = subprocess.run(cmd,capture_output=True,env=env,timeout=30)
                (out/f"{name}-{kind}-stderr.log").write_bytes(process.stderr)
                if kind == "chrome":
                    dst.write_bytes(process.stdout)
                assert process.returncode == 0, (kind, name, process.returncode)
                result = Probe(dst.read_bytes()).result
                report[name][kind] = result
                if kind != "baseline" and result != expected:
                    errors.append(f"{name}/{kind}: expected exact {expected}, got {result}")
                if kind == "baseline" and previous is not None and result != previous:
                    errors.append(f"{name}/{kind}: pre-fix defect did not reproduce as recorded")
            print(name,json.dumps(report[name]),flush=True)
    (out/"comparisons.json").write_text(json.dumps({"results":report,"errors":errors},indent=2))
    if errors:
        raise SystemExit("\n".join(errors))


def records(path):
    rows = {}
    for line in path.read_text().splitlines():
        row = json.loads(line)
        if row["id"] in rows:
            raise ValueError(f"duplicate official record: {row['id']}")
        rows[row["id"]] = row
    return rows


def compare(args):
    plan, baseline, candidate = [records(path) for path in (args.plan,args.baseline,args.candidate)]
    if set(plan) != set(baseline) or set(plan) != set(candidate):
        raise ValueError("missing or extra official WPT ID")
    for ident, p in plan.items():
        for rows, sha in [(baseline,args.baseline_sha),(candidate,args.candidate_sha)]:
            r=rows[ident]
            if r["source"]!=p["source"] or r["url"]!=p["url"] or r["commit"]!=sha or r["revision"]!=args.revision:
                raise ValueError(f"identity changed: {ident}")
    gains=[candidate[k]["url"] for k in plan if baseline[k]["outcome"]!="pass" and candidate[k]["outcome"]=="pass"]
    losses=[candidate[k]["url"] for k in plan if baseline[k]["outcome"]=="pass" and candidate[k]["outcome"]!="pass"]
    report={"official_block_variants":len(plan),"baseline":dict(collections.Counter(x["outcome"] for x in baseline.values())),
            "candidate":dict(collections.Counter(x["outcome"] for x in candidate.values())),
            "new_passes":gains,"old_pass_losses":losses}
    args.output.write_text(json.dumps(report,indent=2))
    print(json.dumps(report,indent=2))
    if losses:
        raise SystemExit("old official whole-test passes lost; inspect raw evidence before promotion")


if __name__ == "__main__":
    parser=argparse.ArgumentParser()
    sub=parser.add_subparsers(dest="command",required=True)
    n=sub.add_parser("neutral")
    for option in ["baseline","candidate","chrome","output"]:
        n.add_argument("--"+option,required=True,type=Path)
    c=sub.add_parser("compare")
    for option in ["plan","baseline","candidate","output"]:
        c.add_argument("--"+option,required=True,type=Path)
    for option in ["baseline-sha","candidate-sha","revision"]:
        c.add_argument("--"+option,required=True)
    args=parser.parse_args()
    (neutral if args.command=="neutral" else compare)(args)
