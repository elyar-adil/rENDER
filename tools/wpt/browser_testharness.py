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
import http.client
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

import browser_reftest as browser


PIN = "c7fdee80f3f17b4e9813964916afdfd57ace863f"
# Only real Window globals at this stage. Worker/secure/server/testdriver
# variants retain their original inventory entries without a fake adapter.
WINDOW_WRAPPERS = {
    ".window.html": (".window.js", "WindowHandler"),
    ".any.html": (".any.js", "AnyHtmlHandler"),
    ".any.window-module.html": (".any.js", "WindowModulesHandler"),
}


def generated_window(url):
    if not browser.supported_document(url):
        return None
    path=browser.safe_path(url)
    for suffix,(source_suffix,handler) in WINDOW_WRAPPERS.items():
        if path.endswith(suffix):
            return path[:-len(suffix)]+source_suffix,handler
    return None


def metadata(kind,source,url,data):
    if kind!="testharness" or not browser.supported_document(url):
        return None,"non-HTML, substituted, or dynamic test URL"
    generated=generated_window(url)
    if browser.safe_path(url)!=source and (not generated or generated[0]!=source):
        return None,"generated context not connected or source mismatch"
    meta=data[1]
    is_generated=browser.safe_path(url)!=source
    allowed=("timeout","script_metadata") if is_generated else ("timeout",)
    if not isinstance(meta,dict) or any(k not in allowed for k in meta):
        return None,"testdriver or unsupported harness environment"
    if meta.get("timeout") not in (None,"long"):
        return None,"unknown timeout metadata"
    if is_generated:
        # These are the real upstream Window wrapper's supported META
        # directives, not substitute code. The official handler reads them
        # itself from the original JS file. Keep testdriver and unrecognized
        # directives outside this adapter rather than ignoring a dependency.
        directives=meta.get("script_metadata",[])
        if not isinstance(directives,list):
            return None,"invalid script metadata"
        for item in directives:
            if not isinstance(item,list) or len(item)!=2 or any(not isinstance(v,str) for v in item):
                return None,"invalid script metadata"
            key,value=item
            if key not in ("title","script","global","timeout","variant","spec"):
                return None,"unknown script metadata"
            if key=="script" and "testdriver" in value.lower():
                return None,"testdriver script not connected"
    profile={"long_timeout":meta.get("timeout")=="long"}
    if is_generated:
        profile["generated_window"]=generated[1]
    return profile,None


class OfficialWindowServer:
    """Serve a generated Window document with the pinned upstream handler.

    Only this isolated loopback service invokes official WPT Python wrappers.
    No arbitrary Python/asis/pipe route is registered, and the outer static
    server still blocks every external origin, secure/dynamic context and bad
    resource. The original test JS, META directives and upstream wrapper bytes
    are unchanged. A missing/mismatched wrapper is never a pass.
    """
    def __init__(self,root):
        self.root=Path(root).resolve()
        revision=subprocess.check_output(["git","-C",str(self.root),"rev-parse","HEAD"],text=True).strip()
        if revision!=PIN:
            raise ValueError("generated WPT handlers require exact pinned source")
        subprocess.run(["git","-C",str(self.root),"diff","--quiet","HEAD","--",
                        "tools/serve","tools/wptserve","tools/manifest","tools/localpaths.py",
                        "tools/third_party"],check=True)
        # Use the official project's vendored import paths, not reimplemented
        # wrapper templates or assumptions about META directives.
        sys.path.insert(0,str(self.root/"tools"))
        import localpaths
        from serve import serve
        from wptserve.server import WebTestHttpd
        if Path(localpaths.repo_root).resolve()!=self.root:
            raise ValueError("WPT generated handler checkout differs")
        routes=[("GET","*"+suffix,getattr(serve,handler)(base_path=str(self.root)))
                for suffix,(_,handler) in WINDOW_WRAPPERS.items()]
        self.http=WebTestHttpd(host="127.0.0.1",port=0,doc_root=str(self.root),routes=routes)
        self.http.start()

    def response(self,url,source,handler):
        expected=generated_window(url)
        if expected!=(source,handler):
            raise ValueError("generated WPT source mismatch")
        file=(self.root/source).resolve()
        if not file.is_relative_to(self.root) or not file.is_file():
            raise ValueError("generated WPT source missing from pinned checkout")
        # Do not run dynamic substituted headers in this deliberately limited
        # adapter. The upstream handler still emits the original static ones.
        browser.static_headers(file,self.root)
        target=urlsplit(url)
        address=target.path+("?" + target.query if target.query else "")
        conn=http.client.HTTPConnection("127.0.0.1",self.http.port,timeout=15)
        try:
            conn.request("GET",address)
            response=conn.getresponse()
            data=response.read()
            ignored={"content-length","transfer-encoding","connection","upgrade","proxy-connection","trailer","keep-alive"}
            headers=[(k,v) for k,v in response.getheaders() if k.lower() not in ignored]
            evidence={"source":source,"handler":handler,"revision":PIN,
                      "source_sha256":hashlib.sha256(file.read_bytes()).hexdigest(),
                      "wrapper_sha256":hashlib.sha256(data).hexdigest(),
                      "status":response.status}
            return response.status,headers,data,evidence
        finally:
            conn.close()

    def close(self):
        self.http.stop()


def reporter(token):
    # The token names the transport marker only; test logic is never changed.
    return ("""
;(function(){
  var token = %s;
  try { setup({debug:true}); } catch (exception) {}
  var results = [];
  add_result_callback(function(test) {
    results.push({name:String(test.name),status:Number(test.status),message:String(test.message||"")});
  });
  add_completion_callback(function(tests,status,asserts) {
    var finalTests = [];
    for (var i=0;i<tests.length;i++) {
      finalTests.push({name:String(tests[i].name),status:Number(tests[i].status),message:String(tests[i].message||"")});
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
    def generated_response(self,url,path):
        target=getattr(self.server,"generated_target",None)
        if target is None:
            return None
        expected_url,source,handler=target
        # Fragments are navigation state, not part of the HTTP request.
        if browser.normalized_url(url)[:2]!=browser.normalized_url(expected_url)[:2]:
            return None
        if generated_window(url)!=(source,handler):
            return 501,[("Content-Type","text/plain")],b"generated WPT source mismatch"
        if self.headers.get("Range"):
            return 501,[("Content-Type","text/plain")],b"generated WPT range request not connected"
        try:
            upstream=getattr(self.server,"official_window_server",None)
            if upstream is None:
                upstream=OfficialWindowServer(self.server.root)
                self.server.official_window_server=upstream
            status,headers,data,evidence=upstream.response(url,source,handler)
            self.server.generated_evidence=evidence
            return status,headers,data
        except (OSError,ValueError,ImportError,subprocess.CalledProcessError) as error:
            self.server.generated_evidence={"source":source,"handler":handler,"error":str(error)}
            return 501,[("Content-Type","text/plain")],b"official generated WPT wrapper unavailable"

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
        self.http.generated_evidence=None
        profile=row.get("browser_harness",{})
        generated=profile.get("generated_window")
        self.http.generated_target=(url,row["source"],generated) if generated else None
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
            if generated:
                evidence["generated_wrapper"]=self.http.generated_evidence
            if info.get("timed_out"):return dict(outcome="timeout",evidence=evidence)
            if proc.returncode<0:return dict(outcome="crash",evidence=evidence)
            if bad:
                status="infrastructure" if any(e["status"] in (404,500) for e in bad) else "unsupported"
                return dict(outcome=status,evidence=evidence)
            if (proc.returncode or not finished or not self.http.reporter_hashes or not dom.is_file()
                or (generated and not valid_generated_evidence(row,self.http.generated_evidence))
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


def valid_generated_evidence(original,evidence):
    handler=original.get("browser_harness",{}).get("generated_window")
    if not handler:
        return True
    return (isinstance(evidence,dict) and evidence.get("status")==200
            and evidence.get("revision")==PIN and evidence.get("handler")==handler
            and evidence.get("source")==original.get("source")
            and all(isinstance(evidence.get(k),str) and len(evidence[k])==64
                    and all(c in "0123456789abcdef" for c in evidence[k])
                    for k in ("source_sha256","wrapper_sha256")))


def validate_pass(original,evidence):
    if not valid_generated_evidence(original,evidence.get("generated_wrapper")):
        raise ValueError("generated testharness pass without official upstream wrapper evidence")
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
