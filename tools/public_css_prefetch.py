"""Read-only fixed-route HTML/CSS capture. No browser or JS in this process.

Only status-checked HTML and explicitly selected stylesheet response bodies
are read. All redirects are manual, bounded, and cookie-free. This captures
original text for an *offline static* renderer comparison, not a full website.
"""
from collections import Counter
from html.parser import HTMLParser
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urljoin, urlsplit
from urllib.request import build_opener, getproxies, HTTPRedirectHandler, HTTPSHandler, Request
import argparse
import hashlib
import json
import os
import re
import ssl
import time

from public_site_smoke import ROUTES, DENIAL, Projection, child_environment, decode_document

DOC_LIMIT = 4 * 1024 * 1024
CSS_LIMIT = 1024 * 1024
CSS_TOTAL = 6 * 1024 * 1024
MAX_CSS = 12
MAX_REDIRECTS = 2
TIMEOUT = 12
BODY_SECONDS = 15
# Exact hosts, explicit prefixes, public .css only, no query/fragment or
# percent-encoded paths. Cross-domain CSS is blocked unless listed here.
# oaistatic.com is documented by OpenAI's official network allowlist.
# twimg.com is identified as an X domain by official help.x.com.
DOC_HOSTS = {
    "youtube": {"www.youtube.com", "youtube.com"},
    "x": {"x.com", "www.x.com"},
    "bilibili": {"www.bilibili.com", "bilibili.com"},
    "zhihu": {"www.zhihu.com", "zhihu.com"},
    "chatgpt": {"chatgpt.com", "www.chatgpt.com"},
}
STYLE_PREFIXES = {
    "youtube": {"www.youtube.com": ("/s/desktop/", "/yts/cssbin/")},
    "x": {"x.com": ("/assets/", "/static/"), "abs.twimg.com": ("/responsive-web/client-web/",)},
    "bilibili": {"www.bilibili.com": ("/static/", "/assets/")},
    "zhihu": {"www.zhihu.com": ("/static/", "/assets/"), "static.zhihu.com": ("/heifetz/",)},
    "chatgpt": {"chatgpt.com": ("/cdn/assets/", "/assets/"), "cdn.oaistatic.com": ("/assets/",)},
}
DENIAL_HEADERS = {"www-authenticate", "proxy-authenticate", "cf-mitigated", "x-captcha-required",
                  "x-anti-bot", "x-bot-challenge", "x-sucuri-block"}
BLOCK_STATUS = {401, 403, 407, 429, 451}
REDIRECT_STATUS = {301, 302, 303, 307, 308}
SAFE_CSS_PATH = re.compile(r"/(?:[A-Za-z0-9_.@+-]+/)*[A-Za-z0-9_.@+-]+\.css", re.ASCII)
CHARSET = re.compile(r"[a-z0-9_-]{1,35}", re.I | re.ASCII)


class Stop(Exception):
    def __init__(self, reason, status=None):
        super().__init__(reason)
        self.status = status


class NeverRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def validate_proxies(proxies):
    # urllib does not honor every proxy scheme or an ALL_PROXY-only
    # configuration. Never silently fall through to a direct connection.
    if ("all" in proxies or "http" in proxies) and "https" not in proxies:
        raise Stop("runner_proxy_policy_unsupported")
    if "https" in proxies:
        parsed = urlsplit(proxies["https"])
        if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username or parsed.password:
            raise Stop("runner_proxy_policy_unsupported")


def normal_opener():
    # Preserve ordinary runner proxies; reject credentials instead of bypassing.
    child_environment(Path("/tmp"))
    validate_proxies(getproxies())
    return build_opener(NeverRedirect(), HTTPSHandler(context=ssl.create_default_context()))


def url_parts(url):
    try:
        p = urlsplit(url)
        if (p.scheme != "https" or p.port not in (None, 443) or p.username or p.password
                or p.query or p.fragment or not p.hostname or p.netloc != p.hostname):
            return None
        return p
    except ValueError:
        return None


def document_allowed(route, url):
    p = url_parts(url)
    return bool(p and p.hostname in DOC_HOSTS[route] and p.path in ("/", "/index.html"))


def style_allowed(route, url):
    p = url_parts(url)
    if not p or not SAFE_CSS_PATH.fullmatch(p.path) or any(x in (".", "..") for x in p.path.split("/")):
        return False
    return any(p.path.startswith(prefix) for prefix in STYLE_PREFIXES[route].get(p.hostname, ()))


def metadata(response, method, expected, limit):
    headers = response.headers
    status = response.code
    if len(headers.as_bytes()) > 64 * 1024:
        raise Stop("headers_over_bound", status)
    if status in BLOCK_STATUS or DENIAL_HEADERS.intersection(k.lower() for k in headers):
        raise Stop("access_denial", status)
    if status in REDIRECT_STATUS:
        return {"status": status, "location": headers.get("Location"), "outcome": "redirect"}
    if status == 405 and method == "HEAD":
        return {"status": status, "outcome": "head_not_supported"}
    if status != 200:
        raise Stop(f"http_{status}", status)
    if len(headers.get_all("Content-Type", [])) != 1:
        raise Stop("content_type_missing_or_ambiguous")
    content_type = headers.get_content_type()
    if content_type != expected:
        raise Stop("response_mime_denied")
    if headers.get_all("Content-Disposition") or headers.get_all("Content-Range"):
        raise Stop("attachment_or_range_denied")
    encodings = headers.get_all("Content-Encoding", [])
    if len(encodings) > 1 or (encodings and encodings[0].strip().lower() not in ("identity", "")):
        raise Stop("unexpected_content_encoding")
    lengths = headers.get_all("Content-Length", [])
    if len(lengths) > 1 or (lengths and (not re.fullmatch(r"[0-9]+", lengths[0]) or int(lengths[0]) > limit)):
        raise Stop("content_length_denied")
    charset = (headers.get_content_charset() or "").lower()
    if charset and not CHARSET.fullmatch(charset):
        raise Stop("invalid_charset")
    # Preserve relevant original response policy in the offline mock, never
    # introduce permissive CORS. These bounded values stay in the temp bundle.
    replay_headers = {}
    for name in ("Content-Security-Policy", "Access-Control-Allow-Origin", "Cross-Origin-Resource-Policy"):
        values = headers.get_all(name, [])
        if name == "Content-Security-Policy":
            value = ", ".join(values)
        elif len(values) > 1:
            raise Stop("ambiguous_replay_policy", status)
        else:
            value = values[0] if values else ""
        if value:
            if len(value) > 32_768 or not all(32 <= ord(c) < 127 for c in value):
                raise Stop("invalid_replay_policy", status)
            replay_headers[name.lower()] = value
    return {"status": status, "outcome": "text", "type": content_type,
            "charset": charset, "replay_headers": replay_headers}


def request_text(opener, url, method, expected, limit):
    req = Request(url, method=method, headers={
        "Accept": expected, "Accept-Encoding": "identity",
        "User-Agent": "rENDER-public-static-CSS-diagnostic/1.0",
    })
    try:
        response = opener.open(req, timeout=TIMEOUT)
    except HTTPError as error:
        response = error
    except (URLError, TimeoutError, OSError) as error:
        raise Stop("network_" + type(error).__name__) from None
    with response:
        if response.geturl() != url:
            raise Stop("unexpected_automatic_redirect", response.code)
        try:
            meta = metadata(response, method, expected, limit)
        except Stop as error:
            error.status = response.code
            raise
        if method == "HEAD" or meta["outcome"] != "text":
            return meta, b""
        started = time.monotonic()
        body = bytearray()
        while len(body) <= limit:
            if time.monotonic() - started > BODY_SECONDS:
                raise Stop("body_deadline")
            try:
                chunk = response.read1(min(65536, limit + 1 - len(body)))
            except (OSError, TimeoutError) as error:
                raise Stop("body_" + type(error).__name__, response.code) from None
            if not chunk:
                break
            body.extend(chunk)
        if len(body) > limit:
            raise Stop("body_over_bound")
        return meta, bytes(body)


def resolve_document(route, opener, trace, initial=None):
    url = initial or ROUTES[route]
    visited = set()

    def observe(method, url):
        try:
            meta, body = request_text(opener, url, method, "text/html", DOC_LIMIT)
        except Stop as error:
            trace.append({"method":method,"url":url,"status":error.status,"outcome":str(error)})
            raise
        trace.append({"method":method,"url":url,"status":meta["status"],"outcome":meta["outcome"]})
        return meta, body

    for _ in range(MAX_REDIRECTS + 1):
        if url in visited or not document_allowed(route, url):
            raise Stop("unsafe_or_looping_document_redirect")
        visited.add(url)
        head, _ = observe("HEAD", url)
        if head["outcome"] == "redirect":
            url = urljoin(url, head.get("location") or "")
            continue
        # Explicit unsupported HEAD is not an access denial; ordinary GET
        # is still subject to strict headers and status before a body read.
        get, body = observe("GET", url)
        if get["outcome"] == "redirect":
            url = urljoin(url, get.get("location") or "")
            continue
        return url, get, body
    raise Stop("redirect_limit")


class Discovery(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.base = None
        self.styles = []
        self.counts = Counter()
        self.refresh = False
        self.raw_tag = None
        self.denial_text = False

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        self.counts[tag] += 1
        if tag in ("script", "style"):
            self.raw_tag = tag
        if tag == "base" and self.base is None and a.get("href"):
            self.base = a["href"]
        if tag == "meta" and a.get("http-equiv", "").lower().strip() == "refresh":
            self.refresh = True
        if tag == "link" and "stylesheet" in (a.get("rel") or "").lower().split() and a.get("href"):
            self.styles.append(a["href"])

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        self.handle_endtag(tag)

    def handle_endtag(self, tag):
        if tag == self.raw_tag:
            self.raw_tag = None

    def handle_data(self, data):
        if self.raw_tag is None and DENIAL.search(data):
            self.denial_text = True


def screen_document(text):
    projection = Projection()
    projection.feed(text)
    projection.close()
    if projection.denial():
        raise Stop("access_wall_stop")
    discovery = Discovery()
    discovery.feed(text)
    discovery.close()
    if discovery.denial_text:
        raise Stop("access_wall_stop")
    if discovery.refresh:
        raise Stop("meta_refresh_stop")
    return discovery


def collect(route, directory, report, opener):
    trace = []
    deadline = time.monotonic() + 90
    report.update(route=route, trace=trace, selected_styles=[], excluded_styles=0)
    try:
        url, meta, body = resolve_document(route, opener, trace)
        text = decode_document(body, meta["charset"])
        discovery = screen_document(text)
        report.update(document_bytes=len(body), document_sha256=hashlib.sha256(body).hexdigest(),
                      final_url=url, source_tags={k:discovery.counts[k] for k in
                      ("script","style","img","video","audio","source","iframe","object","embed","link")})
        base = urljoin(url, discovery.base or url)
        captured = []
        seen = set()
        total = 0
        attempted = 0
        for href in discovery.styles:
            asset = urljoin(base, href)
            if asset in seen:
                continue
            seen.add(asset)
            if not style_allowed(route, asset) or attempted >= MAX_CSS or total >= CSS_TOTAL or time.monotonic() >= deadline:
                report["excluded_styles"] += 1
                continue
            attempted += 1
            try:
                info, css = request_text(opener, asset, "GET", "text/css", min(CSS_LIMIT, CSS_TOTAL - total))
                if info["outcome"] != "text":
                    # Only top-level document root redirects are allowed;
                    # redirected styles are not a new allowlist entry.
                    report["selected_styles"].append({"url":asset,"outcome":"stylesheet_redirect_stop"})
                    continue
                total += len(css)
                captured.append((asset, info["charset"], css, info["replay_headers"]))
                report["selected_styles"].append({"url":asset,"outcome":"captured_css","status":info["status"],"bytes":len(css),
                                                   "sha256":hashlib.sha256(css).hexdigest()})
            except Stop as error:
                report["selected_styles"].append({"url":asset,"outcome":str(error),"status":error.status})
                if str(error) == "access_denial":
                    raise Stop("stylesheet_access_denial_stop") from None
        directory.mkdir(mode=0o700)
        (directory/"document.html").write_bytes(body)
        manifest = [f"{url}\t{meta['charset']}"]
        policy = {"document":meta["replay_headers"],"stylesheets":{}}
        for i,(asset,charset,css,headers) in enumerate(captured):
            name = f"style-{i:02}.css"
            (directory/name).write_bytes(css)
            manifest.append(f"{asset}\t{charset}\t{name}")
            policy["stylesheets"][asset] = headers
        (directory/"manifest.tsv").write_text("\n".join(manifest)+"\n")
        (directory/"policy.json").write_text(json.dumps(policy))
        report["outcome"] = "offline_bundle_ready"
    except Stop as error:
        report["outcome"] = str(error)
        report["status"] = error.status


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bundle-dir", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    # No arbitrary URL, cookies, authentication, media or redirect bypass.
    env = child_environment(Path("/tmp"))
    for key in tuple(os.environ):
        if key not in env:
            del os.environ[key]
    os.environ.update(env)
    opener = normal_opener()
    args.bundle_dir.mkdir(mode=0o700)
    results = []
    for route in ROUTES:
        report = {}
        collect(route, args.bundle_dir/route, report, opener)
        results.append(report)
        args.report.write_text(json.dumps({"scope":"Prefetched public HTML and selected direct CSS only; no JS/media.",
                                          "results":results}, indent=2)+"\n")


if __name__ == "__main__":
    main()
