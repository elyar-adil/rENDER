#!/usr/bin/env python3
"""Validation-only causal error-observation for pinned official Next NewsSite.

No production fix, timing, altered application bundle, or external page traffic.
The original closed journey harness is imported unchanged.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import threading

spec = importlib.util.spec_from_file_location("journey", Path(__file__).with_name("news-journey.py"))
journey = importlib.util.module_from_spec(spec)
spec.loader.exec_module(journey)
FLAG = "RENDER_NEWS_ERROR_DIAGNOSTIC"
NEUTRAL = b"""<!doctype html><meta charset=utf-8><title>Neutral error console control</title>
<body><script>
var touched = 0;
try { throw new TypeError("neutral-type-error"); } catch(e) { console.error(e); }
var item = {message:"neutral-own-message",stack:"neutral-own-stack"};
Object.defineProperty(item,"name",{get:function(){touched++;throw new Error("getter MUST NOT run");}});
console.error(item);
console.error({message:"x".repeat(700)});
for(var i=0;i<30;i++) console.error({message:"neutral-bounded-"+i});
document.body.textContent="Neutral diagnostic complete getter calls="+touched;
</script></body>"""


def headless(binary, url, proxy, out, env):
    out.mkdir()
    args = [str(binary),"--url",url,"--proxy",proxy,"--width","1180","--height","684",
            "--wait-ms","45000","--dump-dom",str(out/"dom.html"),"--out",str(out/"frame.png"),
            "--print-health"]
    r = sp.run(args, env=env, stdout=sp.PIPE, stderr=sp.PIPE, timeout=75, check=False)
    (out/"stdout.log").write_bytes(r.stdout)
    (out/"stderr.log").write_bytes(r.stderr)
    assert r.returncode == 0, (r.returncode, r.stderr[-3000:])
    health = json.loads(r.stdout.decode().splitlines()[-1])
    assert health["ready_state"]=="complete" and not health["timed_out"],health
    return [l for l in r.stderr.decode(errors="replace").splitlines() if "[news-error-diagnostic]" in l]


def run_control(binary, out):
    out.mkdir()
    server=journey.ClosedHTTP({"/neutral.html":NEUTRAL})
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    try:
        journey.canary(server)
        enabled={**os.environ,FLAG:"1"}
        disabled={k:v for k,v in os.environ.items() if k!=FLAG}
        off=headless(binary,server.origin+"/neutral.html",server.origin,out/"off",disabled)
        on=headless(binary,server.origin+"/neutral.html",server.origin,out/"on",enabled)
        assert off==[] and len(on)==24,(off,on)
        assert 'own_message=Some("neutral-type-error")' in on[0] and 'prototype_name=Some("TypeError")' in on[0],on[0]
        assert 'own_name=None' in on[1] and 'own_message=Some("neutral-own-message")' in on[1] and 'own_stack=Some("neutral-own-stack")' in on[1],on[1]
        assert 'own_message=Some("'+"x"*512+'")' in on[2] and "x"*513 not in on[2],on[2]
        for name in ("frame.png","dom.html"):
            a=(out/"off"/name).read_bytes();b=(out/"on"/name).read_bytes()
            assert a==b,(name,hashlib.sha256(a).hexdigest(),hashlib.sha256(b).hexdigest())
        assert "Neutral diagnostic complete getter calls=0" in (out/"on"/"dom.html").read_text()
        print("Neutral diagnostic 24 bounded object observations, 512 units, no getter calls, identical off/on DOM and pixels PASS",flush=True)
        return on
    finally:
        server.shutdown();server.server_close();thread.join(timeout=5)
        journey.save_json(out/"requests.json",server.events)


def main():
    p=argparse.ArgumentParser()
    for key in ("upstream","native","headless","chrome","output"):
        p.add_argument("--"+key,type=Path,required=True)
    a=p.parse_args()
    a.output.mkdir(parents=True,exist_ok=False)
    shutil.copyfile(a.upstream/"LICENSE",a.output/"Speedometer-LICENSE")
    control=run_control(a.headless.resolve(),a.output/"neutral")
    files=journey.verify_exports(a.upstream)
    server=journey.ClosedHTTP(files)
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    try:
        journey.canary(server);journey.verify_http_bytes(server)
        out=a.output/"news-next";out.mkdir()
        url=server.origin+"/news-next/dist/index.html#/home"
        # Independent exact original Chrome journey, no runtime instrumentation.
        chrome=journey.actual_chrome(a.chrome.resolve(),url,"news-next",server.origin,out)
        assert chrome["passed"],chrome.get("error")
        os.environ[FLAG]="1"
        native=journey.actual_native(a.native.resolve(),url,"news-next",server.origin,out,chrome)
        runtime_lines=[l for l in (out/"native.log").read_text(errors="replace").splitlines() if "[news-error-diagnostic]" in l]
        headless_lines=headless(a.headless.resolve(),url,server.origin,out/"headless",{**os.environ,FLAG:"1"})
        report={"neutral_control_count":len(control),"chrome_passed":chrome["passed"],"native_passed":native["passed"],
                "native_error":native.get("error"),"native_observations":runtime_lines,"headless_observations":headless_lines}
        journey.save_json(a.output/"report.json",report)
        print("ACTUAL OFFICIAL NEXT ERROR OBSERVATION",json.dumps(report),flush=True)
        # Diagnosis success is not journey success. If the exception's own
        # data is unavailable, record that fact rather than guessing.
        assert runtime_lines and headless_lines,"actual error data unobserved; no cause inferred"
    finally:
        server.shutdown();server.server_close();thread.join(timeout=5)
        journey.save_json(a.output/"requests.json",server.events)


if __name__=="__main__":
    main()
