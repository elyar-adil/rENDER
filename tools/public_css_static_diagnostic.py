"""Rust-only original document/CSS layout diagnostic, not visual parity.

The caller runs this process in a non-root, network-none, read-only
container with no capabilities. The static Rust example reads only the
explicit validated bundle and system fonts; it constructs no browser session,
JS runtime, HTTP transport, remote font/image loader or media player.
"""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unicodedata

from package_desktop import png_rows
from public_site_smoke import ROUTES, Projection, decode_document

VIEWPORTS = ((1180, 780), (430, 932))
SCROLLS = (0, 500)
MAX_ELEMENTS = 20_000
ORDINAL_PATH = re.compile(r"(?:/[0-9]+)+\Z")
ISSUE_KEY = re.compile(r"[A-Za-z0-9_.()]+\Z")


def require_isolation():
    if os.getuid() == 0:
        raise RuntimeError("static renderer requires non-root sandbox")
    names = [line.split(":")[0].strip() for line in Path("/proc/net/dev").read_text().splitlines()[2:] if ":" in line]
    if sorted(names) != ["lo"] or Path("/proc/net/route").read_text().splitlines()[1:]:
        raise RuntimeError("static renderer requires a network-none namespace")
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines() if ":" in line)
    if int(status.get("CapEff","-1").strip(), 16) != 0 or status.get("NoNewPrivs","").strip() != "1" or status.get("Seccomp","").strip() != "2":
        raise RuntimeError("static renderer requires dropped capabilities, no-new-privileges and seccomp")
    roots = [line.split()[5].split(",") for line in Path("/proc/self/mountinfo").read_text().splitlines()
             if len(line.split()) >= 6 and line.split()[4] == "/"]
    if len(roots) != 1 or "ro" not in roots[0]:
        raise RuntimeError("static renderer requires a read-only root filesystem")
    if any(k.startswith(("GITHUB_TOKEN","GH_TOKEN","ACTIONS_ID_TOKEN","SSH_AUTH_SOCK")) for k in os.environ):
        raise RuntimeError("credentials may not enter the isolated renderer")


def file_bytes(path, maximum):
    if path.is_symlink() or not path.is_file() or path.stat().st_size > maximum:
        raise ValueError("unexpected replay file")
    return path.read_bytes()


def verify_bundle(bundle, prefetched):
    manifest = file_bytes(bundle/"manifest.tsv", 64*1024).decode().splitlines()
    url,charset = manifest[0].split("\t")
    if url != prefetched["final_url"]:
        raise ValueError("captured document URL mismatch")
    document = file_bytes(bundle/"document.html",4*1024*1024)
    if hashlib.sha256(document).hexdigest() != prefetched["document_sha256"]:
        raise ValueError("captured document bytes mismatch")
    selected = [a for a in prefetched["selected_styles"] if a["outcome"] == "captured_css"]
    if len(selected) != len(manifest)-1:
        raise ValueError("captured stylesheet count mismatch")
    total = 0
    for i,(line,expected) in enumerate(zip(manifest[1:],selected,strict=True)):
        asset,_,name=line.split("\t")
        if asset!=expected["url"] or name!=f"style-{i:02}.css" or i>=12:
            raise ValueError("captured stylesheet identity mismatch")
        css=file_bytes(bundle/name,1024*1024)
        if hashlib.sha256(css).hexdigest()!=expected["sha256"]:
            raise ValueError("captured stylesheet bytes mismatch")
        total+=len(css)
    if total>6*1024*1024:
        raise ValueError("captured CSS exceeds bounded total")
    return document,charset


def anonymous_text(text):
    """Preserve whitespace and approximate glyph categories, not words."""
    output=[]
    for c in text:
        if c.isspace():
            output.append(c)
        elif c.isdecimal():
            output.append("0")
        elif unicodedata.east_asian_width(c) in ("F","W"):
            output.append("字")
        elif c.isascii() and c.isupper():
            output.append("A")
        elif c.isascii() and c.islower():
            output.append("a")
        else:
            output.append("·")
    return "".join(output)


class AnonymizedProjection(Projection):
    def handle_data(self, data):
        super().handle_data(anonymous_text(data))


def sanitized_structure(document, charset):
    """A safe semantic fixture, explicitly not the original CSS-layout input."""
    projection=AnonymizedProjection()
    projection.feed(decode_document(document,charset))
    return projection.shell()


def summarize_png(path, width, height):
    w,h,channels,rows=png_rows(path)
    if (w,h)!=(width,height):
        raise ValueError("unexpected PNG viewport")
    pixels=Counter(pixel for row in rows for pixel in
                   (bytes(row[i:i+channels]) for i in range(0,len(row),channels)))
    most=pixels.most_common(1)[0][1]
    green=sum(count for color,count in pixels.items() if color[:3]==bytes((23,165,107)))
    return {"width":w,"height":h,"dominant_pixel_fraction":round(most/(w*h),6),
            "non_dominant_pixels":w*h-most,"green_fixture_pixels":green,
            "sha256":hashlib.sha256(path.read_bytes()).hexdigest()}


def validate_numeric_evidence(report):
    geometry=report["geometry"]
    if len(geometry)>MAX_ELEMENTS or any(not ORDINAL_PATH.fullmatch(k) or len(v)!=6 or any(type(n) not in (int,float) or not math.isfinite(n) for n in v) for k,v in geometry.items()):
        raise ValueError("invalid bounded ordinal geometry")
    if len(report["text_boxes"])>MAX_ELEMENTS or any(not ORDINAL_PATH.fullmatch(k) or type(v) is not int for k,v in report["text_boxes"].items()):
        raise ValueError("invalid text geometry")
    if len(report["issue_counts"])>1024 or any(not ISSUE_KEY.fullmatch(k) or type(v) is not int for k,v in report["issue_counts"].items()):
        raise ValueError("invalid closed diagnostic categories")
    return report


def summarize_geometry(report,width,height):
    g=report["geometry"]
    return {"ordinal_boxes":len(g),
            "horizontal_outside_viewport":sum((x[0]<-1 or x[0]+x[2]>width+1) for x in g.values()),
            "zero_area_boxes":sum(x[2]<=0 or x[3]<=0 for x in g.values()),
            "text_box_owners":len(report["text_boxes"]),
            "maximum_scroll":report["scroll_max"],
            "actual_scroll":report["scroll_actual"],
            "viewport":[width,height]}


def geometry_map(report,path,width,height):
    """Content-free measured box diagram, NOT an actual page screenshot."""
    scroll=report["scroll_actual"]
    lines=[f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}">',
           '<rect width="100%" height="100%" fill="#fff"/>',
           '<g fill="none" stroke="#3e70a6" stroke-width="0.7" stroke-opacity=".6">']
    visible=0
    for rect in report["geometry"].values():
        x,y,w,h=rect[:4]; y-=scroll
        left,top=max(x,0),max(y,0)
        right,bottom=min(x+w,width),min(y+h,height)
        if right<=left or bottom<=top:
            continue
        lines.append(f'<rect x="{left:.1f}" y="{top:.1f}" width="{right-left:.1f}" height="{bottom-top:.1f}"/>')
        visible+=1
        if visible>=2000:
            break
    lines+=['</g><rect x="0" y="0" width="100%" height="24" fill="#fff"/>',
            '<text x="10" y="17" font-family="sans-serif" font-size="12" fill="#203448">Measured geometry map (content omitted; not site screenshot)</text>',
            '</svg>']
    path.write_text("\n".join(lines))


def run_static(binary,bundle,out,width,height,scroll,controlled):
    # Actual public raster is read/measured in disposable private storage,
    # never copied to the shareable evidence bundle. It could contain
    # arbitrary public usernames or tokens rendered as text. Controlled
    # synthetic fixture has no identifying information and can retain PNG.
    with tempfile.TemporaryDirectory(prefix="rust-static-raster-") as temp:
        path=(out if controlled else Path(temp))/f"render-{width}x{height}-y{scroll}.png"
        env={k:v for k,v in os.environ.items() if k in {"PATH","HOME","LANG","LC_ALL","XDG_CACHE_HOME","XDG_CONFIG_HOME"}}
        run=subprocess.run([str(binary),str(bundle),str(path),str(width),str(height),str(scroll)],
                           env=env,timeout=60,capture_output=True,text=True)
        if run.returncode:
            # Never upload page-derived stdout/stderr or unparsed source.
            raise RuntimeError(f"static renderer exited {run.returncode}")
        report=validate_numeric_evidence(json.loads(run.stdout.strip().splitlines()[-1]))
        image=summarize_png(path,width,height)
        retained=path.name if controlled else None
    # Only deterministic numeric geometry, closed categories and a synthetic
    # content-free map. Synthetic fixture retains its actual raster as well.
    numeric=out/f"render-{width}x{height}-y{scroll}.json"
    numeric.write_text(json.dumps(report,indent=2,allow_nan=False)+"\n")
    mapping=out/f"geometry-{width}x{height}-y{scroll}.svg"
    geometry_map(report,mapping,width,height)
    return {"viewport":[width,height],"requested_scroll":scroll,
            "geometry":summarize_geometry(report,width,height),"actual_raster_metrics":image,
            "counters":{k:v for k,v in report.items() if k not in ("geometry","text_boxes")},
            "numeric_fixture":numeric.name,"geometry_map":mapping.name,
            "actual_raster_retained":retained}


def fixture(bundle):
    bundle.mkdir(mode=0o700)
    # Only synthetic strings. The static Rust renderer has no network
    # transport or media loader, so these unreachable URL placeholders
    # must not produce I/O. Original-site JavaScript is never executed.
    body=b"""<!doctype html><html><head>
    <link rel=stylesheet href="https://fixture.invalid/site.css">
    <style>body{margin:0;font:16px 'DejaVu Sans'} #t{width:100px;background:#eef}
    .bar{height:30px;background:#17a56b}</style>
    <script>document.querySelector('.bar').style.background='red';</script>
    </head><body><main class=grid><div class=bar></div><p id=t>Line wrapping fixture text.</p>
    <img src="https://blocked.invalid/image.png"><video autoplay src="https://blocked.invalid/video.mp4"></video>
    <div style="height:1200px;background:#eee"></div></main></body></html>"""
    css=b"@import url('https://blocked.invalid/unlisted.css');.grid{display:grid;grid-template-columns:160px 1fr;width:300px}"
    (bundle/"document.html").write_bytes(body)
    (bundle/"style-00.css").write_bytes(css)
    (bundle/"manifest.tsv").write_text("https://fixture.invalid/\tutf-8\nhttps://fixture.invalid/site.css\tutf-8\tstyle-00.css\n")
    return {"route":"fixture","outcome":"offline_bundle_ready","final_url":"https://fixture.invalid/",
            "document_sha256":hashlib.sha256(body).hexdigest(),
            "selected_styles":[{"url":"https://fixture.invalid/site.css","outcome":"captured_css","sha256":hashlib.sha256(css).hexdigest()}]}


def diagnose(binary,bundle,output,prefetched,controlled):
    source,charset=verify_bundle(bundle,prefetched)
    output.mkdir()
    (output/"semantic-structure-only.html").write_text(sanitized_structure(source,charset))
    frames=[]
    errors=[]
    for width,height in VIEWPORTS:
        for scroll in SCROLLS:
            try:
                result=run_static(binary,bundle,output,width,height,scroll,controlled)
                if controlled:
                    counters=result["counters"]
                    assert counters["css_loaded"]==1 and result["geometry"]["ordinal_boxes"]>=4
                    assert (result["actual_raster_metrics"]["green_fixture_pixels"]==4800 if scroll==0
                            else result["actual_raster_metrics"]["green_fixture_pixels"]==0)
                    assert "issue_counts" in counters and counters["issue_counts"]
                frames.append(result)
            except (RuntimeError,ValueError,OSError,KeyError,AssertionError,subprocess.TimeoutExpired) as error:
                if controlled:
                    raise
                errors.append({"viewport":[width,height],"scroll":scroll,"type":type(error).__name__})
    visible=any(x["actual_raster_metrics"]["non_dominant_pixels"]>100 for x in frames if x["requested_scroll"]==0)
    outcome=("limited_static_layout_evidence" if len(frames)==4 and visible else
             "static_layout_blank_or_incomplete")
    return {"route":prefetched["route"],"outcome":outcome,"frames":frames,"errors":errors,
            "omitted_dependencies":["original-site JavaScript and API interactions","external images and video/audio",
                                     "remote webfonts","unselected/redirected stylesheets and @imports",
                                     "login, navigation, authenticated state"],
            "visual_correctness_verified":False}


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--bundle-dir",type=Path,required=True)
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--binary",type=Path,required=True)
    p.add_argument("--prefetch-report",type=Path)
    p.add_argument("--fixture-only",action="store_true")
    p.add_argument("--source",required=True)
    args=p.parse_args()
    require_isolation()
    if not re.fullmatch("[a-f0-9]{40}",args.source):
        raise ValueError("required verified source commit")
    args.output.mkdir(parents=True,exist_ok=True)
    if args.fixture_only:
        captures=[fixture(args.bundle_dir/"fixture")]
    else:
        if args.prefetch_report is None:
            raise ValueError("prefetch provenance required")
        captures=json.loads(args.prefetch_report.read_text())["results"]
        if not isinstance(captures,list) or [c["route"] for c in captures]!=list(ROUTES):
            raise ValueError("unexpected fixed route list")
    result=[]
    for capture in captures:
        route=capture["route"]
        if capture["outcome"]!="offline_bundle_ready":
            result.append({"route":route,"outcome":"capture_stopped","reason":capture["outcome"]})
            continue
        result.append(diagnose(args.binary,args.bundle_dir/route,args.output/route,capture,args.fixture_only))
    if args.fixture_only and (len(result)!=1 or result[0]["outcome"]!="limited_static_layout_evidence"):
        raise RuntimeError("controlled renderer fixture failed")
    fonts=sorted(subprocess.check_output(["fc-list"],timeout=15).splitlines())
    report={"source_sha":args.source,"scope":"Rust-only static HTML/author CSS layout, no Chrome reference. "
             "Visual parity, interactive behavior, and full compatibility are NOT verified.",
             "system_font_inventory_sha256":hashlib.sha256(b"\n".join(fonts)).hexdigest(),
             "results":result}
    (args.output/"static-layout-diagnostic.json").write_text(json.dumps(report,indent=2,allow_nan=False)+"\n")
    print(json.dumps({"scope":report["scope"],"results":[{"route":r["route"],"outcome":r["outcome"],
          "frames":len(r.get("frames",[]))} for r in result]},indent=2))


if __name__=="__main__":
    main()
