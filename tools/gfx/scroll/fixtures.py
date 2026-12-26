"""Independently authored neutral scroll/UI fixtures; no external resources."""
import base64
import struct
import zlib


def png_bytes():
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag+data) & 0xffffffff)
    raw = b"".join(bytes([0]) + b"".join(bytes((32+x*11, 48+y*9, 150, 255)) for x in range(16)) for y in range(16))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 16,16,8,6,0,0,0)) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")


CSS = """
*{box-sizing:border-box}html,body{margin:0;padding:0;background:#f3f5f8;color:#20304b;font:14px sans-serif}
main{position:relative;min-height:1550px;padding-top:100px}
#fixed{position:fixed;top:0;left:0;width:100%;height:48px;background:rgb(18,81,156);z-index:20}
#fixed-button{position:absolute;left:12px;top:7px;width:92px;height:32px;border:0;background:rgb(216,226,242);color:#20304b}
#sticky{position:sticky;top:48px;height:32px;background:rgb(30,163,94);z-index:5}
#sticky-button{width:120px;height:28px;margin:2px 12px;border:0;background:rgb(191,235,207)}
.row{height:84px;margin:8px 18px;padding:12px}
#nest{margin:12px 40px;width:300px;height:150px;overflow-y:auto;background:#eee}
.nested-row{height:60px;width:280px}
#probe-record{display:none}
"""


def body_rows():
    colors = ["#cf6b6b", "#709fc7", "#91c5a0", "#c8a071", "#829ccb"]
    return "".join(f"<article class='row' id='row{i}' style='background:{colors[i%len(colors)]}'>Neutral row {i}</article>" for i in range(16))


def doc(body, css="", script=""):
    return ("<!doctype html><html><head><meta charset='utf-8'><style>"+CSS+css+
            "</style></head><body>"+body+"<div id='probe-record'></div>"+
            ("<script>"+script+"</script>" if script else "")+"</body></html>").encode()


def fixed_body(extra=""):
    return ("<header id='fixed'><button id='fixed-button'>Fixed</button></header>"
            "<main><section id='feed'><div style='height:40px'></div>"
            "<header id='sticky'><button id='sticky-button'>Sticky</button></header>"
            +extra+body_rows()+"</section></main>")


def nested_body():
    return ("<main><div id='nest'><div class='nested-row' id='nested-red' style='background:rgb(200,25,25)'></div>"
            "<div class='nested-row' id='nested-green' style='background:rgb(25,180,50)'></div>"
            "<div class='nested-row' id='nested-blue' style='background:rgb(35,65,210)'></div>"
            "<div class='nested-row' id='nested-yellow' style='background:rgb(230,200,25)'></div>"
            "<div class='nested-row' id='nested-purple' style='background:rgb(140,60,170)'></div></div>"
            +body_rows()+"</main>")


ROOT_SCRIPT = """
(function(){
var r=document.getElementById('probe-record'), button=document.getElementById('fixed-button');
button.addEventListener('click',function(){r.setAttribute('data-clicked','yes');});
window.scrollTo(0, TARGET);
setTimeout(function(){
try {
 r.setAttribute('data-root-y',String(window.scrollY));
 r.setAttribute('data-fixed-top',String(document.getElementById('fixed').getBoundingClientRect().top));
 r.setAttribute('data-sticky-top',String(document.getElementById('sticky').getBoundingClientRect().top));
 var hit=document.elementFromPoint(20,20);
 r.setAttribute('data-root-hit',hit ? hit.id : 'none');
 if(hit && typeof hit.click==='function') hit.click();
} catch(e) {r.setAttribute('data-probe-error',String(e));}
r.setAttribute('data-finished','yes');
},100);
})();
"""
NEST_SCRIPT = """
(function(){
var r=document.getElementById('probe-record'), n=document.getElementById('nest');
n.scrollTop=TARGET;
setTimeout(function(){
try{
 r.setAttribute('data-nested-top',String(n.scrollTop));
 r.setAttribute('data-root-y',String(window.scrollY));
 r.setAttribute('data-blue-top',String(document.getElementById('nested-blue').getBoundingClientRect().top));
 var hit=document.elementFromPoint(50,130);
 r.setAttribute('data-nested-hit',hit ? hit.id : 'none');
} catch(e){r.setAttribute('data-probe-error',String(e));}
r.setAttribute('data-finished','yes');
},100);
})();
"""


def fixture_pages():
    inline_png="data:image/png;base64,"+base64.b64encode(png_bytes()).decode()
    mixed_extra=("<div id='mixed' style='position:relative;margin:10px 18px;height:390px;border-radius:18px;overflow:hidden;"
                 "background:linear-gradient(37deg,rgba(26,115,180,.55),#cadff1)'>"
                 f"<img id='authored-image' src='{inline_png}' width='180' height='180' style='position:absolute;left:22px;top:24px'>"
                 "<div style='position:absolute;left:210px;top:30px;width:230px;height:280px;opacity:.72;"
                 "transform:translate(.5px,1.25px);background:linear-gradient(90deg,#2e6fbf,#9cd5a0)'></div></div>")
    return {
        "root_fixed_sticky":doc(fixed_body()),
        "root_mixed_image":doc(fixed_body(mixed_extra)),
        "root_nested_static":doc(nested_body()),
        "script_root_top":doc(fixed_body(),script=ROOT_SCRIPT.replace("TARGET","0")),
        "script_root_scroll":doc(fixed_body(),script=ROOT_SCRIPT.replace("TARGET","200")),
        "script_nested_top":doc(nested_body(),script=NEST_SCRIPT.replace("TARGET","0")),
        "script_nested_scroll":doc(nested_body(),script=NEST_SCRIPT.replace("TARGET","120")),
    }
