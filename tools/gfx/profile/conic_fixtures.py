"""Independently authored neutral conic raster workloads; no captured sites."""
from __future__ import annotations


def document(body: str, css: str) -> bytes:
    cards = "".join(f"<article class='card' id='feed{i}'>Neutral panel {i}</article>" for i in range(9))
    return (
        "<!doctype html><html><head><meta charset='utf-8'><style>"
        "html,body{margin:0;background:#f8fafc;color:#20304b;font:16px sans-serif}"
        "*{box-sizing:border-box}main{position:relative;min-height:1450px}"
        ".panel{position:relative;width:100%;height:650px}"
        ".card{margin:12px 20px;padding:18px;height:96px;background:#e4edf4}"
        + css
        + "</style></head><body><main id='root'>"
        + body
        + cards
        + "</main></body></html>"
    ).encode("utf-8")


def fixture_pages() -> dict[str, bytes]:
    panel = "<section class='panel' id='gradient'></section>"
    short = document(panel, "#gradient{background:conic-gradient(#284eaf,#98d6e1 50%,#284eaf)}")
    long_stops = ",".join(
        f"rgba({(i*31+19)%256},{(i*47+59)%256},{(i*67+11)%256},1) {i*100/63:.8f}%"
        for i in range(64)
    )
    long = document(panel, "#gradient{background:conic-gradient(from 0deg," + long_stops + ")}")
    repeating = document(
        panel,
        "#gradient{background:repeating-conic-gradient(from 725deg at 37.25% 49.5%,"
        "rgba(25,100,201,.37) 0deg,rgba(211,88,31,.82) 18deg,rgba(25,100,201,.37) 33deg)}",
    )
    rounded = document(
        "<section id='outer'><div id='gradient'></div></section>",
        "#outer{position:relative;width:92%;height:650px;margin:10px;overflow:hidden;"
        "border-radius:44px;background:#b6cadf}#gradient{position:absolute;left:13.5px;"
        "top:17.25px;width:94%;height:92%;border-radius:28.5px;"
        "background:conic-gradient(from 28deg at 45% 52%,rgba(20,40,180,.5),"
        "rgba(220,150,37,.9) 45%,rgba(20,40,180,.5))}",
    )
    polygon = document(
        "<section id='outer'><div id='gradient'></div></section>",
        "#outer{position:relative;width:92%;height:650px;margin:10px;overflow:hidden;"
        "border-radius:31px}#gradient{width:100%;height:100%;"
        "clip-path:polygon(4% 0%,96% 3%,93% 91%,2% 100%);"
        "background:conic-gradient(from -15deg at 53% 42%,#304ba4,#7ecca0 50%,#304ba4)}",
    )
    control = document(
        panel + "<div id='overlay'></div>",
        "#gradient{background:#b6cadf}#overlay{position:absolute;left:12px;top:10px;"
        "width:94%;height:510px;background:rgba(45,122,200,.55)}",
    )
    return {
        "conic_short_opaque": short,
        "conic_long_stops": long,
        "conic_repeating_alpha": repeating,
        "conic_nested_rounded": rounded,
        "conic_polygon": polygon,
        "conic_no_gradient_control": control,
    }
