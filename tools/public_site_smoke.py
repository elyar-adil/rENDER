"""Bounded read-only public document-shell smoke; not full-site compatibility.

Network uses the real render-net HEAD+GET transport on fixed HTTPS roots.
No redirect following, login, script execution, media or subresource fetching.
Render a strictly projected static HTML shell offline with render-headless.
"""
import argparse
from html import escape
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
from urllib.parse import urlsplit

from package_desktop import png_rows

ROUTES = {
    "youtube": "https://www.youtube.com/",
    "x": "https://x.com/",
    "bilibili": "https://www.bilibili.com/",
    "zhihu": "https://www.zhihu.com/",
    "chatgpt": "https://chatgpt.com/",
}
ALLOWED = {"header","nav","main","footer","section","aside","article","div","p",
           "h1","h2","h3","h4","h5","h6","ul","ol","li","dl","dt","dd","span",
           "a","button","label","strong","em","small","b","i","br","hr","input",
           "table","thead","tbody","tr","th","td"}
VOID = {"br","hr","input","img","link","meta","base","source","track","area",
        "col","embed","param","wbr"}
DROP_SUBTREES = {"script","style","noscript","template","svg","math","canvas",
                 "video","audio","picture","iframe","object","embed","applet"}
MAX_TEXT = 1800
MAX_NODES = 1200
DENIAL = re.compile(r"verify (?:that )?you are (?:a )?human|access denied|"
                    r"attention required|security check|just a moment|"
                    r"sign in to continue|log in to continue|login required|"
                    r"please (?:sign|log) in to (?:continue|access)|"
                    r"访问受限|访问被拒绝|请完成安全验证|请进行人机验证|请登录后继续|"
                    r"请先登录后[再访问继续]|人机验证|验证码验证", re.I)


class Projection(HTMLParser):
    """Strict allowlist: no source attributes, styles, URL-bearing tags or JS."""
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.output = []
        self.skip = []
        self.stack = []
        self.head = False
        self.title_mode = False
        self.title = ""
        self.visible = []
        self.nodes = 0
        self.text_count = 0
        self.login_form = False

    def handle_starttag(self, tag, attrs):
        tag = tag.lower()
        if self.skip:
            if tag not in VOID:
                self.skip.append(tag)
            return
        if tag in DROP_SUBTREES:
            if tag not in VOID:
                self.skip.append(tag)
            return
        attrs = dict(attrs)
        if tag not in VOID and ("hidden" in attrs or attrs.get("aria-hidden") == "true"):
            self.skip.append(tag)
            return
        if tag=="input" and (attrs.get("type") or "").lower()=="password":
            self.login_form=True
        if tag=="form" and re.search(r"(?:^|/)(?:login|signin|sign-in)(?:/|$|[?#])", attrs.get("action") or "", re.I):
            self.login_form=True
        if tag == "head":
            self.head = True
        if tag == "title":
            self.title_mode = True
        if self.head or self.title_mode or tag not in ALLOWED or self.nodes >= MAX_NODES:
            return
        self.nodes += 1
        # Links are noninteractive spans, and buttons cannot submit. Never
        # copy source URLs, CSS, event handlers, srcdoc, forms or data URIs.
        mapped = "span" if tag == "a" else tag
        if mapped == "input":
            self.output.append('<input disabled type="text">')
        elif mapped in VOID:
            self.output.append(f"<{mapped}>")
        elif mapped == "button":
            self.output.append('<button disabled type="button">')
            self.stack.append((tag,mapped))
        else:
            self.output.append(f"<{mapped}>")
            self.stack.append((tag,mapped))

    def handle_startendtag(self, tag, attrs):
        if tag.lower() in DROP_SUBTREES:
            return
        self.handle_starttag(tag, attrs)
        if tag.lower() not in VOID:
            self.handle_endtag(tag)

    def handle_endtag(self, tag):
        tag = tag.lower()
        if self.skip:
            if tag in self.skip:
                while self.skip.pop() != tag:
                    pass
            return
        if tag == "head":
            self.head = False
        if tag == "title":
            self.title_mode = False
        if any(x[0] == tag for x in self.stack):
            while self.stack:
                original, mapped = self.stack.pop()
                self.output.append(f"</{mapped}>")
                if original == tag:
                    break

    def handle_data(self, data):
        if self.skip:
            return
        text = " ".join(data.split())
        if not text:
            return
        if self.title_mode:
            self.title = (self.title + " " + text)[:240].strip()
            return
        if self.head:
            return
        # Bounded diagnostics and output; never retain embedded large posts.
        if self.text_count >= MAX_TEXT or self.nodes >= MAX_NODES:
            return
        text = text[:min(180, MAX_TEXT - self.text_count)]
        self.visible.append(text)
        self.text_count += len(text)
        self.output.append(escape(text) + " ")

    def shell(self):
        self.close()
        for _, mapped in reversed(self.stack):
            self.output.append(f"</{mapped}>")
        return ("<!doctype html><html><head><meta charset=\"utf-8\"><title>" + escape(self.title)
                + "</title></head><body>" + "".join(self.output) + "</body></html>")

    def denial(self):
        title=self.title.strip().casefold()
        login_title=bool(re.match(r"^(?:log in|login|sign in|登录|登陆)(?:\b|[：: -])",title))
        return self.login_form or login_title or bool(DENIAL.search(self.title + " " + " ".join(self.visible)))


def child_environment(home):
    # Retain ordinary runner network policy, but never send tokens or proxy
    # credentials to browser/network subprocesses. Fail closed rather than
    # dropping a credentialed proxy or overriding a restricted proxy.
    allow = {"PATH","LANG","LC_ALL","SSL_CERT_FILE","SSL_CERT_DIR","HTTP_PROXY","HTTPS_PROXY",
             "ALL_PROXY","NO_PROXY","http_proxy","https_proxy","all_proxy","no_proxy","RENDER_NET_LOG"}
    env = {k:v for k,v in os.environ.items() if k in allow}
    for name in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy"):
        if name in env:
            value=env[name]
            parsed=urlsplit(value if "://" in value else "//"+value)
            if parsed.username or parsed.password:
                raise ValueError("credentialed runner proxy present; no public requests attempted")
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home/"config"), XDG_CACHE_HOME=str(home/"cache"),
               XDG_DATA_HOME=str(home/"data"), RENDER_PROFILE_DIR=str(home/"profile"), RENDER_NET_LOG="1")
    return env


def records(text):
    result={}
    for line in text.splitlines():
        key, sep, value = line.partition("\t")
        if sep and re.fullmatch(r"[a-z_]+",key):
            result[key]=value[:500]
    return result


def decode_document(data, charset):
    if charset:
        try:
            return data.decode(charset,errors="replace")
        except LookupError:
            pass
    return data.decode("utf-8-sig",errors="replace")


def attempt(route, probe, browser, output, fixture=None):
    result={"route": route,"url": fixture or ROUTES[route],
            "mode":"read-only network document + sanitized static offscreen shell; no JS/media/styles"}
    with tempfile.TemporaryDirectory(prefix="render-public-shell-") as directory:
        work=Path(directory)
        env=child_environment(work)
        raw=work/"document.html"
        command=[str(probe),route,str(raw)] if fixture is None else [str(probe),"--fixture",fixture,str(raw)]
        try:
            response=subprocess.run(command, env=env, cwd=work, capture_output=True,text=True,timeout=35)
        except subprocess.TimeoutExpired:
            result["outcome"]="network_timeout"
            return result
        metadata=records(response.stdout)
        result["network"]=metadata
        result["network_exit"]=response.returncode
        result["outcome"]=metadata.get("outcome","probe_error")
        # Network logs contain only fixed request URL, status and phases.
        (output/(route+"-network.log")).write_text(response.stderr[-12000:])
        if response.returncode or result["outcome"]!="html_document_received":
            return result
        if not raw.is_file() or raw.stat().st_size>4*1024*1024:
            result["outcome"]="invalid_document"
            return result
        p=Projection()
        p.feed(decode_document(raw.read_bytes(),metadata.get("get_charset")))
        raw.unlink()
        if p.denial():
            result["outcome"]="access_wall_stop"
            return result
        result["shell_nodes"]=p.nodes
        result["shell_text_chars"]=p.text_count
        if p.nodes==0 or p.text_count==0:
            result["outcome"]="client_rendered_or_empty_shell"
            return result
        # Raw original markup and source bytes never leave the temporary dir.
        shell=work/"static-shell.html"
        shell.write_text(p.shell(),encoding="utf-8")
        screenshot=output/(route+"-static-shell.png")
        try:
            render=subprocess.run([str(browser),"--url",str(shell),"--out",str(screenshot),
                                   "--width","1180","--height","780","--wait-ms","4000","--print-health"],
                                  env=env,cwd=work,capture_output=True,text=True,timeout=20)
        except subprocess.TimeoutExpired:
            screenshot.unlink(missing_ok=True)
            result["outcome"]="static_shell_render_timeout"
            return result
        (output/(route+"-render.log")).write_text(render.stderr[-12000:])
        try:
            health=json.loads(render.stdout.strip().splitlines()[-1])
        except (IndexError,json.JSONDecodeError):
            health={}
        # A sanitized shell must not dispatch resources, execute scripts or
        # navigate. Keep only numeric counters (not DOM element id/class text).
        result["render"]= {k:v for k,v in health.items() if k!="geometry" and k not in {"url","final_url"}}
        result["render_exit"]=render.returncode
        visible_pixels=0
        if screenshot.is_file():
            try:
                width,height,channels,rows=png_rows(screenshot)
                if (width,height)==(1180,780):
                    for y,row in enumerate(rows):
                        if y==0: background=tuple(row[:3])
                        visible_pixels += sum(max(abs(row[x+c]-background[c]) for c in range(3))>25
                                              for x in range(0,len(row),channels))
            except (AssertionError,RuntimeError,ValueError,OSError):
                visible_pixels=0
        result["render"]["nonbackground_pixels"]=visible_pixels
        safe=all(health.get(key)==0 for key in (
            "scripts_queued","scripts_executed","images_loaded","images_failed","fonts_loaded",
            "page_fetches","navigations","stylesheets_loaded"))
        if render.returncode or not safe or health.get("ready_state")!="complete" or health.get("timed_out") or not screenshot.is_file() or not health.get("display_items") or visible_pixels<40:
            screenshot.unlink(missing_ok=True)
            result["outcome"]="static_shell_render_failure"
            return result
        result["outcome"]="static_shell_rendered"
        result["screenshot"]=screenshot.name
        return result


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--probe",type=Path,required=True)
    parser.add_argument("--browser",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    args=parser.parse_args()
    args.output.mkdir(parents=True,exist_ok=False)
    results=[]
    for route in ROUTES:
        try:
            result=attempt(route,args.probe.resolve(),args.browser.resolve(),args.output.resolve())
        except (OSError,ValueError,subprocess.SubprocessError) as error:
            result={"route":route,"outcome":"harness_error","error":str(error)[:300]}
        results.append(result)
        print(route,result["outcome"],flush=True)
    report={"scope":"Static public document-shell probe only. No remote JS, CSS, images, media, sign-in, CAPTCHA bypass or playback. Success is not complete website support.",
            "source_sha":os.environ.get("GITHUB_SHA","local"),"results":results,
            "all_static_shells_rendered":all(r["outcome"]=="static_shell_rendered" for r in results)}
    (args.output/"report.json").write_text(json.dumps(report,indent=2)+"\n")
    print(json.dumps(report,indent=2))
    # Diagnostic job success means a report was collected, not every website
    # worked. Access denials/timeouts remain distinct, visible report outcomes.


if __name__=="__main__":
    main()
