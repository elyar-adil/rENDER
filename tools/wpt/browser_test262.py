"""Run the original embedded WPT Test262 classic Window wrappers.

The pinned upstream handlers produce outer and child documents (and strict
script), without rewriting tests, assert.js, the provider, or reporter.
The WPT parent completion is necessary but insufficient: prove that the
native child actually executed the exact source and the original harness.
Ordinary testharness assertion requirements are intentionally unchanged.
Parse-negative SyntaxError cases require the actual native compiler phase
and type independently of the original parent reporter. Runtime negatives
and module cases still require their own typed evidence.
"""
import hashlib
import http.client
import json
import logging
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

import browser_reftest as browser
import browser_testharness as harness

PIN = harness.PIN
CLASSIC = {
    ".test262.html": ("Test262WindowHandler", ".test262-test.html", ".js"),
    ".test262.strict.html": ("Test262StrictWindowHandler",
                             ".test262-test.strict.html", ".test262.strict.js"),
}
ROUTES = {
    ".test262.html": "Test262WindowHandler",
    ".test262-test.html": "Test262WindowTestHandler",
    ".test262.strict.html": "Test262StrictWindowHandler",
    ".test262-test.strict.html": "Test262StrictWindowTestHandler",
    ".test262.strict.js": "Test262StrictHandler",
}
REQUIRED_HARNESS = (
    "/resources/test262/test262-reporter.js",
    "/third_party/test262/harness/assert.js",
    "/third_party/test262/harness/sta.js",
    "/resources/test262/test262-provider.js",
)


def metadata(kind, source, url, data):
    if kind != "test262" or not browser.supported_document(url):
        return None, "not a classic embedded Test262 Window"
    if not source.startswith(("third_party/test262/test/", "infrastructure/test262/")):
        return None, "not a pinned embedded Test262 source"
    parsed = urlsplit(url)
    if parsed.query or parsed.fragment:
        return None, "variant URL not connected"
    path = browser.safe_path(url)
    for suffix, (handler, child, script) in CLASSIC.items():
        if path.endswith(suffix) and path[:-len(suffix)] + ".js" == source:
            meta = data[1]
            if (not isinstance(meta, dict) or any(k not in ("timeout","script_metadata") for k in meta)
                or meta.get("timeout") not in (None, "long")):
                return None, "unsupported Test262 wrapper metadata"
            helpers=[]
            directives=meta.get("script_metadata",[])
            if not isinstance(directives,list):
                return None, "unsupported Test262 script metadata"
            for item in directives:
                if (not isinstance(item,list) or len(item)!=2 or item[0]!="script" or
                    not isinstance(item[1],str) or
                    not (item[1].startswith("/resources/test262/") or
                         item[1] in ("/third_party/test262/harness/assert.js",
                                     "/third_party/test262/harness/sta.js")) or
                    not item[1].endswith(".js") or browser.safe_path(item[1])!=item[1][1:]):
                    return None, "unsupported Test262 script metadata"
                helpers.append(item[1])
            base = "/" + source[:-3]
            return dict(outer=handler, child=base+child, script=base+script,
                        helpers=helpers,long_timeout=meta.get("timeout") == "long"), None
    return None, "module or unconnected embedded Test262 context"


class OfficialTest262Server:
    def __init__(self, root):
        self.root = Path(root).resolve()
        if subprocess.check_output(["git", "-C", str(self.root), "rev-parse", "HEAD"], text=True).strip() != PIN:
            raise ValueError("Test262 handlers require exact pinned WPT")
        subprocess.run(["git", "-C", str(self.root), "diff", "--quiet", "HEAD", "--",
                        "tools", "resources", "infrastructure/test262",
                        "third_party/test262"], check=True)
        sys.path.insert(0, str(self.root/"tools"))
        import localpaths
        from serve import serve
        from wptserve.server import WebTestHttpd
        if Path(localpaths.repo_root).resolve() != self.root:
            raise ValueError("Test262 handler checkout differs")
        self.parse = serve.test262_parse
        self.http = WebTestHttpd(host="127.0.0.1", port=0, doc_root=str(self.root),
            routes=[("GET", "*"+suffix, getattr(serve, name)(base_path=str(self.root)))
                    for suffix,name in ROUTES.items()])
        self.http.start()

    def source_metadata(self, source):
        file = (self.root/source).resolve()
        if not file.is_relative_to(self.root) or not file.is_file():
            raise ValueError("original Test262 source missing")
        browser.static_headers(file, self.root)
        raw = file.read_bytes()
        parsed = self.parse(logging.getLogger(__name__), raw.decode("utf-8"), source)
        if parsed is None:
            raise ValueError("missing original Test262 frontmatter")
        includes = parsed.includes or []
        if not isinstance(includes,list) or any(not isinstance(x,str) or
            browser.safe_path("/third_party/test262/harness/"+x) != "third_party/test262/harness/"+x
            for x in includes):
            raise ValueError("invalid original Test262 includes")
        return dict(source=source, source_sha256=hashlib.sha256(raw).hexdigest(),
                    negative=parsed.negative, module=parsed.is_module,
                    async_test=parsed.is_async, only_strict=parsed.is_only_strict,
                    includes=includes)

    def response(self, path, source_meta):
        suffix, name = next((item for item in ROUTES.items() if path.endswith(item[0])),
                            (None, None))
        if not suffix or path[1:-len(suffix)]+".js" != source_meta["source"]:
            raise ValueError("generated Test262 source mismatch")
        conn = http.client.HTTPConnection("127.0.0.1", self.http.port, timeout=15)
        try:
            conn.request("GET", path)
            response = conn.getresponse()
            raw = response.read()
            ignored = {"content-length","transfer-encoding","connection","upgrade",
                       "proxy-connection","trailer","keep-alive"}
            headers = [(k,v) for k,v in response.getheaders() if k.lower() not in ignored]
            proof = dict(path=path,handler=name,revision=PIN,status=response.status,
                         source_sha256=source_meta["source_sha256"],
                         wrapper_sha256=hashlib.sha256(raw).hexdigest())
            return response.status,headers,raw,proof
        finally:
            conn.close()

    def close(self):
        self.http.stop()


class Handler(harness.HarnessHandler):
    def generated_response(self,url,path):
        row = getattr(self.server,"test262_row",None)
        if row is None:
            return None
        profile = row["browser_test262"]
        accepted = [row["url"],profile["child"]]
        if profile["script"].endswith(".test262.strict.js"):
            accepted.append(profile["script"])
        if url not in accepted:
            return None
        if self.headers.get("Range"):
            return 501,[("Content-Type","text/plain")],b"range unavailable"
        try:
            upstream = self.server.official_window_server
            status,headers,raw,proof = upstream.response(url,self.server.source_meta)
            self.server.test262_wrappers.append(proof)
            return status,headers,raw
        except (OSError,ValueError) as error:
            self.server.test262_error = str(error)
            return 501,[("Content-Type","text/plain")],b"original wrapper unavailable"


def script_trace(audit,origin):
    """Read bounded host-owned native evidence, never page console text."""
    if not isinstance(audit,dict) or audit.get("truncated") is not False or not isinstance(audit.get("records"),list):
        raise ValueError("missing or truncated native child-script audit")
    traces=[]
    home=urlsplit(origin)
    for item in audit["records"]:
        if not isinstance(item,dict) or any(not isinstance(item.get(k),str) for k in ("status","document","script")):
            raise ValueError("malformed native script trace")
        status,document,script=item["status"],item["document"],item["script"]
        if status not in ("completed","fetch-failed","execution-error"):
            raise ValueError("unknown native script status")
        for url in (document,script):
            parsed=urlsplit(url)
            if (parsed.scheme,parsed.netloc)!=(home.scheme,home.netloc):
                raise ValueError("unexpected external trace origin")
        phase=item.get("failure_phase")
        error_type=item.get("error_type")
        if phase not in (None,"parse","runtime") or error_type not in (None,"SyntaxError"):
            raise ValueError("unknown native typed error")
        if status!="execution-error" and (phase is not None or error_type is not None):
            raise ValueError("unexpected native typed error on successful script")
        traces.append(dict(status=status,document=urlsplit(document).path,
                           script=urlsplit(script).path,failure_phase=phase,error_type=error_type))
    return traces


def parent_status(record,token):
    # Exactly one original upstream async_test('Test'). The Test262
    # assertions execute in the original child, not via WPT debug assert_*.
    if not isinstance(record,dict) or record.get("token")!=token:
        return "incomplete"
    if type(record.get("harnessStatus")) is not int:
        return "incomplete"
    if record["harnessStatus"]==2: return "timeout"
    if record["harnessStatus"]!=0: return "fail"
    if type(record.get("numTests")) is not int or record["numTests"]!=1:
        return "incomplete"
    first,last=record.get("results"),record.get("finalTests")
    if not isinstance(first,list) or not isinstance(last,list) or len(first)!=1 or len(last)!=1 or first!=last:
        return "incomplete"
    result=first[0]
    if not isinstance(result,dict) or result.get("name")!="Test" or type(result.get("status")) is not int:
        return "incomplete"
    return "pass" if result["status"]==0 else "fail"


def hexhash(value):
    return isinstance(value,str) and len(value)==64 and all(c in "0123456789abcdef" for c in value)


def supported_parse_negative(meta):
    negative=meta.get("negative")
    return isinstance(negative,dict) and negative.get("phase")=="parse" and negative.get("type")=="SyntaxError"


def completed_source(row,evidence):
    p=row["browser_test262"]; meta=evidence.get("source_metadata",{})
    if (meta.get("source")!=row["source"] or not hexhash(meta.get("source_sha256"))
        or meta.get("module") is not False
        or (meta.get("negative") is not None and not supported_parse_negative(meta))
        or type(meta.get("async_test")) is not bool or type(meta.get("only_strict")) is not bool
        or (meta["only_strict"] and not p["script"].endswith(".test262.strict.js"))):
        return False
    includes=meta.get("includes")
    if not isinstance(includes,list) or any(not isinstance(x,str) for x in includes):
        return False
    # The pinned WPT manifest projects Test262's includes into
    # /resources/test262/ (except assert.js and sta.js). The original
    # Test262WindowTestBaseHandler instead serves every include from
    # /third_party/test262/harness/. Cross-check the manifest projection
    # against exact source frontmatter, then demand the actual native
    # requests and successful pre-source execution at the handler's URL.
    # This is not a substitution or ignored helper.
    manifest_helpers=[
        ("/third_party/test262/harness/" if x in ("assert.js","sta.js")
         else "/resources/test262/")+x for x in includes]
    if p.get("helpers") != manifest_helpers:
        return False
    required=set(REQUIRED_HARNESS)|{"/third_party/test262/harness/"+x for x in includes}|{p["script"]}
    if meta["async_test"]: required.add("/third_party/test262/harness/doneprintHandle.js")
    wrappers=evidence.get("wrappers",[])
    expected={row["url"]:p["outer"],p["child"]: (
        "Test262StrictWindowTestHandler" if p["script"].endswith(".test262.strict.js") else "Test262WindowTestHandler")}
    if p["script"].endswith(".test262.strict.js"): expected[p["script"]]="Test262StrictHandler"
    if (not isinstance(wrappers,list) or len(wrappers)!=len(expected) or
        {x.get("path"):x.get("handler") for x in wrappers}!=expected or
        any(x.get("revision")!=PIN or x.get("status")!=200 or
            x.get("source_sha256")!=meta["source_sha256"] or not hexhash(x.get("wrapper_sha256")) for x in wrappers)):
        return False
    observed=evidence.get("request_paths",[])
    if not isinstance(observed,list) or not (required|set(expected)|{"/resources/testharness.js","/resources/testharnessreport.js"}).issubset(observed):
        return False
    traces=evidence.get("child_script_trace",[])
    if not isinstance(traces,list) or any(not isinstance(x,dict) for x in traces):
        return False
    own=[x for x in traces if x.get("document")==p["child"]]
    # Every required harness/source must actually return successfully in the
    # original child. Additional script failures in the same child cannot
    # establish a pass merely because the parent callback was optimistic.
    scripts=[x.get("script") for x in own]
    if not required.issubset(scripts) or scripts.count(p["script"])!=1:
        return False
    negative=supported_parse_negative(meta)
    for x in own:
        if negative and x.get("script")==p["script"]:
            if not (x.get("status")=="execution-error" and x.get("failure_phase")=="parse"
                    and x.get("error_type")=="SyntaxError"):
                return False
        elif x.get("status")!="completed":
            return False
    source_index=scripts.index(p["script"])
    return all(scripts.index(script)<source_index for script in required-{p["script"]})


def validate_pass(row,evidence):
    record=evidence.get("record",{})
    if (evidence.get("exit_status")!=0 or evidence.get("ready_state")!="complete"
        or evidence.get("timed_out") is not False or not evidence.get("dom_elements")
        or evidence.get("bad_requests")!=[] or evidence.get("finished_requests") is not True
        or evidence.get("scripts_failed")!=0 or evidence.get("scripts_threw")!=0
        or evidence.get("testharness_evidence",{}).get("waiting") is not False
        or evidence.get("testharness_evidence",{}).get("blocked_file_fonts")!=0
        or not isinstance(evidence.get("reporter"),dict)
        or not all(hexhash(evidence["reporter"].get(k)) for k in ("original","callback"))
        or not isinstance(record,dict) or not isinstance(record.get("token"),str)
        or parent_status(record,record["token"])!="pass" or not completed_source(row,evidence)
        or evidence.get("pass_evidence")!="full"):
        raise ValueError("embedded Test262 pass without original native execution and complete parent callback")


class Driver:
    def __init__(self,host,engine):
        self.http=host
        self.engine=Path(engine).resolve()
        self.http.official_window_server=OfficialTest262Server(host.root)

    def case(self,row,timeout):
        self.http.test262_row=row
        try:
            meta=self.http.official_window_server.source_metadata(row["source"])
        except (OSError,ValueError) as e:
            return dict(outcome="infrastructure",evidence={"reason":str(e)})
        self.http.source_meta=meta
        if meta["module"] or (meta["negative"] is not None and not supported_parse_negative(meta)):
            return dict(outcome="not_run",evidence={"reason":"module or unsupported typed negative phase evidence",
                                                   "source_metadata":meta})
        self.http.test262_wrappers=[]
        self.http.test262_error=None
        token="render-wpt-report-"+secrets.token_hex(16)
        self.http.report_token=token
        self.http.reporter_hashes=None
        mark=self.http.mark()
        target=self.http.origin+row["url"]
        limit=max(timeout,60) if row["browser_test262"]["long_timeout"] else min(timeout,20)
        with tempfile.TemporaryDirectory(prefix="wpt-embedded-test262-") as directory:
            d=Path(directory); dom=d/"document.html"; health=d/"health.json"
            command=[str(self.engine),"--url",target,"--health",str(health),"--dump-dom",str(dom),
                "--proxy",self.http.origin,"--width","800","--height","600","--dpr","1",
                "--wait-ms",str(int(limit*1000)),"--wpt-harness-report",token,"--fail-on-timeout"]
            env=dict(os.environ)
            for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy","NO_PROXY","no_proxy"):
                env.pop(key,None)
            try:
                proc=subprocess.run(command,env=env,capture_output=True,timeout=limit+15,check=False)
            except subprocess.TimeoutExpired:
                return dict(outcome="timeout",evidence={"reason":"native headless deadline"})
            events,finished=self.http.completed(mark)
            bad=[e for e in events if e["status"]!=200]
            info={}
            if health.is_file():
                try: info=json.loads(health.read_text())
                except (OSError,json.JSONDecodeError): pass
            evidence={k:info.get(k) for k in ("ready_state","timed_out","dom_elements","scripts_queued",
                        "scripts_executed","scripts_failed","scripts_threw","testharness_evidence")}
            evidence.update(exit_status=proc.returncode,finished_requests=finished,
                request_paths=[urlsplit(e["path"]).path for e in events],bad_requests=bad,
                reporter=self.http.reporter_hashes,source_metadata=meta,wrappers=self.http.test262_wrappers)
            if info.get("timed_out"): return dict(outcome="timeout",evidence=evidence)
            if proc.returncode<0:return dict(outcome="crash",evidence=evidence)
            if bad:return dict(outcome="infrastructure" if any(e["status"] in (404,500) for e in bad) else "unsupported",evidence=evidence)
            try:
                evidence["child_script_trace"]=script_trace(info.get("nested_script_audit"),self.http.origin)
                parser=harness.ResultNode(token);parser.feed(dom.read_text());record=parser.result()
                evidence["record"]=record
                if browser.normalized_url(info.get("final_url",""))!=browser.normalized_url(target):
                    raise ValueError("wrong final navigation")
                status=parent_status(record,token)
                if status=="pass":
                    evidence["pass_evidence"]="full"
                    validate_pass(row,evidence)
                return dict(outcome=status,evidence=evidence)
            except (OSError,TypeError,ValueError) as e:
                evidence["pass_evidence"]="incomplete"
                return dict(outcome="incomplete",evidence=dict(evidence,reason=str(e)))
