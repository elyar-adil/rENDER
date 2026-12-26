"""Independent generic controls plus the exact earlier valid neutral mask hotspot."""
import re

from effects_fixtures import _mask_png, fixture_pages as effects_pages


def page(body: str, css: str = "") -> bytes:
    return ("<!doctype html><meta charset='utf-8'><style>"
            "*{box-sizing:border-box}html,body{margin:0}body{background:#e6edf2}"
            ".stage{position:relative;width:100%;height:970px;overflow:hidden}"
            ".dense{position:absolute;left:18px;top:11px;width:94%;height:620px;background:#456f92}"
            ".panel{position:absolute;width:166px;height:109px;overflow:hidden;"
            "opacity:.84;transform:translate(.5px,1.25px) rotate(-5deg)}"
            ".tile{position:absolute;width:64px;height:47px;border-radius:6px;background:#267ca9}"
            + css + "</style><div class='stage'>" + body + "</div>").encode("utf-8")


def dense(effect: str) -> bytes:
    return page(
        f"<div class='dense' style='filter:{effect}'>"
        "<i style='position:absolute;left:20px;top:20px;width:51%;height:52%;background:#d08b5c'></i>"
        "<i style='position:absolute;right:32px;top:75px;width:35%;height:70%;background:#3da582;opacity:.81'></i>"
        "<i style='position:absolute;left:18%;bottom:22px;width:39%;height:21%;background:#ba6b91'></i>"
        "</div>"
    )


def mixed() -> bytes:
    tags = []
    for i in range(12):
        x, y = -9 + (i % 4)*225, 18 + (i // 4)*177
        effect = ("brightness(.83) blur(2px) saturate(1.3) "
                  "drop-shadow(-4px 3px 1.5px #273b6ab8) grayscale(.4)")
        mask = ";mask-image:linear-gradient(29deg,transparent,#000 37%,#000 72%,transparent);mask-repeat:repeat;mask-size:53.5px 34.25px" if i % 2 == 0 else ""
        tags.append(f"<div class='panel' style='left:{x}px;top:{y}px'>"
                    f"<div class='tile' style='left:15px;top:14px;filter:{effect}{mask}'></div>"
                    "<div class='tile' style='left:137px;top:72px;background:#b77382;"
                    "filter:grayscale(.28) drop-shadow(6px -5px 2px #36517d99) brightness(1.17)'></div></div>")
    tags.append("<div class='tile' style='left:-22px;top:568px;filter:brightness(1.2) blur(3px) saturate(1.4)'></div>")
    return page("".join(tags))



def dense_mask(mask_image: str) -> bytes:
    # Near-full opaque painted area; no hidden sparse content. The raster
    # source is an independently authored local 8x8 alpha ramp.
    return page(
        f"<div class='dense' style='mask-image:{mask_image};"
        "mask-size:137.5px 95.25px;mask-repeat:repeat;mask-position:3.5px 2.25px'>"
        "<i style='position:absolute;left:20px;top:20px;width:51%;height:52%;background:#d08b5c'></i>"
        "<i style='position:absolute;right:32px;top:75px;width:35%;height:70%;background:#3da582'></i>"
        "</div>"
    )

def fixture_pages() -> dict[str, bytes]:
    previous = effects_pages()
    malformed = previous["effects_mask_sparse.html"]
    # Keep the exact historical malformed control, and provide a separate
    # equally authored valid one. A quoted CSS URL inside the single-quoted
    # HTML style attribute caused the historical HTML tokenizer errors.
    valid, replacements = re.subn(
        rb"url\('((?:data:image/png;base64,)[A-Za-z0-9+/=]+)'\)",
        rb"url(\1)",
        malformed,
    )
    assert replacements == 4
    return {
        "effects_mask_sparse_valid": valid,
        "effects_blur_sparse": previous["effects_blur_sparse.html"],
        "effects_blur_dense": previous["effects_blur_dense.html"],
        "effects_shadow_sparse": previous["effects_shadow_sparse.html"],
        "effects_mixed_nested": previous["effects_mixed_nested.html"],
        "color_mixed_spatial": mixed(),
        "effects_opacity_control": previous["effects_opacity_control.html"],
        "effects_mask_sparse": malformed,
        "effects_mask_dense": previous["effects_mask_dense.html"],
        "effects_color_sparse": previous["effects_color_sparse.html"],
        "mask_dense_raster": dense_mask(f"url({_mask_png()})"),
        "mask_dense_opaque": dense_mask("linear-gradient(31deg,#000,#000)"),
    }
