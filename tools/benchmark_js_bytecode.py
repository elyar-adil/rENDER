#!/usr/bin/env python3
"""Paired AST/bytecode measurements through the real headless page entry point.

Use a release-built render-headless. This is not a native desktop or real-site
benchmark: the first call includes lazy compilation and later calls reuse the
same JS function. Each page navigation starts a fresh process, not a flushed
OS cache. The script validates independent checksums and identical PNG output.
"""
import argparse
import hashlib
import json
import os
import re
from pathlib import Path
import statistics
import struct
import subprocess
import tempfile
import time
from html.parser import HTMLParser

SOURCES = {
    "bundle": "".join(
        f"function f{i}(n){{var t=n+{i};return ((t*3)^{i*17})&65535;}}\n"
        for i in range(1400)
    ) + "return (f0(seed)+f699(seed)+f1399(seed))|0;",
    "arithmetic": "var x=seed|0; for(var j=0;j<50000;j++){x=(x*1664525+1013904223)|0;} return x>>>0;",
    "function_calls": "function mix(a,b){return (a^b)+3;} var s=seed|0; for(var j=0;j<40000;j++){s=mix(s,j)|0;} return s>>>0;",
    "object_churn": "var total=0; for(var j=0;j<20000;j++){var o={a:j+seed,b:j^seed};total=(total+o.a+o.b)&2147483647;} return total;",
}


def expected(name, seed):
    if name == "bundle":
        return sum((((seed + i) * 3) ^ (i * 17)) & 65535 for i in (0, 699, 1399))
    if name == "arithmetic":
        for _ in range(50000):
            seed = (seed * 1664525 + 1013904223) & 0xFFFFFFFF
        return seed
    if name == "function_calls":
        for i in range(40000):
            seed = ((seed ^ i) + 3) & 0xFFFFFFFF
        return seed
    return sum(i + seed + (i ^ seed) for i in range(20000)) & 0x7FFFFFFF


def make_fixture(path):
    path.write_text(
        """<!doctype html><meta charset=utf-8><title>JavaScript benchmark</title>
<style>body{background:#f0f3f8;color:#172b45;font:16px sans-serif;padding:40px}
#metrics{display:none}#state{font-size:24px}#oracle{width:24px;height:24px;background:#af3030}</style>
<h1>JavaScript benchmark</h1><p id="state">PENDING</p><div id="oracle"></div><pre id="metrics"></pre><script>
var sources = """ + json.dumps(SOURCES) + """;
var names=Object.keys(sources), report={};
for(var k=0;k<names.length;k++){
 var name=names[k], started=performance.now();
 var fn=new Function('seed',sources[name]);
 var construct=performance.now()-started, times=[], checks=[];
 for(var rep=0;rep<6;rep++){var t=performance.now();checks.push(fn(11+rep));times.push(performance.now()-t);}
 report[name]={construct_ms:construct,call_ms:times,checksums:checks};
}
document.getElementById('metrics').textContent=JSON.stringify(report);
document.getElementById('state').textContent='READY: JS checksums completed';
document.getElementById('oracle').style.backgroundColor='#269769';
</script>""",
        encoding="utf-8",
    )


class Output(HTMLParser):
    def __init__(self):
        super().__init__()
        self.field = None
        self.data = {"state": "", "metrics": ""}

    def handle_starttag(self, tag, attrs):
        name = dict(attrs).get("id")
        if name in self.data:
            self.field = name

    def handle_endtag(self, tag):
        if tag in ("p", "pre"):
            self.field = None

    def handle_data(self, data):
        if self.field:
            self.data[self.field] += data


def measure(binary, fixture, output, mode, dpr):
    screenshot, dom = output.with_suffix(".png"), output.with_suffix(".html")
    env = dict(os.environ)
    env.pop("RENDER_JS_NO_BYTECODE", None)
    env["RENDER_JS_BYTECODE_STATS"] = "1"
    if mode == "ast":
        env["RENDER_JS_NO_BYTECODE"] = "1"
    started = time.perf_counter()
    result = subprocess.run(
        [str(binary), "--proxy", "direct", "--url", str(fixture),
         "--out", str(screenshot), "--dump-dom", str(dom), "--width", "1180",
         "--height", "780", "--dpr", str(dpr), "--wait-ms", "15000", "--print-health"],
        env=env, capture_output=True, text=True, check=True, timeout=60,
    )
    elapsed = (time.perf_counter() - started) * 1000
    health = json.loads(result.stdout)
    if health["timed_out"] or health["ready_state"] != "complete" or health["scripts_failed"] or health["scripts_threw"]:
        raise RuntimeError(f"Unsuccessful page: {health}")
    parsed = Output()
    parsed.feed(dom.read_text(encoding="utf-8"))
    if parsed.data["state"] != "READY: JS checksums completed":
        raise RuntimeError("JS fixture never completed")
    report = json.loads(parsed.data["metrics"])
    for name, data in report.items():
        if data["checksums"] != [expected(name, seed) for seed in range(11, 17)]:
            raise RuntimeError(f"{name}: wrong checksum: {data['checksums']}")
    if set(report) != set(SOURCES):
        raise RuntimeError("Missing workload")
    png = screenshot.read_bytes()
    if png[:8] != b"\x89PNG\r\n\x1a\n" or struct.unpack(">II", png[16:24]) != (1180 * dpr, 780 * dpr):
        raise RuntimeError("Unexpected PNG")
    stats = [line for line in result.stderr.splitlines() if line.startswith("render-js bytecode:")]
    executed = sum(int(match) for line in stats for match in re.findall(r"\bexecuted: (\d+)", line))
    if mode != "baseline" and (not stats or (executed > 0) != (mode == "vm")):
        raise RuntimeError(f"Expected actual bytecode {mode} execution counters, got: {stats}")
    return {
        "mode": mode, "dpr": dpr, "fresh_process_ms": elapsed, "workloads": report,
        "png_sha256": hashlib.sha256(png).hexdigest(),
        "stats": stats,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="release candidate render-headless")
    parser.add_argument("--baseline", type=Path, help="optional old render-headless executable")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--dpr", type=int, choices=(1, 2), nargs="+", default=[1, 2])
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    modes = {"ast": args.binary.resolve(), "vm": args.binary.resolve()}
    if args.baseline:
        modes["baseline"] = args.baseline.resolve()
    rows = []
    with tempfile.TemporaryDirectory(prefix="render-bytecode-") as folder:
        root = Path(folder)
        fixture = root / "page.html"
        make_fixture(fixture)
        for dpr in args.dpr:
            hashes = set()
            for rep in range(args.runs):
                names = list(modes)
                offset = rep % len(names)
                names = names[offset:] + names[:offset]
                if rep % 2:
                    names.reverse()
                for mode in names:
                    row = measure(modes[mode], fixture, root / f"{dpr}-{rep}-{mode}", mode, dpr)
                    row["repeat"] = rep
                    hashes.add(row["png_sha256"])
                    rows.append(row)
                    print(json.dumps(row), flush=True)
            if len(hashes) != 1:
                raise RuntimeError(f"DPR {dpr}: page pixels changed across modes")
    for dpr in args.dpr:
        for mode in modes:
            series = [row for row in rows if row["dpr"] == dpr and row["mode"] == mode]
            print(f"DPR={dpr} {mode}: fresh process {statistics.median(row['fresh_process_ms'] for row in series):.2f} ms")
            for name in SOURCES:
                workloads = [row["workloads"][name] for row in series]
                print(f"  {name}: construct {statistics.median(item['construct_ms'] for item in workloads):.3f} ms, "
                      f"first {statistics.median(item['call_ms'][0] for item in workloads):.3f} ms, "
                      f"warm {statistics.median(t for item in workloads for t in item['call_ms'][1:]):.3f} ms")


if __name__ == "__main__":
    main()
