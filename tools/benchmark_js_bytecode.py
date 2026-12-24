#!/usr/bin/env python3
"""Paired AST/bytecode measurements through the real headless page entry point.

Use a release-built render-headless. This is not a native desktop or real-site
benchmark: the first call includes lazy compilation and later calls reuse the
same JS function. Each page navigation starts a fresh process, not a flushed
OS cache. On Unix, child CPU time is separate from wall time; it is not a
substitute for per-kernel latency. The script validates independent checksums
and identical PNG output.
The dashboard additionally validates real DOM updates from synchronous scripted
click handlers; handler durations are not native input-to-presentation latency.
"""
import argparse
import hashlib
import json
import os
import re
try:
    import resource
except ImportError:
    resource = None
from pathlib import Path
import statistics
import struct
import subprocess
import sys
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


# Same independent checksums, but idiomatic modern lexical declarations.
# The before/after binaries always receive exactly the same selected source.
LEXICAL_SOURCES = {
    "bundle": SOURCES["bundle"].replace("var t=", "const t="),
    "arithmetic": "let x=seed|0; for(let j=0;j<50000;j++){const next=(x*1664525+1013904223)|0; x=next;} return x>>>0;",
    "function_calls": "function mix(a,b){const value=a^b;return value+3;} let s=seed|0; for(let j=0;j<40000;j++){s=mix(s,j)|0;} return s>>>0;",
    "object_churn": "let total=0; for(let j=0;j<20000;j++){const o={a:j+seed,b:j^seed};total=(total+o.a+o.b)&2147483647;} return total;",
}


# Real ordinary configuration objects and record fields. Exact arithmetic
# oracle matches the scalar/lexical fixtures, but both A/B binaries run this
# same property workload. Object allocation itself remains genuine AST work.
PROPERTY_SOURCES = {
    "bundle": LEXICAL_SOURCES["bundle"],
    "arithmetic": "function calculate(p,x){for(let j=0;j<50000;j++){const next=(x*p.multiplier+p.increment)|0;x=next;}return x>>>0;} const p={multiplier:1664525,increment:1013904223};return calculate(p,seed|0);",
    "function_calls": "function mix(p,a,b){return (a^b)+p.increment;} const p={increment:3};let s=seed|0;for(let j=0;j<40000;j++){s=mix(p,s,j)|0;}return s>>>0;",
    "object_churn": "function sum(o){return o.a+o.b;} let total=0;for(let j=0;j<20000;j++){const o={a:j+seed,b:j^seed};total=(total+sum(o))&2147483647;}return total;",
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


def make_fixture(path, lexical=False, properties=False):
    sources = PROPERTY_SOURCES if properties else (LEXICAL_SOURCES if lexical else SOURCES)
    path.write_text(
        """<!doctype html><meta charset=utf-8><title>JavaScript benchmark</title>
<style>body{background:#f0f3f8;color:#172b45;font:16px sans-serif;padding:40px}
#metrics{display:none}#state{font-size:24px}#oracle{width:24px;height:24px;background:#af3030}</style>
<h1>JavaScript benchmark</h1><p id="state">PENDING</p><div id="oracle"></div><pre id="metrics"></pre><script>
var sources = """ + json.dumps(sources) + """;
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


ROWS = 160
BATCHES = 6
ROUNDS = 100


def dashboard_expected(batch):
    total = 0
    result = []
    statuses = []
    for i in range(ROWS):
        value = (i + batch * 7919) & 0xFFFF
        for j in range(ROUNDS):
            value = ((value * 1664525 + 1013904223) ^ (j * 17)) & 0xFFFF
            value = ((value ^ j) * 31 + 7) & 0xFFFF
        score = value % 100
        result.append(f"Project {i:03d} · score {score:02d} · {value}")
        statuses.append("Active" if score >= 50 else "Review")
        total = (total + value) & 0xFFFFFFFF
    return total, result, statuses


def make_dashboard_fixture(path, lexical=False, properties=False, fallback=False):
    cards = "".join(
        f'<article class="row"><strong id="label{i}">Project {i:03d} · pending</strong>'
        f'<span id="status{i}">Queued</span></article>'
        for i in range(ROWS)
    )
    source = f'''<!doctype html><html><head><meta charset="utf-8"><title>Interactive dashboard</title><style>
html,body{{margin:0;background:#f0f3f8;color:#172b45;font-family:Arial,sans-serif;font-size:16px}}
header{{background:#172b45;color:white;padding:18px 32px;height:70px;box-sizing:border-box;font-size:26px;font-weight:bold}}
main{{padding:24px 32px}}button{{padding:10px 20px;color:white;background:#325fa4;border:0;border-radius:6px;font-size:17px}}
#oracle{{position:fixed;left:10px;top:10px;width:24px;height:24px;background:#aa3030;z-index:5}}
#metrics{{display:none}}.row{{display:flex;align-items:center;justify-content:space-between;box-sizing:border-box;background:white;border:1px solid #ccd6e3;height:52px;margin:6px 0;padding:10px 16px}}
.row span{{color:#227151}}h1{{margin:0 0 8px;font-size:30px}}
</style></head><body><header>Interactive project workspace</header><div id="oracle"></div><main><h1>160 live project records</h1><button id="recalc">Recalculate scores</button><p id="state">PENDING</p><section>{cards}</section><pre id="metrics"></pre></main>
<script>
function diffuse(value,index) {{ return ((value*1664525+1013904223)^(index*17))&65535; }}
function mix(value,index) {{ return ((value^index)*31+7)&65535; }}
function level(value) {{ return value%100; }}
function pad(n) {{ return n<10?'0'+n:n; }}
var batch=0, checks=[], durations=[], final=[];
var button=document.getElementById('recalc');
button.addEventListener('click',function(){{
  var total=0, started=performance.now();
  for(var i=0;i<{ROWS};i++){{
    var value=(i+batch*7919)&65535;
    for(var j=0;j<{ROUNDS};j++){{ value=diffuse(value,j); value=mix(value,j); }}
    var score=level(value);
    var number=i<10?'00'+i:(i<100?'0'+i:i);
    var label='Project '+number+' · score '+pad(score)+' · '+value;
    document.getElementById('label'+i).textContent=label;
    document.getElementById('status'+i).textContent=score>=50?'Active':'Review';
    total=(total+value)>>>0;
  }}
  durations.push(performance.now()-started);checks.push(total);batch++;
}});
for(var b=0;b<{BATCHES};b++)button.click();
for(var i=0;i<{ROWS};i++)final.push(document.getElementById('label'+i).textContent);
document.getElementById('metrics').textContent=JSON.stringify({{viewport:[innerWidth,innerHeight,devicePixelRatio],checks:checks,durations:durations,final:final}});
document.getElementById('state').textContent='READY: '+batch+' updates · 160 live rows';
document.getElementById('oracle').style.backgroundColor='#269769';
</script></body></html>'''
    if lexical or properties:
        # Real event and DOM mutation path is unchanged; common modern
        # lexical helpers now exercise the bytecode tier where safe.
        replacements = {
            "function diffuse(value,index) { return ((value*1664525+1013904223)^(index*17))&65535; }":
                "function diffuse(value,index) { const product=value*1664525+1013904223; const mask=index*17; return (product^mask)&65535; }",
            "function mix(value,index) { return ((value^index)*31+7)&65535; }":
                "function mix(value,index) { const changed=(value^index)*31+7; return changed&65535; }",
            "function level(value) { return value%100; }":
                "function level(value) { const score=value%100; return score; }",
            "var batch=0, checks=[], durations=[], final=[];": "let batch=0, checks=[], durations=[], final=[];",
            "var button=document.getElementById": "const button=document.getElementById",
            "var total=0, started=performance.now();": "let total=0; const started=performance.now();",
            "for(var i=0;": "for(let i=0;",
            "for(var j=0;": "for(let j=0;",
            "var value=(i+batch*7919)&65535;": "let value=(i+batch*7919)&65535;",
            "var score=level(value);": "const score=level(value);",
            "var number=i<10": "const number=i<10",
            "var label='Project '": "const label='Project '",
            "for(var b=0;": "for(let b=0;",
        }
        for old, new in replacements.items():
            if old not in source:
                raise RuntimeError(f"Missing lexical dashboard source fragment: {old}")
            source = source.replace(old, new)
    if properties:
        # Reused plain model parameters reflect typical score/ranking helpers.
        # All output values and the actual user-visible DOM remain checked by
        # the independent dashboard oracle, not by VM output alone.
        replacements = {
            "function diffuse(value,index) { const product=value*1664525+1013904223; const mask=index*17; return (product^mask)&65535; }":
                "const policy={multiplier:1664525,increment:1013904223,mask:17,mix:31,bias:7}; function diffuse(value,index,p) { const product=value*p.multiplier+p.increment; const mask=index*p.mask; return (product^mask)&65535; }",
            "function mix(value,index) { const changed=(value^index)*31+7; return changed&65535; }":
                "function mix(value,index,p) { const changed=(value^index)*p.mix+p.bias; return changed&65535; }",
            "value=diffuse(value,j); value=mix(value,j);":
                "value=diffuse(value,j,policy); value=mix(value,j,policy);",
        }
        for old, new in replacements.items():
            if old not in source:
                raise RuntimeError(f"Missing own-field dashboard source fragment: {old}")
            source = source.replace(old, new)
    if fallback:
        # A real data/feed-style callback workload deliberately outside the
        # numeric tier: captured bindings, computed properties, array map /
        # forEach, allocated row result objects, string building and actual
        # DOM writes. It must remain correct and not regress in default mode
        # even when the VM does not specialize these functions.
        source = source[:source.index("<script>")] + f"""<script>
const rows=[];
for(let i=0;i<{ROWS};i++)rows.push({{id:i}});
const names=['multiplier','increment','mask','mix','bias'];
const policy={{multiplier:1664525,increment:1013904223,mask:17,mix:31,bias:7}};
let batch=0, checks=[], durations=[], final=[];
const button=document.getElementById('recalc');
button.addEventListener('click',function(){{
    let total=0;
    const started=performance.now(), seed=batch*7919;
    const results=rows.map(function(row){{
        let value=(row.id+seed)&65535;
        for(let j=0;j<{ROUNDS};j++){{
            value=((value*policy[names[0]]+policy[names[1]])^(j*policy[names[2]]))&65535;
            value=((value^j)*policy[names[3]]+policy[names[4]])&65535;
        }}
        return {{id:row.id,value:value,score:value%100}};
    }});
    results.forEach(function(row){{
        const i=row.id, score=row.score, value=row.value;
        const number=i<10?'00'+i:(i<100?'0'+i:i);
        const padded=score<10?'0'+score:score;
        const label='Project '+number+' · score '+padded+' · '+value;
        document.getElementById('label'+i).textContent=label;
        document.getElementById('status'+i).textContent=score>=50?'Active':'Review';
        total=(total+value)>>>0;
    }});
    durations.push(performance.now()-started);checks.push(total);batch++;
}});
for(let b=0;b<{BATCHES};b++)button.click();
for(let i=0;i<{ROWS};i++)final.push(document.getElementById('label'+i).textContent);
document.getElementById('metrics').textContent=JSON.stringify({{viewport:[innerWidth,innerHeight,devicePixelRatio],checks:checks,durations:durations,final:final}});
document.getElementById('state').textContent='READY: '+batch+' updates · 160 live rows';
document.getElementById('oracle').style.backgroundColor='#269769';
</script></body></html>"""
    path.write_text(source, encoding="utf-8")


class Output(HTMLParser):
    def __init__(self, tracked=()):
        super().__init__()
        self.field = None
        self.data = {name: "" for name in ("state", "metrics", *tracked)}

    def handle_starttag(self, tag, attrs):
        name = dict(attrs).get("id")
        if name in self.data:
            self.field = name

    def handle_endtag(self, tag):
        if tag in ("p", "pre", "strong", "span"):
            self.field = None

    def handle_data(self, data):
        if self.field:
            self.data[self.field] += data


def child_cpu_ms():
    if resource is None:
        return None
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return (usage.ru_utime + usage.ru_stime) * 1000


def measured_child(command, env, timeout):
    """On Linux obtain *this* child's CPU and peak RSS, not a cumulative max.

    File-backed stdout/stderr avoid pipe deadlocks while waiting for wait4;
    sampling stays independent of the browser's own script timers. On other
    platforms preserve existing CPU/wall behavior with RSS reported as absent.
    """
    if sys.platform != "linux" or not hasattr(os, "wait4"):
        cpu_before = child_cpu_ms()
        started = time.perf_counter()
        result = subprocess.run(command, env=env, capture_output=True, text=True,
                                check=True, timeout=timeout)
        elapsed = (time.perf_counter() - started) * 1000
        cpu_after = child_cpu_ms()
        return result, elapsed, None if cpu_before is None else cpu_after - cpu_before, None
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        started = time.perf_counter()
        with subprocess.Popen(command, env=env, stdout=stdout, stderr=stderr) as child:
            try:
                while True:
                    pid, status, usage = os.wait4(child.pid, os.WNOHANG)
                    if pid:
                        child.returncode = os.waitstatus_to_exitcode(status)
                        break
                    if time.perf_counter() - started > timeout:
                        raise subprocess.TimeoutExpired(command, timeout)
                    time.sleep(0.001)
            except BaseException:
                # Popen owns the still-live child on any exceptional path;
                # its context manager alone would otherwise block on wait.
                child.kill()
                child.wait()
                raise
        elapsed = (time.perf_counter() - started) * 1000
        stdout.seek(0)
        stderr.seek(0)
        result = subprocess.CompletedProcess(command, child.returncode,
                                             stdout.read().decode(), stderr.read().decode())
        result.check_returncode()
        return result, elapsed, (usage.ru_utime + usage.ru_stime) * 1000, usage.ru_maxrss


def measure(binary, fixture, output, mode, dpr, workload, diagnostics=True, require_number=False, require_fusion=False):
    screenshot, dom = output.with_suffix(".png"), output.with_suffix(".html")
    env = dict(os.environ)
    for knob in tuple(env):
        if knob.startswith("RENDER_JS_") or knob.startswith("RENDER_TRACE_NATIVE"):
            env.pop(knob, None)
    if diagnostics:
        env["RENDER_JS_BYTECODE_STATS"] = "1"
    if mode == "ast":
        env["RENDER_JS_NO_BYTECODE"] = "1"
    result, elapsed, cpu_elapsed, peak_rss = measured_child(
        [str(binary), "--proxy", "direct", "--url", str(fixture),
         "--out", str(screenshot), "--dump-dom", str(dom), "--width", "1180",
         "--height", "780", "--dpr", str(dpr), "--wait-ms", "15000", "--print-health"],
        env, timeout=60,
    )
    health = json.loads(result.stdout)
    if health["timed_out"] or health["ready_state"] != "complete" or health["scripts_failed"] or health["scripts_threw"]:
        raise RuntimeError(f"Unsuccessful page: {health}")
    tracked = [f"{kind}{i}" for kind in ("label", "status") for i in range(ROWS)] if workload.endswith("dashboard") else []
    parsed = Output(tracked)
    dom_html = dom.read_text(encoding="utf-8")
    parsed.feed(dom_html)
    report = json.loads(parsed.data["metrics"])
    # The hidden metrics element contains measured durations as well as its
    # independently verified checksums. Exclude only that one element's text
    # when comparing the entire serialized DOM, not the rendered row/status
    # labels, structure, attributes, or script source.
    stable_dom, matches = re.subn(r'(<pre\b[^>]*\bid=(["\'])metrics\2[^>]*>).*?(</pre>)',
                                  r'\1<metrics-excluded>\3', dom_html,
                                  flags=re.IGNORECASE | re.DOTALL)
    if matches != 1:
        raise RuntimeError(f"Expected exactly one hidden metrics element, got {matches}")
    if workload.endswith("dashboard"):
        if parsed.data["state"] != f"READY: {BATCHES} updates · {ROWS} live rows":
            raise RuntimeError("Dashboard event handlers never completed")
        if report["viewport"] != [1180, 780, dpr] or len(report["durations"]) != BATCHES:
            raise RuntimeError("Incorrect dashboard viewport or missing event handlers")
        checks = [dashboard_expected(batch)[0] for batch in range(BATCHES)]
        _, labels, statuses = dashboard_expected(BATCHES - 1)
        if report["checks"] != checks or report["final"] != labels:
            raise RuntimeError("Incorrect dashboard computation or final state")
        if [parsed.data[f"label{i}"] for i in range(ROWS)] != labels or [parsed.data[f"status{i}"] for i in range(ROWS)] != statuses:
            raise RuntimeError("Incorrect rendered dashboard DOM")
    else:
        if parsed.data["state"] != "READY: JS checksums completed":
            raise RuntimeError("JS fixture never completed")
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
    expect_vm = mode == "vm" and workload != "fallback-dashboard"
    if diagnostics and mode != "baseline" and (not stats or (executed > 0) != expect_vm):
        raise RuntimeError(f"Expected actual bytecode {mode} execution counters, got: {stats}")
    fallbacks = sum(int(match) for line in stats for match in re.findall(r"\bfallback: (\d+)", line))
    if diagnostics and mode == "vm" and workload == "fallback-dashboard" and fallbacks == 0:
        raise RuntimeError(f"Fallback dashboard unexpectedly missed actual AST fallback: {stats}")
    guarded = sum(int(match) for line in stats for match in re.findall(r"\bguarded_fields_executed: (\d+)", line))
    if diagnostics and workload.startswith("property-") and mode != "baseline" and (guarded > 0) != (mode == "vm"):
        raise RuntimeError(f"Expected actual guarded-field {mode} execution counters, got: {stats}")
    number_calls = sum(int(match) for line in stats for match in re.findall(r"\bnumber_executed: (\d+)", line))
    if diagnostics and require_number and mode != "baseline" and (number_calls > 0) != (mode == "vm"):
        raise RuntimeError(f"Expected actual typed Number loop {mode} counters, got: {stats}")
    fused_calls = sum(int(match) for line in stats for match in re.findall(r"\bfused_calls_executed: (\d+)", line))
    if diagnostics and require_fusion and mode != "baseline" and (fused_calls > 0) != (mode == "vm"):
        raise RuntimeError(f"Expected actual fused compact {mode} counters, got: {stats}")
    return {
        "mode": mode, "dpr": dpr, "workload": workload, "diagnostics": diagnostics, "fresh_process_ms": elapsed, "child_cpu_ms": cpu_elapsed, "workloads": report,
        "peak_rss_kib": peak_rss,
        "png_sha256": hashlib.sha256(png).hexdigest(),
        "stable_dom_sha256": hashlib.sha256(stable_dom.encode()).hexdigest(),
        "stable_health_sha256": hashlib.sha256(json.dumps({k: v for k, v in health.items()
            if k not in ("url", "final_url", "elapsed_ms")}, sort_keys=True).encode()).hexdigest(),
        "stats": stats,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="release candidate render-headless")
    parser.add_argument("--baseline", type=Path, help="optional old render-headless executable")
    parser.add_argument("--runs", type=int, default=6, help="use a multiple of comparison arms for balanced order (default: 6)")
    parser.add_argument("--workload", choices=("js", "dashboard", "lexical-js", "lexical-dashboard", "property-js", "property-dashboard", "fallback-dashboard"), default="js",
                        help="dashboard covers 160 live DOM rows; lexical-* uses let/const; property-* adds ordinary config/record fields; fallback-dashboard exercises dynamic arrays/closures/DOM")
    parser.add_argument("--dpr", type=int, choices=(1, 2), nargs="+", default=[1, 2])
    parser.add_argument("--diagnostics-off", action="store_true",
                        help="production timing only, after a diagnostic tier/checksum smoke; disables counter assertion")
    parser.add_argument("--require-number-tier", action="store_true",
                        help="assert actual typed Number loop execution in diagnostic JS workload")
    parser.add_argument("--require-fusion-tier", action="store_true",
                        help="assert actual fused compact execution in diagnostic eligible workload")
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
        if args.workload.endswith("dashboard"):
            make_dashboard_fixture(fixture, lexical=args.workload.startswith("lexical-"),
                                   properties=args.workload.startswith("property-"),
                                   fallback=args.workload == "fallback-dashboard")
        else:
            make_fixture(fixture, lexical=args.workload.startswith("lexical-"),
                         properties=args.workload.startswith("property-"))
        for dpr in args.dpr:
            hashes = set()
            health_hashes = set()
            dom_hashes = set()
            for rep in range(args.runs):
                names = list(modes)
                # Each complete cycle places every arm exactly once in each
                # position. Reverse between cycles, not every odd sample:
                # reversing on odd samples cancels rotation for two arms.
                cycle, offset = divmod(rep, len(names))
                if cycle % 2:
                    names.reverse()
                names = names[offset:] + names[:offset]
                for mode in names:
                    row = measure(modes[mode], fixture, root / f"{dpr}-{rep}-{mode}", mode, dpr, args.workload,
                                  diagnostics=not args.diagnostics_off, require_number=args.require_number_tier, require_fusion=args.require_fusion_tier)
                    row["repeat"] = rep
                    hashes.add(row["png_sha256"])
                    health_hashes.add(row["stable_health_sha256"])
                    dom_hashes.add(row["stable_dom_sha256"])
                    rows.append(row)
                    print(json.dumps(row), flush=True)
            if len(hashes) != 1:
                raise RuntimeError(f"DPR {dpr}: page pixels changed across modes")
            if len(health_hashes) != 1:
                raise RuntimeError(f"DPR {dpr}: stable page health/geometry changed across modes")
            if len(dom_hashes) != 1:
                raise RuntimeError(f"DPR {dpr}: serialized DOM changed across modes")
    for dpr in args.dpr:
        for mode in modes:
            series = [row for row in rows if row["dpr"] == dpr and row["mode"] == mode]
            cpu = [row["child_cpu_ms"] for row in series if row["child_cpu_ms"] is not None]
            cpu_label = f", child CPU {statistics.median(cpu):.2f} ms" if cpu else ""
            rss = [row["peak_rss_kib"] for row in series if row["peak_rss_kib"] is not None]
            rss_label = f", peak RSS {statistics.median(rss):.0f} KiB" if rss else ""
            print(f"DPR={dpr} {mode}: fresh process {statistics.median(row['fresh_process_ms'] for row in series):.2f} ms{cpu_label}{rss_label}")
            if args.workload.endswith("dashboard"):
                handlers = [row["workloads"]["durations"] for row in series]
                print(f"  scripted handler: first {statistics.median(item[0] for item in handlers):.3f} ms, "
                      f"warm {statistics.median(t for item in handlers for t in item[1:]):.3f} ms")
                continue
            for name in SOURCES:
                workloads = [row["workloads"][name] for row in series]
                print(f"  {name}: construct {statistics.median(item['construct_ms'] for item in workloads):.3f} ms, "
                      f"first {statistics.median(item['call_ms'][0] for item in workloads):.3f} ms, "
                      f"warm {statistics.median(t for item in workloads for t in item['call_ms'][1:]):.3f} ms")


if __name__ == "__main__":
    main()
