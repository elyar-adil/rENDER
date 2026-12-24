"""Compare bounded original HTML/CSS in two offline engines.

The Rust example has no network/JS/media runtime. Chromium is launched with
its sandbox enabled within the network-none disposable runner container; its
original-site JavaScript is disabled and only the exact captured document
and direct stylesheets are fulfilled. No raw public HTML/CSS is uploaded.
"""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import subprocess

from PIL import Image, ImageChops, ImageStat
from playwright.sync_api import sync_playwright

ROUTE_NAMES = ("fixture", "youtube", "x", "bilibili", "zhihu", "chatgpt")
CSP = ("default-src 'none'; script-src 'none'; worker-src 'none'; connect-src 'none'; "
       "img-src 'none'; media-src 'none'; font-src 'none'; object-src 'none'; "
       "frame-src 'none'; child-src 'none'; frame-ancestors 'none'; form-action 'none'; "
       "style-src 'unsafe-inline' https:; base-uri https:")
VIEWPORTS = [(1180, 780), (430, 932)]
GEOMETRY_JS = """() => {
  const geometry = {};
  let textRects = 0;
  const textBoxes = {};
  const tagHash = (name) => {
    let n = 2166136261;
    for (const b of new TextEncoder().encode(name)) n = Math.imul(n ^ b, 16777619);
    return n >>> 0;
  };
  const visit = (element, path) => {
    const r = element.getBoundingClientRect();
    const rects = element.getClientRects();
    if (rects.length) geometry[path] = [r.left + scrollX, r.top + scrollY, r.width, r.height, rects.length, tagHash(element.localName)];
    for (const node of element.childNodes) {
      if (node.nodeType === Node.TEXT_NODE && node.textContent.trim()) {
        const range = document.createRange(); range.selectNodeContents(node);
        const count = range.getClientRects().length;
        textRects += count;
        textBoxes[path] = (textBoxes[path] || 0) + count;
      }
    }
    [...element.children].forEach((child,i) => visit(child, path+'/'+i));
  };
  if (document.documentElement) visit(document.documentElement, '/0');
  const root = document.scrollingElement;
  return {geometry, text_boxes:textBoxes, elements:document.querySelectorAll('*').length,
          text_rects:textRects, scroll_actual:scrollY,
          scroll_max:[Math.max(0,root.scrollWidth-innerWidth),Math.max(0,root.scrollHeight-innerHeight)],
          script_marker:document.documentElement.hasAttribute('data-script-ran')};
}"""


def require_isolation():
    if os.getuid() == 0:
        raise RuntimeError("replay must be non-root with Chromium sandbox")
    interfaces = Path("/proc/net/dev").read_text().splitlines()[2:]
    names = [line.split(":")[0].strip() for line in interfaces if ":" in line]
    routes = Path("/proc/net/route").read_text().splitlines()[1:]
    if sorted(names) != ["lo"] or routes:
        raise RuntimeError("replay requires a Docker network-none namespace")
    if any(key.startswith(("GITHUB_TOKEN", "GH_TOKEN", "ACTIONS_ID_TOKEN", "SSH_AUTH_SOCK"))
           for key in os.environ):
        raise RuntimeError("credentials must not enter the offline container")


def load_bundle(bundle):
    lines = (bundle/"manifest.tsv").read_text().splitlines()
    document_url, charset = lines[0].split("\t")
    document = ((bundle/"document.html").read_bytes(), "text/html" + (f"; charset={charset}" if charset else ""))
    styles = {}
    for i,line in enumerate(lines[1:]):
        url, charset, name = line.split("\t")
        if name != f"style-{i:02}.css" or url in styles or i >= 12:
            raise ValueError("unsafe capture bundle")
        styles[url] = ((bundle/name).read_bytes(), "text/css" + (f"; charset={charset}" if charset else ""))
    policy_path = bundle/"policy.json"
    policy = json.loads(policy_path.read_text()) if policy_path.is_file() else {"document":{},"stylesheets":{}}
    return document_url, document, styles, policy


def chrome_reference(browser, bundle, output, width, height):
    url, document, styles, policy = load_bundle(bundle)
    context = browser.new_context(viewport={"width":width,"height":height}, device_scale_factor=1,
                                  java_script_enabled=False, service_workers="block",
                                  color_scheme="light", accept_downloads=False)
    accepted = Counter()
    blocked = Counter()
    page = context.new_page()

    def fulfill(route):
        request = route.request
        kind = request.resource_type
        if request.method != "GET":
            blocked["method"] += 1
            route.abort()
            return
        if kind == "document" and request.url == url and request.frame == page.main_frame and not accepted["document"]:
            data, mime = document
            accepted["document"] += 1
            orig = policy["document"]
            policy_csp = ", ".join(filter(None, (CSP, orig.get("content-security-policy"))))
            response = {**orig, "content-type":mime,"content-security-policy":policy_csp,
                        "permissions-policy":"autoplay=(), camera=(), microphone=(), geolocation=()",
                        "x-content-type-options":"nosniff","cache-control":"no-store"}
            route.fulfill(status=200, body=data, headers=response)
        elif kind == "stylesheet" and request.url in styles:
            data, mime = styles[request.url]
            accepted["stylesheet"] += 1
            orig = policy["stylesheets"].get(request.url, {})
            route.fulfill(status=200, body=data, headers={**orig,"content-type":mime,
                          "x-content-type-options":"nosniff","cache-control":"no-store"})
        else:
            blocked[kind] += 1
            route.abort()

    context.route("**/*", fulfill)
    try:
        page.goto(url, wait_until="load", timeout=20000)
        if page.url != url or accepted["document"] != 1 or len(page.frames) != 1:
            raise RuntimeError("unexpected navigation or frame in static reference")
        snapshots = {}
        for scroll in (0, 500):
            page.evaluate("(y) => scrollTo(0,y)", scroll)
            # Trusted geometry instrumentation, not page JS.
            geom = page.evaluate(GEOMETRY_JS)
            if geom["script_marker"]:
                raise RuntimeError("page script ran in scripting-disabled Chromium")
            if len(geom["geometry"]) > 20_000:
                raise RuntimeError("Chromium geometry exceeds bounded diagnostic")
            screenshot = output/f"chrome-{width}x{height}-y{scroll}.png"
            page.screenshot(path=screenshot, animations="disabled", timeout=20000)
            geom.pop("script_marker", None)
            snapshots[scroll] = geom
        return snapshots, dict(accepted), dict(blocked)
    finally:
        context.close()


def rust_reference(binary, bundle, output, width, height, scroll):
    png = output/f"render-{width}x{height}-y{scroll}.png"
    env = {k:v for k,v in os.environ.items() if k in {"PATH","HOME","LANG","LC_ALL","XDG_CACHE_HOME","XDG_CONFIG_HOME"}}
    r = subprocess.run([str(binary),str(bundle),str(png),str(width),str(height),str(scroll)],
                       timeout=60,capture_output=True,text=True,env=env)
    if r.returncode:
        # Don't upload arbitrary snippets of page source or error strings.
        raise RuntimeError(f"rENDER static renderer exited {r.returncode}")
    return json.loads(r.stdout.strip().splitlines()[-1])


def geometry_delta(render, chrome, width, height):
    r = render["geometry"]
    c = chrome["geometry"]
    paths = set(r) & set(c)
    common = {path for path in paths if r[path][5] == c[path][5]}
    result = []
    wrap_deltas = 0
    r_horizontal = c_horizontal = 0
    visibility_deltas = 0
    def viewport_fraction(box, scroll):
        x,y,w,h = box[:4]
        if w<=0 or h<=0: return 0
        visible=max(0,min(x+w,width)-max(x,0))*max(0,min(y+h,scroll+height)-max(y,scroll))
        return min(1,visible/(w*h))
    for path in common:
        a,b = r[path],c[path]
        if a[4] != b[4]:
            wrap_deltas += 1
        if abs(viewport_fraction(a,render["scroll_actual"])-viewport_fraction(b,chrome["scroll_actual"])) > .05:
            visibility_deltas += 1
        delta = max(abs(a[i]-b[i]) for i in range(4))
        if delta > 2:
            result.append((round(delta,3),path,a,b))
        if a[0] < -1 or a[0]+a[2] > width+1:
            r_horizontal += 1
        if b[0] < -1 or b[0]+b[2] > width+1:
            c_horizontal += 1
    result.sort(reverse=True)
    text_paths=set(render.get('text_boxes',{})) & set(chrome.get('text_boxes',{})) & common
    text_count_mismatches=sum(render['text_boxes'][k]!=chrome['text_boxes'][k] for k in text_paths)
    return {"shared_boxes":len(common),"parser_path_tag_mismatches":len(paths-common),"render_only_boxes":len(set(r)-set(c)),
            "chrome_only_boxes":len(set(c)-set(r)),"geometry_over_2px":len(result),
            "fragment_rect_count_mismatch":wrap_deltas,
            "direct_text_fragment_count_mismatches":text_count_mismatches,
            "viewport_overlap_fraction_mismatch_gt5pct":visibility_deltas,
            "horizontal_outside_viewport_boxes":{"render":r_horizontal,"chrome":c_horizontal},
            "scroll_extent_delta":[round(render["scroll_max"][i]-chrome["scroll_max"][i],3) for i in range(2)],
            "scroll_origin_delta":round(render["scroll_actual"]-chrome["scroll_actual"],3),
            "largest_geometry_deltas":[{"path":p,"max_delta":d,"render":a,"chrome":b}
                                       for d,p,a,b in result[:20]]}


def pixel_delta(a,b,width,height):
    with Image.open(a) as ra,Image.open(b) as cb:
        if ra.size != (width,height) or cb.size != (width,height):
            raise RuntimeError("renderers did not produce same viewport")
        d = ImageChops.difference(ra.convert("RGB"), cb.convert("RGB"))
        changed = sum(max(x)>8 for x in d.get_flattened_data())
        mean = sum(ImageStat.Stat(d).mean)/3
        return {"different_pixels_gt8":changed,"fraction_gt8":round(changed/(width*height),6),
                "mean_abs_rgb":round(mean,3),"render_sha256":hashlib.sha256(a.read_bytes()).hexdigest(),
                "chrome_sha256":hashlib.sha256(b.read_bytes()).hexdigest()}


def fixture(directory):
    directory.mkdir(mode=0o700)
    # All texts and CSS are synthetic. Attempts below must stay blocked; no
    # actual media URL or external dependency is prefetched.
    (directory/"document.html").write_text("""<!doctype html><html><head>
    <link rel=stylesheet href="https://fixture.invalid/site.css">
    <style>body{margin:0;font:16px 'DejaVu Sans'} #t{width:100px;background:#eef}
    .bar{width:120px;height:30px;background:#17a56b}</style>
    <script>document.documentElement.setAttribute('data-script-ran','1');</script>
    </head><body><main class=grid><div class=bar></div><p id=t>Line wrapping fixture text.</p>
    <img src="https://blocked.invalid/image.png"><video autoplay src="https://blocked.invalid/video.mp4"></video>
    <div style="height:1200px;background:#eee"></div></main></body></html>""")
    (directory/"style-00.css").write_text("@import url('https://blocked.invalid/unlisted.css');"
                                          ".grid{display:grid;grid-template-columns:160px 1fr;width:300px}")
    (directory/"manifest.tsv").write_text("https://fixture.invalid/\tutf-8\n"
                                           "https://fixture.invalid/site.css\tutf-8\tstyle-00.css\n")


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--bundle-dir",type=Path,required=True)
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--binary",type=Path,required=True)
    p.add_argument("--fixture-only",action="store_true")
    args=p.parse_args()
    require_isolation()
    args.output.mkdir(parents=True,exist_ok=True)
    if args.fixture_only:
        fixture(args.bundle_dir/"fixture")
    results=[]
    with sync_playwright() as playwright:
        # No falling back to --no-sandbox if runner security policy rejects launch.
        browser=playwright.chromium.launch(chromium_sandbox=True,headless=True,
                                          args=["--disable-background-networking","--no-first-run",
                                                "--disable-component-update"])
        try:
            for route in ROUTE_NAMES:
                bundle=args.bundle_dir/route
                if not bundle.is_dir() or (route=="fixture")!=args.fixture_only:
                    continue
                output=args.output/route
                output.mkdir()
                summary={"route":route,"frames":[]}
                for width,height in VIEWPORTS:
                    try:
                        chrome,accepted,blocked=chrome_reference(browser,bundle,output,width,height)
                        if args.fixture_only and (accepted.get("stylesheet")!=1 or not blocked.get("stylesheet")):
                            raise RuntimeError("controlled vetted CSS must load exactly once")
                        for scroll in (0,500):
                            render=rust_reference(args.binary,bundle,output,width,height,scroll)
                            c=chrome[scroll]
                            rg=geometry_delta(render,c,width,height)
                            px=pixel_delta(output/f"render-{width}x{height}-y{scroll}.png",
                                           output/f"chrome-{width}x{height}-y{scroll}.png",width,height)
                            # Keep only numeric counters/ordinal paths, no original DOM or URLs.
                            entry={"viewport":[width,height],"scroll_requested":scroll,"geometry":rg,"pixels":px,
                                   "render":{k:v for k,v in render.items() if k not in {"geometry","text_boxes"}},
                                   "chrome":{k:v for k,v in c.items() if k not in {"geometry","text_boxes"}},
                                   "chrome_replayed_requests":accepted,"chrome_denied_requests":blocked}
                            summary["frames"].append(entry)
                            if args.fixture_only and (render["css_loaded"]!=1 or rg["shared_boxes"]<4 or len(render["geometry"])<4):
                                raise RuntimeError("controlled renderer geometry/CSS failed")
                    except (RuntimeError,ValueError,OSError,subprocess.TimeoutExpired) as error:
                        summary.setdefault("errors",[]).append({"viewport":[width,height],
                                                                "type":type(error).__name__})
                        if args.fixture_only:
                            raise
                summary["outcome"]="comparison_collected" if len(summary["frames"])==4 else "comparison_incomplete"
                results.append(summary)
        finally:
            version=browser.version
            browser.close()
    if args.fixture_only and (not results or results[0]["outcome"]!="comparison_collected"):
        raise RuntimeError("controlled offline two-engine gates incomplete")
    fonts = subprocess.check_output(["fc-list"], timeout=15)
    font_inventory = b"\n".join(sorted(fonts.splitlines()))
    report={"scope":"Original HTML and selected CSS, JS/media/webfonts/images/navigation disabled. "
                    "Offline two-engine layout diagnostic, not live website support.",
            "reference":f"Chromium {version} (sandbox, network none, scripting disabled)",
            "system_font_inventory_sha256":hashlib.sha256(font_inventory).hexdigest(),
            "system_font_inventory_count":len(fonts.splitlines()),
            "viewports":VIEWPORTS,"results":results}
    (args.output/"comparison.json").write_text(json.dumps(report,indent=2)+"\n")


if __name__=="__main__":
    main()
