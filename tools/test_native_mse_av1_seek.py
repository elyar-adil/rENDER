#!/usr/bin/env python3
"""Actual native MSE pause, forward/backward seek, EOS and source detach.

A silent 96×64 AV1 WebM clip carries independently decoded frame identifiers.
Requires a fresh 1280×900 Linux X11 display/DPR 1, FFmpeg, ImageMagick,
X11/XTest and Python/Pillow. No external media.
"""
import base64
import ctypes as C
import pathlib
import re
import struct
import subprocess as S
import sys
import time
from PIL import Image, ImageChops
from av1_fixture_utils import describe, clusters

binary = pathlib.Path(sys.argv[1]).resolve()
p = pathlib.Path(sys.argv[2]).resolve()
p.mkdir(parents=True, exist_ok=True)
clip = p / "seek-silent.webm"
cell = 6
filters = [
    f"drawbox=x=0:y=0:w={8*cell}:h=8:color=black:t=fill",
    f"drawbox=x=0:y=0:w={cell}:h=8:color=white:t=fill",
]
for bit in range(6):
    filters.append(f"drawbox=x={(bit+1)*cell}:y=0:w={cell}:h=8:color=white:t=fill:enable='bitand(n,{1<<bit})'")
S.run([
    "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
    "-filter_threads", "1", "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=6:duration=6",
    "-vf", ",".join(filters), "-an", "-c:v", "libaom-av1", "-threads", "2",
    "-cpu-used", "8", "-lag-in-frames", "0", "-auto-alt-ref", "0", "-flags", "+global_header",
    "-pix_fmt", "yuv420p", "-crf", "25", "-g", "12", "-cluster_time_limit", "2000",
    "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv",
    "-y", str(clip),
], check=True)
# Independently verify the encoded IDs, not just the drawbox expressions.
raw = S.check_output([
    "ffmpeg", "-nostdin", "-v", "error", "-c:v", "libaom-av1", "-threads", "1", "-filter_threads", "1",
    "-i", str(clip), "-vf", f"crop={8*cell}:2:0:4,scale=8:2:flags=neighbor,format=gray",
    "-f", "rawvideo", "-pix_fmt", "gray", "-threads", "1", "-",
])
ids = []
for at in range(0, len(raw), 16):
    row = raw[at:at+8]
    assert len(row) == 8 and row[0] > 160 and row[7] < 100
    ids.append(sum(1 << i for i in range(6) if row[i+1] > 160))
assert ids == list(range(36)), ids
data = clip.read_bytes()
at = clusters(data)[0]
stream, packets, codec = describe(clip)
assert (stream["width"], stream["height"], len(packets)) == (96,64,36)
expected_end=float(packets[-1]["pts_time"])+1/6
init, media = (base64.b64encode(x).decode() for x in (data[:at], data[at:]))
(p / "fixture.html").write_text('''<!doctype html><html><head><title>Native MSE seek and detach</title><style>
body{background:white;margin:0;padding:20px;font:18px sans-serif}
video{display:block;width:384px;height:256px;background:black}
button{width:120px;height:40px;margin:0 8px 0 0}
</style></head><body><video id="v"></video>
<button id="play">Play</button><button id="pause">Pause</button><button id="far">Seek 4</button>
<button id="back">Seek .5</button><button id="detach">Detach</button>
<script>
var v=document.getElementById("v"), media=new MediaSource(), b, stage=0;
function bytes(x){var s=atob(x),a=new Uint8Array(s.length);for(var i=0;i<s.length;i++)a[i]=s.charCodeAt(i);return a;}
var init=bytes("__INIT__"), all=bytes("__MEDIA__");
for(var name of ["loadedmetadata","loadeddata","play","playing","pause","seeking","seeked","ended","error","emptied"]){
v.addEventListener(name,function(e){console.log("VIDEO "+e.type+" "+e.isTrusted+" "+(e.target===v)+" t="+v.currentTime);});}
var u=URL.createObjectURL(media);
media.addEventListener("sourceopen",function(e){
    b=media.addSourceBuffer('video/webm; codecs="__CODEC__"');URL.revokeObjectURL(u);
    b.addEventListener("updateend",function(e){
        if(stage===0){stage=1;b.appendBuffer(all);}
        else{media.endOfStream();console.log("SOURCE_READY "+e.isTrusted+" "+media.duration);}
    });
    b.appendBuffer(init);
});
media.addEventListener("sourceclose",function(e){console.log("SOURCE_CLOSE "+e.isTrusted+" "+(e.target===media));});
v.src=u;
document.getElementById("play").addEventListener("click",function(){v.play().then(function(){console.log("PLAY_OK");},function(){console.log("PLAY_REJECTED");});});
document.getElementById("pause").addEventListener("click",function(){v.pause();console.log("PAUSE_AT "+v.currentTime);});
document.getElementById("far").addEventListener("click",function(){v.currentTime=4;console.log("SEEK_ACTION 4");});
document.getElementById("back").addEventListener("click",function(){v.currentTime=.5;console.log("SEEK_ACTION .5");});
document.getElementById("detach").addEventListener("click",function(){v.src="";console.log("DETACH_ACTION");});
</script></body></html>'''.replace("__INIT__", init).replace("__MEDIA__", media).replace("__CODEC__", codec))
X, T = C.CDLL("libX11.so.6"), C.CDLL("libXtst.so.6")
X.XOpenDisplay.argtypes = [C.c_char_p]
X.XOpenDisplay.restype = C.c_void_p
d = X.XOpenDisplay(None)
assert d
X.XSetInputFocus.argtypes = [C.c_void_p, C.c_ulong, C.c_int, C.c_ulong]
X.XFlush.argtypes = [C.c_void_p]
T.XTestFakeMotionEvent.argtypes = [C.c_void_p, C.c_int, C.c_int, C.c_int, C.c_ulong]
T.XTestFakeButtonEvent.argtypes = [C.c_void_p, C.c_uint, C.c_int, C.c_ulong]
logpath = p / "native.log"

def wait_for(pattern, timeout=20):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        text = logpath.read_text(errors="replace")
        if re.search(pattern, text):
            return text
        time.sleep(.05)
    raise AssertionError(f"missing {pattern}: " + text)

def click(x):
    T.XTestFakeMotionEvent(d, 0, x, 390, 0)
    T.XTestFakeButtonEvent(d, 1, 1, 0)
    T.XTestFakeButtonEvent(d, 1, 0, 0)
    X.XFlush(d)

def video_crop(name):
    return Image.open(p / (name+".png")).convert("RGB").crop((20,116,404,372))

def frame_id(name):
    img = video_crop(name)
    row = [min(img.getpixel((12 + 24*i,16))) > 160 for i in range(8)]
    assert row[0] and not row[7], (name,row)
    return sum(1 << i for i in range(6) if row[i+1])

with logpath.open("w") as log:
    browser = S.Popen([str(binary), str(p/"fixture.html")], stdout=log, stderr=S.STDOUT)
    try:
        for _ in range(100):
            windows = S.check_output(["xwininfo","-root","-tree"], text=True)
            match = re.search(r'(0x[0-9a-f]+) "Native MSE seek and detach[^"]*"', windows)
            if match:
                break
            time.sleep(.2)
        else:
            raise AssertionError(windows)
        xid = match[1]
        X.XSetInputFocus(d, int(xid,16), 1,0)
        X.XFlush(d)
        def shot(name):
            S.run(["import","-window",xid,"-depth","8",str(p/(name+".png"))],check=True)
        wait_for(r"SOURCE_READY true [0-9.]+")
        wait_for(r"VIDEO loadeddata true true")
        click(75); wait_for(r"PLAY_OK")
        time.sleep(.55); click(203); wait_for(r"PAUSE_AT [0-9.]+")
        time.sleep(.2); shot("paused"); time.sleep(.45); shot("paused-later")
        assert ImageChops.difference(video_crop("paused"),video_crop("paused-later")).getbbox() is None
        click(331); wait_for(r"VIDEO seeked true true t=4(?:\n|$)")
        time.sleep(.2); shot("far")
        assert frame_id("far")==24,frame_id("far")
        click(459); wait_for(r"VIDEO seeked true true t=0.5(?:\n|$)")
        time.sleep(.2); shot("back"); time.sleep(.25); shot("back-later")
        assert frame_id("back")==3 and frame_id("back-later")==3
        click(75); wait_for(r"VIDEO ended true true t=[0-9.]+",25)
        time.sleep(.25); shot("ended")
        assert frame_id("ended")==35
        click(75); time.sleep(.2); click(587)
        wait_for(r"SOURCE_CLOSE true true")
        time.sleep(.4); shot("detached"); time.sleep(.4); shot("detached-later")
        assert video_crop("detached").getextrema()==((0,0),(0,0),(0,0))
        assert ImageChops.difference(video_crop("detached"),video_crop("detached-later")).getbbox() is None
    finally:
        browser.terminate()
        try:
            browser.wait(timeout=10)
        except S.TimeoutExpired:
            browser.kill(); browser.wait()
s = logpath.read_text(); print(s)
assert "PLAY_REJECTED" not in s and "VIDEO error" not in s
assert abs(float(re.search(r"SOURCE_READY true ([0-9.]+)",s)[1])-expected_end)<.002
assert abs(float(re.search(r"VIDEO ended true true t=([0-9.]+)",s)[1])-expected_end)<.002
assert "VIDEO seeking true true t=4" in s and "VIDEO seeking true true t=0.5" in s
print("Real native pause/seek/EOS/detach pixels PASS:",frame_id("far"),frame_id("back"),frame_id("ended"))
