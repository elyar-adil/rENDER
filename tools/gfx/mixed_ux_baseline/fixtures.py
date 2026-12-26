"""Self-authored deterministic browser UX fixtures; local HTTP assets only."""
from __future__ import annotations

import struct
import zlib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from benchmark_fractional_scroll import make_fixture


def generated_feed() -> bytes:
    # Exact public render-perf generated fixture, independently mirrored so
    # the same bytes also exercise real headless HTTP navigation.
    backgrounds = ["#eef4ff", "#f8f1ff", "#effaf4", "#fff7ed"]
    accents = ["#2463eb", "#8b39d7", "#16875b", "#c2540a"]
    source = """<!doctype html><html><head><style>
html, body { display: block; margin: 0; background-color: #f5f7fb; color: #20242c; }
main { display: block; width: 100%; padding-top: 12px; padding-bottom: 12px; }
.card { display: block; width: 1184px; height: 76px; margin-top: 8px; margin-right: 16px; margin-bottom: 8px; margin-left: 16px; padding-top: 10px; padding-right: 14px; padding-bottom: 10px; padding-left: 14px; border-top-width: 1px; border-right-width: 1px; border-bottom-width: 1px; border-left-width: 1px; border-top-style: solid; border-right-style: solid; border-bottom-style: solid; border-left-style: solid; border-top-color: #dce1e8; border-right-color: #dce1e8; border-bottom-color: #dce1e8; border-left-color: #dce1e8; }
.title { display: block; font-size: 17px; font-weight: 700; line-height: 24px; }
.body { display: block; margin-top: 6px; font-size: 13px; line-height: 18px; color: #596273; }
</style></head><body><main>"""
    source += "".join(
        f'<article class="card" style="background-color:{backgrounds[i%4]}"><span class="title" style="color:{accents[i%4]}">Deterministic render card {i}</span><span class="body">Stable paint workload with text, borders, and a scrollable document.</span></article>'
        for i in range(768)
    )
    return (source + "</main></body></html>").encode("utf-8")


def png_thumb(index: int) -> bytes:
    def chunk(tag: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + tag + body + struct.pack(">I", zlib.crc32(tag + body) & 0xffffffff)
    width, height = 96, 64
    rows = b"".join(
        b"\0" + b"".join(bytes(((x*3+index*31)%256, (y*4+index*17)%256,
                              (x+y+index*23)%256, 255)) for x in range(width))
        for y in range(height)
    )
    # A single explicitly encoded stored DEFLATE block makes fixture bytes
    # independent of compressor version/heuristics.
    assert len(rows) < 65536
    stream = (b"\x78\x01\x01" + struct.pack("<HH", len(rows), 65535-len(rows))
              + rows + struct.pack(">I", zlib.adler32(rows) & 0xffffffff))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", stream)
            + chunk(b"IEND", b""))


READY = (18, 121, 211)
ACTIVE = (167, 75, 214)
INACTIVE_CSS = "#1279d3"
ACTIVE_CSS = "#a74bd6"
MARKER_X, MARKER_Y = 24, 16
MARKER_W, MARKER_H = 64, 48
RAIL_X, RAIL_SAMPLE_Y = 5, 190


def rail_color(index: int) -> tuple[int, int, int]:
    return (20+index//128, 50+index%128, 200)


def rail_markup() -> str:
    return "<div class='rail'>" + "".join(
        f"<i style='background:rgb({r},{g},{b})'></i>"
        for r, g, b in (rail_color(i) for i in range(512))
    ) + "</div>"


STYLE = """
*{box-sizing:border-box}
html,body{margin:0;padding:0;background:#e7edf3;color:#26344c;font:16px sans-serif}
.rail{position:absolute;top:0;left:0;width:14px;z-index:9}
.rail i{display:block;width:14px;height:12px}
header{position:sticky;top:0;height:68px;background:#f7fafc;z-index:3;border-bottom:1px solid #cfd9e6;padding:18px 108px}
header strong{font-size:20px}.nav{margin-left:24px;color:#537396}
#action{position:fixed;left:24px;top:16px;width:64px;height:48px;background:#e1e5eb;border:0;padding:0;z-index:20;border-radius:0}
#status{position:fixed;left:96px;top:16px;width:24px;height:48px;background:#e1e5eb;z-index:20}
.shell{max-width:1250px;margin:16px 24px 24px 30px;display:grid;grid-template-columns:220px minmax(0,1fr);gap:16px}
.sidebar{padding:18px;background:#f8fafb;border:1px solid #cbd5e0}.sidebar div{padding:9px;border-bottom:1px solid #e1e6ed}
.cards{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:12px}
.card{padding:12px;background:#fff;border:1px solid #d3dce7;border-radius:8px;min-height:116px}
.row{display:flex;gap:12px;align-items:flex-start}.thumb{width:96px;height:64px;object-fit:cover}
h2{font-size:16px;margin:0 0 6px}p{font-size:13px;line-height:19px;color:#51637a;margin:0}
.card .detail{display:none;margin-top:8px;color:#274577;border-top:1px solid #deebf5;padding-top:6px}
.expanded .detail{display:block}
.dashboard .cards{grid-template-columns:repeat(3,minmax(0,1fr))}
.badge{display:inline-block;background:#e4eef7;padding:3px 7px;font-size:12px}
.fixed-note{position:fixed;right:14px;bottom:14px;background:#385b87;color:white;padding:10px;z-index:5}
@media(max-width:800px){.shell{grid-template-columns:1fr}.cards,.dashboard .cards{grid-template-columns:1fr}}
"""


def mixed_page(kind: str) -> bytes:
    count = 160 if kind == "news" else 180
    cards = []
    for i in range(count):
        title = f"Local article {i}" if kind == "news" else f"Project window {i}"
        cards.append(f"<article class='card'><div class='row'><img class='thumb' src='/thumb-{i%8}.png' width='96' height='64' alt=''><div><h2>{title}</h2><p>Ordinary nested text with a compact thumbnail and metadata.</p><span class='badge'>Group {i%7}</span></div></div><p class='detail'>Expanded detail for realistic reflow and repaint.</p></article>")
    sidebar = "".join(f"<div>Section {i}</div>" for i in range(16))
    return ("<!doctype html><html><head><meta charset='utf-8'><title>Neutral "
            + kind + "</title><style>" + STYLE + "</style></head><body class='" + kind + "'>"
            + rail_markup() + "<header><strong>Workspace</strong><span class='nav'>Overview · Archive · Activity</span></header>"
            + "<div id='action' role='button' aria-label='Toggle details'></div><div id='status'></div>"
            + "<main class='shell'><aside class='sidebar'>" + sidebar + "</aside>"
            + "<section id='cards' class='cards'>" + "".join(cards) + "</section></main>"
            + "<aside class='fixed-note'>Local demo</aside><script>"
            + "var action=document.getElementById('action');var status=document.getElementById('status');"
            + "var cards=document.getElementById('cards');var expanded=false;"
            + "function update(){var c=expanded?'#a74bd6':'#1279d3';"
            + "action.setAttribute('style','background:'+c);status.setAttribute('style','background:'+c);"
            + "cards.setAttribute('class',expanded?'cards expanded':'cards');"
            + "action.setAttribute('data-state',expanded?'expanded':'collapsed');}"
            + "action.addEventListener('click',function(){expanded=!expanded;update();});update();"
            + "</script></body></html>").encode("utf-8")


def pages(directory: Path) -> dict[str, bytes]:
    longform = directory / "longform.html"
    make_fixture(longform)
    return {
        "generated_feed": generated_feed(),
        "longform": longform.read_bytes(),
        "mixed_news": mixed_page("news"),
        "mixed_dashboard": mixed_page("dashboard"),
    }


def script_controls() -> tuple[dict[str, bytes], bytes]:
    # Minimal independently authored controls. Neither CSS nor initial HTML
    # contains the executed marker color or data-state before the script runs.
    prefix = ("<!doctype html><meta charset='utf-8'><style>"
              "html,body{margin:0;background:#f5f7fb}"
              "#probe{position:absolute;left:24px;top:16px;width:64px;height:48px;background:#e1e5eb}"
              "</style><div id='probe'></div>")
    inline = ("document.getElementById('probe').setAttribute('style','background:#1279d3');"
              "document.getElementById('probe').setAttribute('data-state','inline-executed');")
    external = ("document.getElementById('probe').setAttribute('style','background:#a74bd6');"
                "document.getElementById('probe').setAttribute('data-state','external-executed');")
    return {
        "probe_inline": (prefix+"<script>"+inline+"</script>").encode("utf-8"),
        "probe_external": (prefix+"<script src='/probe-external.js'></script>").encode("utf-8"),
    }, external.encode("utf-8")
