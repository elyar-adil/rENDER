"""Actual offscreen browser reftests on an isolated static HTTP WPT origin.

The test and every reference are served from the verified checkout, with
their original bytes and standard MIME types. The same listener is used as
an explicit HTTP proxy: it serves only its own origin and never forwards
requests. Static WPT response header files are honored; dynamic server
handlers/substitutions, secure contexts and testdriver interaction are not simulated. Such dependencies
are explicit unsupported outcomes, not successes with missing resources.

Manifest fuzzy rules and direct match/mismatch semantics follow the WPT
documentation (writing-tests/reftests.html). This is a separately named
offscreen comparison profile, not a claim to implement the full wptrunner.
"""
from collections import OrderedDict
import contextlib
import hashlib
import http.server
import json
import mimetypes
import os
import re
from pathlib import Path, PurePosixPath
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit, unquote, quote

VIEWPORT = (800, 600)
DYNAMIC_MARKERS = (".https.", ".h2.", ".sub.", ".webtransport.", ".wpt.")
HTML_EXTENSIONS = {".html", ".htm"}
MIMES = {".html":"text/html", ".htm":"text/html", ".css":"text/css",
         ".js":"application/javascript", ".mjs":"application/javascript",
         ".json":"application/json", ".svg":"image/svg+xml", ".woff":"font/woff",
         ".woff2":"font/woff2", ".ttf":"font/ttf", ".otf":"font/otf",
         ".xml":"application/xml", ".xht":"application/xhtml+xml",
         ".xhtml":"application/xhtml+xml"}


def safe_path(url):
    """A canonical source path within the checkout, not an arbitrary URL."""
    if not isinstance(url, str):
        return None
    try:
        parsed = urlsplit(url)
        if parsed.scheme or parsed.netloc or not parsed.path:
            return None
        path = unquote(parsed.path, errors="strict").lstrip("/")
    except (ValueError, UnicodeError):
        return None
    if any(c in path for c in ("\\", "\x00", "\r", "\n", "\t")):
        return None
    if any(not component or component in (".", "..") or component.startswith(".")
           for component in path.split("/")):
        return None
    # Encoded path separators should not introduce an ambiguous path on a
    # different host. The checkout's normal URL uses literal separators.
    if "%2f" in parsed.path.lower() or "%5c" in parsed.path.lower():
        return None
    return path


def supported_document(url):
    path = safe_path(url)
    return (path is not None and PurePosixPath(path).suffix.lower() in HTML_EXTENSIONS
            and not any(m in path for m in DYNAMIC_MARKERS)
            and not has_dynamic_query(url))


def has_dynamic_query(url):
    # WPT's 'pipe' response transform needs the real WPT server.
    query = urlsplit(url).query
    return any(unquote(p.partition("=")[0]) == "pipe" for p in query.split("&") if p)


def normalized_url(url):
    # A path+query+fragment tuple preserves the actual test variant. Only
    # canonical percent-encoding of the path may differ across URL libraries.
    value = urlsplit(url)
    return (unquote(value.path), value.query, value.fragment)


def normalize_fuzzy(meta, source_url, refs):
    """Map each official comparison to both inclusive pixel tolerances."""
    rules = {}
    entries = meta.get("fuzzy", [])
    if not isinstance(entries, list):
        raise ValueError("unknown manifest fuzzy format")
    for item in entries:
        if not isinstance(item, list) or len(item) != 2:
            raise ValueError("malformed fuzzy entry")
        k, limits = item
        if k is not None:
            if isinstance(k, list) and len(k)==3 and k[2] in ("==","!="):
                k = (k[0], k[1], k[2])
            elif not isinstance(k, str):
                raise ValueError("unknown fuzzy comparison key")
        if k in rules or not isinstance(limits, list) or len(limits)!=2:
            raise ValueError("duplicate/malformed fuzzy limits")
        for upper, bounds in zip((255, VIEWPORT[0]*VIEWPORT[1]), limits):
            if (not isinstance(bounds, list) or len(bounds)!=2
                or any(type(i) is not int for i in bounds)
                or not 0 <= bounds[0] <= bounds[1] <= upper):
                raise ValueError("unknown fuzzy bound")
        rules[k] = limits
    return [
        dict(url=reference, relation=relation,
             fuzzy=rules.get((source_url,reference,relation),
                             rules.get(reference,rules.get(None, [[0,0],[0,0]]))))
        for reference, relation in refs
    ]


def metadata(kind, source, url, data):
    if kind != "reftest":
        return None, "not a browser reftest"
    if not supported_document(url) or safe_path(url)!=source:
        return None, "non-HTML, generated, substituted, or dynamic test URL"
    refs, meta = data[1], data[2]
    if not isinstance(meta, dict) or meta.get("testdriver"):
        return None, "testdriver interaction not connected"
    if any(k not in ("fuzzy","testdriver","timeout") for k in meta):
        return None, "unknown reftest metadata"
    if not refs or not isinstance(refs, list):
        return None, "missing references"
    for pair in refs:
        if (not isinstance(pair,list) or len(pair)!=2 or pair[1] not in ("==","!=")
                or not supported_document(pair[0])):
            return None, "reference requires unsupported document/server context"
    try:
        values=normalize_fuzzy(meta,url,refs)
    except (TypeError,ValueError,KeyError) as error:
        return None,str(error)
    return {"references":values,"long_timeout":meta.get("timeout")=="long"},None


def static_headers(path, root):
    """Pinned WPT FileHandler concatenates neighboring __dir__ and per-file
    header files, in that order. Dynamic .sub.headers require wptserve."""
    result=[]
    for base in (path.parent/"__dir__",path):
        if base.with_name(base.name+".sub.headers").exists():
            raise ValueError("dynamic WPT response headers not connected")
        headers=base.with_name(base.name+".headers")
        if not headers.exists():continue
        if not headers.resolve().is_relative_to(root):
            raise ValueError("header source escaped checkout")
        for line in headers.read_bytes().splitlines():
            if not line:continue
            name,sep,value=line.partition(b":")
            name=name.strip();value=value.strip()
            if (not sep or re.fullmatch(rb"[!#$%&'*+.^_`|~0-9A-Za-z-]+",name) is None
                or any(c<32 and c!=9 or c==127 for c in value)):
                raise ValueError("malformed WPT response header")
            if name.lower() in (b"content-length",b"transfer-encoding",b"connection",
                                b"upgrade",b"proxy-connection",b"trailer"):
                raise ValueError("custom hop/framing headers require wptserve")
            result.append((name.decode("ascii"),value.decode("latin1")))
    return result


class LocalServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    def __init__(self, root, handler=None):
        super().__init__(("127.0.0.1",0), handler or StaticHandler)
        self.root=Path(root).resolve()
        self.origin=f"http://127.0.0.1:{self.server_port}"
        self.events=[]
        self.event_lock=threading.Lock()
        self.active=0
    def mark(self):
        with self.event_lock:
            return len(self.events)
    def record(self, status, path, reason=None):
        with self.event_lock:
            self.events.append({"status":status,"path":path,"reason":reason})
    def completed(self, mark):
        end=time.monotonic()+2
        while time.monotonic()<end:
            with self.event_lock:
                if not self.active:
                    return list(self.events[mark:]),True
            time.sleep(.01)
        with self.event_lock:
            return list(self.events[mark:]),False


class StaticHandler(http.server.BaseHTTPRequestHandler):
    server_version = "render-wpt-static/1"
    def log_message(self, *args):
        pass
    def _deny(self, status, path, reason):
        self.server.record(status,path,reason)
        self.send_error(status,reason)
    def do_CONNECT(self):
        # ureq CONNECTs even for an explicit plaintext HTTP proxy. Permit
        # only the one loopback authority and parse the inner HTTP request
        # here, without opening or forwarding any socket. This cannot relay
        # external hosts or TLS. Chrome uses the ordinary absolute-URL route.
        target=f"127.0.0.1:{self.server.server_port}"
        if self.path!=target or getattr(self,"tunneled",False):
            return self._deny(403,self.path,"external/secure proxy tunnel denied")
        self.tunneled=True
        self.send_response_only(200,"Connection Established")
        self.end_headers()
        self.wfile.flush()
        self.close_connection=False
    def do_POST(self):
        self._deny(501,self.path,"dynamic POST not implemented")
    def do_OPTIONS(self):
        self._deny(501,self.path,"dynamic CORS preflight not implemented")
    def do_HEAD(self):
        self.serve(False)
    def do_GET(self):
        self.serve(True)
    def serve(self, body):
        with self.server.event_lock:
            self.server.active+=1
        try:
            self._serve(body)
        finally:
            with self.server.event_lock:
                self.server.active-=1
    def _serve(self, body):
        try:
            parsed=urlsplit(self.path)
            target=f"127.0.0.1:{self.server.server_port}"
            if parsed.scheme or parsed.netloc:
                if parsed.scheme!="http" or parsed.netloc!=target:
                    return self._deny(403,self.path,"outside verified loopback origin")
            elif self.headers.get("Host")!=target:
                return self._deny(403,self.path,"outside verified loopback origin")
            url=parsed.path+("?" + parsed.query if parsed.query else "")
            path=safe_path(url)
            if not path:
                return self._deny(400,url,"invalid static path")
            if any(m in path for m in DYNAMIC_MARKERS) or has_dynamic_query(url) or PurePosixPath(path).suffix in (".py",".asis",".headers"):
                return self._deny(501,url,"WPT server substitution or handler not implemented")
            file=(self.server.root/path).resolve()
            if not file.is_relative_to(self.server.root):
                return self._deny(403,url,"static path escaped the checkout")
            generated=self.generated_response(url,path)
            if generated is not None:
                status,headers,data=generated
                # Use the actual upstream end-to-end response headers,
                # including its Date/Server, without adding a duplicate pair.
                self.send_response_only(status)
                for name,value in headers:
                    self.send_header(name,value)
                self.send_header("Content-Length",str(len(data)))
                self.end_headers()
                if body:
                    self.wfile.write(data)
                self.server.record(status,url)
                return
            if not file.is_file():
                return self._deny(404,url,"missing file in pinned checkout")
            try:
                headers=static_headers(file,self.server.root)
            except ValueError as error:
                return self._deny(501,url,str(error))
            if self.headers.get("Range"):
                # For images and most fonts a range isn't needed. A real
                # range handler must be supplied before claiming media tests.
                return self._deny(501,url,"HTTP range response not connected")
            mime=MIMES.get(file.suffix.lower()) or mimetypes.guess_type(file.name)[0] or "application/octet-stream"
            data=self.content(file,path)
            self.send_response(200)
            if not any(k.lower()=="content-type" for k,_ in headers):
                self.send_header("Content-Type",mime)
            for name,value in headers:
                self.send_header(name,value)
            self.send_header("Content-Length",str(len(data)))
            self.end_headers()
            if body:
                self.wfile.write(data)
            self.server.record(200,url)
        except (OSError,ValueError) as error:
            # Failed writes and invalid URLs never look like genuine resources.
            self.server.record(500,self.path,type(error).__name__)

    def generated_response(self,url,path):
        # A testharness subclass can explicitly connect an upstream WPT
        # generated-document handler. Static reftests never fabricate one.
        return None
    def content(self,file,path):
        return file.read_bytes()


@contextlib.contextmanager
def server(root,handler=None):
    http=LocalServer(root,handler)
    thread=threading.Thread(target=http.serve_forever,daemon=True)
    thread.start()
    try:yield http
    finally:
        http.shutdown()
        http.server_close()
        thread.join()
        wrapper=getattr(http,"official_window_server",None)
        if wrapper is not None:
            wrapper.close()


def compare_pixels(a,b):
    from PIL import ImageChops
    if a.size!=b.size:
        raise ValueError("different screenshot dimensions")
    delta=ImageChops.difference(a.convert("RGB"),b.convert("RGB"))
    red,green,blue=delta.split()
    maximum=ImageChops.lighter(ImageChops.lighter(red,green),blue)
    hist=maximum.histogram()
    max_delta=max(i for i,n in enumerate(hist) if n)
    return max_delta, a.width*a.height-hist[0]


def equality(metrics, fuzzy):
    return (fuzzy[0][0]<=metrics[0]<=fuzzy[0][1] and
            fuzzy[1][0]<=metrics[1]<=fuzzy[1][1])


class Driver:
    audit_argument = "--wpt-reftest"
    evidence_key = "reftest_evidence"

    def __init__(self, server, engine, cache_limit=32):
        self.http=server
        self.engine=Path(engine).resolve()
        self.cache=OrderedDict()
        self.cache_limit=cache_limit
    def capture(self,path,timeout,reference=False):
        key=(path,timeout)
        if reference and key in self.cache:
            self.cache.move_to_end(key)
            return self.cache[key]
        value=self._capture(path,timeout)
        if reference and value[0]=="ok":
            self.cache[key]=value
            self.cache.move_to_end(key)
            while len(self.cache)>self.cache_limit:self.cache.popitem(last=False)
        return value
    def _capture(self,path,timeout):
        from PIL import Image
        if not supported_document(path):
            return "unsupported",None,{"reason":"not a plain HTML document"}
        # Manifest URLs must retain the query and fragment used to construct
        # the case. Do not silently redirect to a file with the same pathname.
        target=self.http.origin+"/"+path.lstrip("/")
        with tempfile.TemporaryDirectory(prefix="wpt-browser-") as d:
            d=Path(d)
            out=d/"page.png"; health=d/"health.json"
            marker=self.http.mark()
            command=[str(self.engine),"--url",target,"--out",str(out),"--health",str(health),
                     "--proxy",self.http.origin,"--width",str(VIEWPORT[0]),"--height",str(VIEWPORT[1]),
                     "--dpr","1","--wait-ms",str(int(timeout*1000)),self.audit_argument,"--fail-on-timeout"]
            env=dict(os.environ)
            for k in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy",
                      "NO_PROXY","no_proxy"):
                env.pop(k,None)
            try:
                proc=subprocess.run(command,env=env,capture_output=True,timeout=timeout+15,check=False)
            except subprocess.TimeoutExpired:
                return "timeout",None,{"reason":"headless process deadline"}
            events,finished=self.http.completed(marker)
            bad_requests=[e for e in events if e["status"]!=200]
            good_requests=[e for e in events if e["status"]==200]
            info={}
            if health.is_file():
                try:info=json.loads(health.read_text())
                except (json.JSONDecodeError,OSError):pass
            evidence={k:info.get(k) for k in ("ready_state","timed_out","dom_elements","boxes",
                       "display_items","scripts_queued","scripts_executed","scripts_failed","scripts_threw",
                       "css_errors","css_warnings","images_loaded","images_failed","fonts_loaded",
                       "font_failures",self.evidence_key)}
            evidence.update(requests=len(events),bad_requests=bad_requests[:10],exit_status=proc.returncode)
            if self.evidence_key == "crashtest_evidence":
                evidence.update(final_url=info.get("final_url"),
                    load_and_paint_checkpoint=info.get("crashtest_load_and_paint_checkpoint"),
                    completed_script_tasks=info.get("crashtest_completed_script_tasks"),
                    original_document_request=any(
                        normalized_url(e["path"])[:2] == normalized_url(target)[:2]
                        for e in good_requests if isinstance(e.get("path"),str)))
            if info.get("timed_out"):
                return "timeout",None,evidence
            if proc.returncode<0:
                return "crash",None,evidence
            if bad_requests:
                status="infrastructure" if any(e["status"] in (404,500) for e in bad_requests) else "unsupported"
                return status,None,evidence
            if proc.returncode or not health.is_file() or not out.is_file() or not finished:
                return "incomplete",None,evidence
            # Explicit screenshot checkpoint and verified document URL.
            if (not isinstance(info.get("final_url"),str)
                or normalized_url(info["final_url"])!=normalized_url(target)
                or info.get("ready_state")!="complete" or not info.get("dom_elements")
                or not good_requests or not info.get(self.evidence_key)
                or info[self.evidence_key].get("waiting")):
                return "incomplete",None,evidence
            # An unavailable primitive, script, or render resource in either
            # document is not a conformance pass even if screenshots match.
            if any(info.get(k,1) for k in ("css_errors","scripts_failed","scripts_threw",
                                            "images_failed","font_failures")) or any(
                info[self.evidence_key].get(k,1) for k in ("diagnostics","document_errors","blocked_file_fonts")):
                return "unsupported",None,evidence
            try:
                with Image.open(out) as png:
                    png.load()
                    if png.size!=VIEWPORT:
                        return "incomplete",None,evidence
                    # WPT screenshots are RGB. Require one actual full,
                    # opaque viewport rather than hiding transparent output.
                    if png.mode=="RGBA" and png.getchannel("A").getextrema()!=(255,255):
                        return "incomplete",None,dict(evidence,reason="nonopaque viewport")
                    image=png.convert("RGB")
                    evidence["pixel_sha256"]=hashlib.sha256(image.tobytes()).hexdigest()
            except OSError:
                return "incomplete",None,evidence
            return "ok",image,evidence
    def case(self,row,timeout):
        meta=row["browser"]
        limit=max(timeout,60) if meta["long_timeout"] else min(timeout,15)
        status,test,health=self.capture(row["url"],limit)
        if status!="ok":
            return dict(outcome=status,evidence={"test":health})
        comparisons=[]
        for ref in meta["references"]:
            status,picture,proof=self.capture(ref["url"],limit,reference=True)
            if status!="ok":
                return dict(outcome=status,evidence={"test":health,"reference":ref["url"],"reference_health":proof})
            metrics=compare_pixels(test,picture)
            equal=equality(metrics,ref["fuzzy"])
            comparisons.append(dict(ref,actual=list(metrics),equal=equal,health=proof))
        matches=[cmp["equal"] for cmp in comparisons if cmp["relation"]=="=="]
        mismatches=[not cmp["equal"] for cmp in comparisons if cmp["relation"]=="!="]
        passed=(any(matches) if matches else True) and all(mismatches)
        return dict(outcome="pass" if passed else "fail",
                    evidence={"test":health,"comparisons":comparisons,"viewport":list(VIEWPORT),
                              "pass_evidence":"full" if passed else "not_equal"})

def validate_pass(original,evidence):
    """The aggregate refuses a claimed browser pass without full checked
    comparison/health evidence for every exact manifest reference."""
    def valid_page(page):
        ev=page.get("reftest_evidence",{})
        return (isinstance(page.get("pixel_sha256"),str) and len(page["pixel_sha256"])==64
                and page.get("ready_state")=="complete" and page.get("timed_out") is False
                and page.get("dom_elements",0)>0 and page.get("requests",0)>0
                and page.get("bad_requests")==[] and page.get("exit_status")==0
                and all(page.get(k)==0 for k in ("css_errors","scripts_failed","scripts_threw",
                                               "images_failed","font_failures"))
                and ev.get("waiting") is False
                and all(ev.get(k)==0 for k in ("diagnostics","document_errors","blocked_file_fonts")))
    if (evidence.get("pass_evidence")!="full" or evidence.get("viewport")!=list(VIEWPORT)
        or not valid_page(evidence.get("test",{}))):
        raise ValueError("browser pass without full test checkpoint")
    expected=original["browser"]["references"]
    actual=evidence.get("comparisons",[])
    if len(expected)!=len(actual) or not actual:
        raise ValueError("browser pass without all manifest references")
    matches=[];mismatches=[]
    for ref,cmp in zip(expected,actual):
        if any(cmp.get(k)!=v for k,v in ref.items()) or not valid_page(cmp.get("health",{})):
            raise ValueError("browser pass with wrong reference or incomplete checkpoint")
        metrics=cmp.get("actual")
        if (not isinstance(metrics,list) or len(metrics)!=2 or
            any(type(x) is not int or x<0 for x in metrics) or
            metrics[0]>255 or metrics[1]>VIEWPORT[0]*VIEWPORT[1]):
            raise ValueError("invalid comparison metrics")
        equal=equality(metrics,ref["fuzzy"])
        if cmp.get("equal") is not equal:raise ValueError("mismatched comparison verdict")
        (matches if ref["relation"]=="==" else mismatches).append(equal if ref["relation"]=="==" else not equal)
    if (matches and not any(matches)) or not all(mismatches):
        raise ValueError("insufficient positive reference evidence")
