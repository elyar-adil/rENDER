"""Independent synthetic UI geometry for profiling actual rENDER stacking effects.
No external resources, text/font dependencies, user snapshots, or live sites.
The same authored markup isolates opacity, mask, colour filter, blur and shadow.
"""
from __future__ import annotations

import base64
import struct
import zlib


def _mask_png() -> str:
    # 8x8 alpha ramp, authored bytes (RGBA), no imported image.
    def chunk(kind: bytes, payload: bytes) -> bytes:
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)

    scan = b"".join(b"\0" + b"".join(bytes((0, 0, 0, (x * 17 + y * 11) % 256)) for x in range(8)) for y in range(8))
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 8, 8, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(scan)) + chunk(b"IEND", b"")
    return "data:image/png;base64," + base64.b64encode(png).decode("ascii")


def _page(content: str, css: str = "") -> bytes:
    return ("""<!doctype html><html><head><meta charset="utf-8"><style>
*{box-sizing:border-box}
html,body{margin:0;padding:0}
body{background:#e7eef4}
.stage{position:relative;width:100%;height:960px;overflow:hidden}
.tile{position:absolute;width:64px;height:47px;border-radius:6px;background:#297cba;opacity:.83}
.chip{position:absolute;left:9px;top:8px;width:20px;height:17px;border-radius:4px;background:#c6f2d8}
.pin{position:absolute;right:8px;bottom:7px;width:13px;height:10px;background:#f5bf72}
.panel{position:absolute;width:270px;height:144px}
.panel>.tile{left:13.25px;top:16.5px}
.outer{position:absolute;width:180px;height:117px;border-radius:8px;overflow:hidden;opacity:.72;transform:rotate(-6deg);background:#d5e2e9}
.outer>.tile{left:12.5px;top:17px}
.outer>.tile.second{left:145px;top:75px}
""" + css + "</style></head><body><main class='stage'>" + content + "</main></body></html>").encode("utf-8")


def _tiles(kind: str) -> str:
    result = []
    for i in range(30):
        x, y = 22 + (i % 6) * 151, 25 + (i // 6) * 103
        hue = ["#317cca", "#a65d8c", "#52a487", "#cf794c", "#5d77a2"][i % 5]
        # Some fractional placements and clipped edges without any SVG/text.
        if i == 0:
            x = -18
        if i == 29:
            x = 900
        transform = "transform:translate(.5px,1.25px)" if i % 5 == 0 else ""
        effect = {
            "opacity": "",
            "blur": f"filter:blur({[1.75, 3.5, 5.25][i % 3]}px)",
            "shadow": f"filter:drop-shadow({[-8, 5, 9][i % 3]}px {[4,-6,7][i % 3]}px {[1.5,3.25,5][i % 3]}px #243e68a8)",
            "color": "filter:brightness(1.17) grayscale(.25) saturate(1.35)",
        }[kind]
        result.append(f"<div class='tile' style='left:{x}px;top:{y}px;background:{hue};{transform};{effect}'><i class='chip'></i><i class='pin'></i></div>")
    return "".join(result)


def _mask_sparse() -> bytes:
    masks = [
        "linear-gradient(37deg,transparent 5%,#000 43%,#0008 74%,transparent 96%)",
        "radial-gradient(ellipse at 38% 54%,#000 0%,#0008 52%,transparent 90%)",
        "repeating-linear-gradient(71deg,transparent 0px,#000 7px,transparent 14px)",
        f"url('{_mask_png()}')",
    ]
    tags = []
    # Each panel is mostly transparent, resembling content-only overlay cards.
    # The mask clip is larger than the painted tile: transparent input cells
    # inside the clip are meaningful work opportunities, not just off-screen.
    for i in range(18):
        x = -13 + (i % 3) * 304
        y = 19 + (i // 3) * 121
        m = masks[i % len(masks)]
        tags.append(f"<div class='panel' style='left:{x}px;top:{y}px;mask-image:{m};mask-size:59.5px 37.25px;mask-repeat:repeat;mask-position:2.25px 1.5px;transform:translate(.5px,1.25px)'><div class='tile'><i class='chip'></i><i class='pin'></i></div></div>")
    # A full-width sparse banner controls the large-clip case.
    tags.append("<div class='panel' style='left:0;top:555px;width:100%;height:92px;mask-image:linear-gradient(90deg,transparent,#000 35%,#000 70%,transparent);mask-repeat:no-repeat'><div class='tile' style='left:45%;top:14px'></div></div>")
    return _page("".join(tags))


def _mask_dense() -> bytes:
    return _page("""<div style='position:absolute;left:25px;top:20px;width:89%;height:515px;background:#45789b;mask-image:linear-gradient(34deg,#000 0%,#000b 36%,#000 77%,#0007 100%);mask-size:137.5px 95.25px;mask-repeat:repeat;mask-position:3.5px 2.25px'><div class='tile' style='left:120px;top:63px'></div></div>""")


def _blur_dense() -> bytes:
    # Dense surface intended to force full or near-full filter fallback, with
    # a modest radius so this control does not dominate hosted runtime.
    return _page("""<div style='position:absolute;left:12px;top:9px;width:94%;height:520px;background:#8da9bb;filter:blur(2.25px)'><div style='position:absolute;left:20px;top:40px;width:45%;height:390px;background:#2d78ac'></div><div style='position:absolute;right:31px;top:80px;width:25%;height:300px;background:#b56c70;opacity:.64'></div></div>""")


def _mixed_nested() -> bytes:
    result = []
    for i in range(12):
        x,y = 18 + (i % 4) * 225, 18 + (i // 4) * 177
        child = "filter:blur(3.25px) drop-shadow(5px -4px 2px #30456f99)"
        if i % 2 == 0:
            child += ";mask-image:linear-gradient(20deg,transparent,#000 30%,#000 72%,transparent);mask-size:48.5px 34.25px;mask-repeat:repeat"
        result.append(f"<div class='outer' style='left:{x}px;top:{y}px;transform:translate(.5px,1.25px) rotate(-6deg)'><div class='tile' style='{child}'><i class='chip'></i></div><div class='tile second' style='filter:drop-shadow(-6px 7px 2px #354266aa);background:#d06e80'></div></div>")
    result.append("<div class='tile' style='left:-19px;top:572px;filter:blur(7px);mask-image:radial-gradient(ellipse,#000,transparent)'></div>")
    result.append("<div class='tile' style='left:1500px;top:55px;filter:blur(8px)'></div>")
    return _page("".join(result))


def fixture_pages() -> dict[str, bytes]:
    return {
        "effects_opacity_control.html": _page(_tiles("opacity")),
        "effects_mask_sparse.html": _mask_sparse(),
        "effects_mask_dense.html": _mask_dense(),
        "effects_blur_sparse.html": _page(_tiles("blur")),
        "effects_blur_dense.html": _blur_dense(),
        "effects_shadow_sparse.html": _page(_tiles("shadow")),
        "effects_color_sparse.html": _page(_tiles("color")),
        "effects_mixed_nested.html": _mixed_nested(),
    }
