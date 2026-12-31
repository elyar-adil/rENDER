"""WPT's real testharness.js in the browser page runtime.

Only the standard vendor hook /resources/testharnessreport.js is extended
with a transport-only callback. Original test pages, test harness,
assertions, expected outcomes and resources are unmodified. The callback
writes genuine completion/subtest status and official debug assertion
records to a random result node *after* the harness completes. The native
headless driver waits for this node. No callback/partial test/zero assertions
is an incomplete result, not a pass.
"""
from html.parser import HTMLParser
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile

import browser_reftest as browser


def metadata(kind,source,url,data):
    if kind!="testharness" or not browser.supported_document(url) or browser.safe_path(url)!=source:
        return None,"non-HTML, generated, substituted, or dynamic test URL"
    meta=data[1]
    if not isinstance(meta,dict) or any(k not in ("timeout",) for k in meta):
        return None,"testdriver, generated or unsupported harness environment"
    if meta.get("timeout") not in (None,"long"):
        return None,"unknown timeout metadata"
    return {"long_timeout":meta.get("timeout")=="long"},None

def reporter(token):
    # The token names the transport marker only; test logic is never changed.
    return ("""
;(function(){
  var token = %s;
  try { setup({debug:true}); } catch (exception) {}
  var results = [];
  add_result_callback(function(test) {
    results.push({name:String(test.name),status:Number(test.status)});
  });
  add_completion_callback(function(tests,status,asserts) {
    var finalTests = [];
    for (var i=0;i<tests.length;i++) {
      finalTests.push({name:String(tests[i].name),status:Number(tests[i].status)});
    }
    var record = {token:token,harnessStatus:Number(status.status),
      numTests:tests.length,results:results,finalTests:finalTests,
      numAsserts:asserts ? asserts.length : 0};
    var box = document.createElement('pre');
    box.setAttribute('id',token);
    box.setAttribute('hidden','');
    box.textContent = JSON.stringify(record);
    document.documentElement.appendChild(box);
  });
})();
""" % json.dumps(token)).encode("utf-8")


class HarnessHandler(browser.StaticHandler):
    def content(self,file,path):
        original=super().content(file,path)
        token=getattr(self.server,"report_token",None)
        if path=="resources/testharnessreport.js" and token:
            addition=reporter(token)
            self.server.reporter_hashes={"original":hashlib.sha256(original).hexdigest(),
                                         "callback":hashlib.sha256(addition).hexdigest()}
            return original+b"\n"+addition
        return original


class ResultNode(HTMLParser):
    def __init__(self,token):
        super().__init__(convert_charrefs=True)
        self.token=token
        self.inside=False
        self.found=0
        self.closed=False
        self.parts=[]
    def handle_starttag(self,tag,attrs):
        if tag=="pre" and dict(attrs).get("id")==self.token:
            self.found+=1
            self.inside=True
    def handle_endtag(self,tag):
        if self.inside and tag=="pre":
            self.inside=False
            self.closed=True
    def handle_data(self,data):
        if self.inside:self.parts.append(data)
    def result(self):
        if self.found!=1 or self.inside or not self.closed:
            raise ValueError("missing/ambiguous harness completion")
        return json.loads("".join(self.parts))


def verdict(record,token):
    if (not isinstance(record,dict) or record.get("token")!=token
        or type(record.get("harnessStatus")) is not int
        or type(record.get("numTests")) is not int
        or type(record.get("numAsserts")) is not int):
        return "incomplete"
    # The official testharness-wide status is separate from per-test results.
    if record["harnessStatus"]==2:return "timeout"
    if record["harnessStatus"]!=0:return "fail"
    tests=record.get("results")
    end=record.get("finalTests")
    if not isinstance(tests,list) or not isinstance(end,list) or not tests:
        return "incomplete"
    if len(tests)!=record["numTests"] or len(end)!=len(tests):
        return "incomplete"
    def keys(items):
        if any(not isinstance(x,dict) or type(x.get("status")) is not int or
               not isinstance(x.get("name"),str) for x in items):
            raise ValueError("invalid test status")
        return sorted((x["name"],x["status"]) for x in items)
    try:
        if keys(tests)!=keys(end):return "incomplete"
    except ValueError:return "incomplete"
    if any(t["status"]!=0 for t in tests):return "fail"
    # Debug gathers real assert records. No assertion evidence = no pass.
    if record["numAsserts"]<1:return "incomplete"
    return "pass"


class Driver:
    def __init__(self,host,engine):
        self.http=host
        self.engine=Path(engine).resolve()
    def case(self,row,timeout):
        url=row["url"]
        token="render-wpt-report-"+secrets.token_hex(16)
        self.http.report_token=token
        self.http.reporter_hashes=None
        mark=self.http.mark()
        target=self.http.origin+"/"+url.lstrip("/")
        limit=max(timeout,60) if row.get("browser_harness",{}).get("long_timeout") else min(timeout,20)
        with tempfile.TemporaryDirectory(prefix="wpt-browser-harness-") as d:
            d=Path(d);dom=d/"document.html";health=d/"health.json"
            command=[str(self.engine),"--url",target,"--health",str(health),"--dump-dom",str(dom),
                     "--proxy",self.http.origin,"--width","800","--height","600","--dpr","1",
                     "--wait-ms",str(int(limit*1000)),"--wpt-harness-report",token,"--fail-on-timeout"]
            env=dict(os.environ)
            for k in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy","NO_PROXY","no_proxy"):
                env.pop(k,None)
            try:
                proc=subprocess.run(command,env=env,capture_output=True,timeout=limit+15,check=False)
            except subprocess.TimeoutExpired:
                return dict(outcome="timeout",evidence={"reason":"headless process deadline"})
            events,finished=self.http.completed(mark)
            bad=[e for e in events if e["status"]!=200]
            info={}
            if health.is_file():
                try:info=json.loads(health.read_text())
                except (OSError,json.JSONDecodeError):pass
            evidence={k:info.get(k) for k in ("ready_state","timed_out","dom_elements","scripts_queued",
                      "scripts_executed","scripts_failed","scripts_threw","testharness_evidence")}
            evidence.update(requests=len(events),bad_requests=bad[:10],exit_status=proc.returncode,
                            reporter=self.http.reporter_hashes)
            if info.get("timed_out"):return dict(outcome="timeout",evidence=evidence)
            if proc.returncode<0:return dict(outcome="crash",evidence=evidence)
            if bad:
                status="infrastructure" if any(e["status"] in (404,500) for e in bad) else "unsupported"
                return dict(outcome=status,evidence=evidence)
            if (proc.returncode or not finished or not self.http.reporter_hashes or not dom.is_file()
                or not isinstance(info.get("final_url"),str)
                or browser.normalized_url(info["final_url"])!=browser.normalized_url(target)
                or info.get("ready_state")!="complete" or not info.get("dom_elements") or not events
                or not info.get("testharness_evidence")
                or info["testharness_evidence"].get("waiting") or info["testharness_evidence"].get("blocked_file_fonts")
                or info.get("scripts_failed")!=0 or info.get("scripts_threw")!=0):
                return dict(outcome="incomplete",evidence=evidence)
            try:
                parser=ResultNode(token);parser.feed(dom.read_text());record=parser.result()
            except (OSError,ValueError,TypeError) as e:
                return dict(outcome="incomplete",evidence=dict(evidence,reason=str(e)))
            status=verdict(record,token)
            # Keep exact test names/statuses, but no private content or DOM.
            evidence["record"]=record
            evidence["assertions_evaluated"]=record.get("numAsserts",0)
            evidence["pass_evidence"]="full" if status=="pass" else "incomplete"
            return dict(outcome=status,evidence=evidence)


def validate_pass(original,evidence):
    if (not evidence.get("reporter") or evidence.get("exit_status")!=0
        or not evidence.get("requests") or not evidence.get("dom_elements")
        or any(len(evidence["reporter"].get(k,""))!=64 for k in ("original","callback"))
        or evidence.get("ready_state")!="complete" or evidence.get("bad_requests")!=[]
        or evidence.get("timed_out") is not False or evidence.get("scripts_failed")!=0
        or evidence.get("scripts_threw")!=0 or evidence.get("testharness_evidence",{}).get("waiting") is not False
        or evidence.get("testharness_evidence",{}).get("blocked_file_fonts")!=0
        or evidence.get("pass_evidence")!="full"):
        raise ValueError("testharness pass without actual complete browser evidence")
    record=evidence.get("record",{})
    if not isinstance(record.get("token"),str) or verdict(record,record["token"])!="pass":
        raise ValueError("invalid or vacuous testharness verdict")
    if evidence.get("assertions_evaluated")!=record["numAsserts"]:
        raise ValueError("assertion count differs from actual result")
