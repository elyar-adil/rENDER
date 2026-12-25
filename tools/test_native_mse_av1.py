#!/usr/bin/env python3
"""Exercise real MSE in the native browser with a self-generated silent AV1 WebM clip."""
import base64, ctypes as C, pathlib, re, struct, subprocess as S, sys, time
from PIL import Image, ImageChops
from av1_fixture_utils import describe, clusters
binary=pathlib.Path(sys.argv[1]).resolve(); p=pathlib.Path(sys.argv[2]).resolve()
p.mkdir(parents=True,exist_ok=True)
clip=p/"mse-silent.webm"
S.run(["ffmpeg","-nostdin","-hide_banner","-loglevel","error","-f","lavfi","-i","testsrc2=size=96x64:rate=6:duration=6","-an","-c:v","libaom-av1","-threads","2","-cpu-used","8","-lag-in-frames","0","-auto-alt-ref","0","-flags","+global_header","-pix_fmt","yuv420p","-crf","25","-g","12","-cluster_time_limit","2000","-colorspace","bt709","-color_primaries","bt709","-color_trc","bt709","-color_range","tv","-y",str(clip)],check=True)
data=clip.read_bytes(); offsets=clusters(data); assert len(offsets)>=2
stream,packets,codec=describe(clip);assert len(packets)==36
first_packets=[packet for packet in packets if int(packet["pos"])<offsets[1]]
expected_first=float(first_packets[-1]["pts_time"])+1/6
expected_end=float(packets[-1]["pts_time"])+1/6
print("Actual independent WebM cluster offsets",offsets,"first end",expected_first,"EOS",expected_end)
parts=[data[:offsets[0]],data[offsets[0]:offsets[1]],data[offsets[1]:]]
encoded=[base64.b64encode(x).decode() for x in parts]
(p/"fixture.html").write_text('''<!doctype html><html><head><title>Real MSE silent AV1</title><style>
body{background:white;margin:0;padding:20px;font:20px sans-serif} video{display:block;width:384px;height:256px;background:black} button{width:150px;height:42px;margin:0 10px 0 0} #state{width:800px;height:50px}
</style></head><body><video id="v" width="384" height="256"></video><div><button id="play">First fragment</button><button id="append">Append more</button><button id="eos">End stream</button></div><p id="state">ready</p><script>
var v=document.getElementById("v"), m=new MediaSource(), b, stage=0, state=document.getElementById("state");
function bytes(x){var s=atob(x), a=new Uint8Array(s.length);for(var i=0;i<s.length;i++)a[i]=s.charCodeAt(i);return a;}
var init=bytes("'''+encoded[0]+'''"), first=bytes("'''+encoded[1]+'''"), rest=bytes("'''+encoded[2]+'''");
function report(s){state.textContent=s+" t="+v.currentTime+" ended="+v.ended;console.log(state.textContent);}
function stateOf(e){return e.type+" "+e.isTrusted+" "+(e.target===v);}
for(var name of ["loadedmetadata","loadeddata","play","playing","waiting","ended","error"])v.addEventListener(name,function(e){console.log("VIDEO "+stateOf(e)+" t="+v.currentTime);});
v.addEventListener("timeupdate",function(e){console.log("TIME "+v.currentTime+" "+e.isTrusted+" "+(e.target===v));});
var url=URL.createObjectURL(m);
m.addEventListener("sourceopen",function(e){
   console.log("SOURCEOPEN "+e.isTrusted+" "+(e.target===m));
   b=m.addSourceBuffer('video/webm; codecs="__CODEC__"');
   URL.revokeObjectURL(url);
   b.addEventListener("updatestart",function(e){console.log("START "+e.isTrusted+" "+(e.target===b)+" "+b.updating);});
   b.addEventListener("update",function(e){console.log("UPDATE "+e.isTrusted+" "+(e.target===b)+" "+b.updating);});
   b.addEventListener("error",function(e){console.log("APPEND_ERROR "+e.isTrusted);});
   b.addEventListener("updateend",function(e){
      console.log("UPDATEEND "+e.isTrusted+" "+(e.target===b)+" "+b.updating+" stage="+stage+" range="+(b.buffered.length?b.buffered.end(0):0));
      if(stage===0)report("INIT_READY");
   });
   b.appendBuffer(init);console.log("INIT_QUEUED "+b.updating);
});
m.addEventListener("sourceended",function(e){console.log("SOURCEENDED "+e.isTrusted+" "+(e.target===m)+" duration="+m.duration);});
v.src=url;
document.getElementById("play").addEventListener("click",function(){stage=1;v.play().then(function(){report("PLAY_FULFILLED");},function(){report("PLAY_REJECTED");});b.appendBuffer(first);console.log("FIRST_QUEUED "+b.updating+" range="+b.buffered.length);});
document.getElementById("append").addEventListener("click",function(){stage=2;report("APPEND_AT");console.log("STALLED_AT "+v.currentTime+" source="+m.readyState+" ended="+v.ended);b.appendBuffer(rest);console.log("REST_QUEUED "+b.updating+" range="+b.buffered.end(0));});
document.getElementById("eos").addEventListener("click",function(){m.endOfStream();report("EOS_ACTION "+m.readyState+" "+m.duration);});
</script></body></html>'''.replace('__CODEC__',codec))
X=C.CDLL("libX11.so.6");T=C.CDLL("libXtst.so.6")
X.XOpenDisplay.argtypes=[C.c_char_p];X.XOpenDisplay.restype=C.c_void_p
d=X.XOpenDisplay(None);assert d
X.XSetInputFocus.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_ulong];X.XFlush.argtypes=[C.c_void_p]
T.XTestFakeMotionEvent.argtypes=[C.c_void_p,C.c_int,C.c_int,C.c_int,C.c_ulong]
T.XTestFakeButtonEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong]
logpath=p/"native.log"
def wait_for(pattern,timeout=20):
    until=time.monotonic()+timeout
    while time.monotonic()<until:
        s=logpath.read_text(errors="replace")
        if re.search(pattern,s): return s
        time.sleep(.1)
    raise AssertionError(f"missing {pattern}: "+s)
with logpath.open("w") as log:
    browser=S.Popen([str(binary),str(p/"fixture.html")],stdout=log,stderr=S.STDOUT)
    try:
        for _ in range(100):
            windows=S.check_output(["xwininfo","-root","-tree"],text=True)
            m=re.search(r'(0x[0-9a-f]+) "Real MSE silent AV1[^"]*"',windows)
            if m:break
            time.sleep(.2)
        else: raise AssertionError(windows)
        xid=m[1];X.XSetInputFocus(d,int(xid,16),1,0);X.XFlush(d)
        wait_for(r"INIT_READY")
        def shot(name):S.run(["import","-window",xid,"-depth","8",str(p/(name+".png"))],check=True)
        def click(x,y):
            T.XTestFakeMotionEvent(d,0,x,y,0);T.XTestFakeButtonEvent(d,1,1,0);T.XTestFakeButtonEvent(d,1,0,0);X.XFlush(d)
        shot("initial")
        click(85,390);wait_for(r"PLAY_FULFILLED");time.sleep(.45);shot("play-1")
        time.sleep(.5);shot("play-2")
        time.sleep(2.3);shot("stall-1")
        time.sleep(.7);shot("stall-2")
        click(245,390);wait_for(r"UPDATEEND true true false stage=2 range=[0-9.]+");time.sleep(.7);shot("resume-1")
        time.sleep(.7);shot("resume-2")
        click(405,390);wait_for(r"SOURCEENDED true true duration=[0-9.]+")
        wait_for(r"VIDEO ended true true t=[0-9.]+",15);shot("ended")
    finally:
        browser.terminate()
        try:browser.wait(timeout=10)
        except S.TimeoutExpired:browser.kill();browser.wait()
def frame(name):return Image.open(p/(name+".png")).convert("RGB").crop((25,121,400,366))
def changed(a,b):
    diff=ImageChops.difference(frame(a),frame(b));return sum(px!=(0,0,0) for px in getattr(diff,"get_flattened_data",diff.getdata)())
pairs=[("initial","play-1"),("play-1","play-2"),("stall-1","stall-2"),("stall-2","resume-1"),("resume-1","resume-2")]
numbers=[changed(*pair) for pair in pairs]
print("Actual native changed pixels",dict(zip(pairs,numbers)))
assert numbers[0]>0 and numbers[1]>0 and numbers[2]==0 and numbers[3]>0 and numbers[4]>0,numbers
s=logpath.read_text();print(s)
assert "SOURCEOPEN true true" in s
assert s.count("START true true true")==3 and s.count("UPDATE true true false")==3
assert "UPDATEEND true true false stage=0 range=0" in s
assert abs(float(re.search(r"UPDATEEND true true false stage=1 range=([0-9.]+)",s)[1])-expected_first)<.002
assert abs(float(re.search(r"UPDATEEND true true false stage=2 range=([0-9.]+)",s)[1])-expected_end)<.002
assert "PLAY_REJECTED" not in s and "APPEND_ERROR" not in s and "VIDEO error" not in s
stall=re.search(r"STALLED_AT ([0-9.]+) source=open ended=false",s);assert stall and 0<float(stall.group(1))<=expected_first+.002
assert s.count("VIDEO playing true true")>=2 and s.count("VIDEO waiting true true")>=2
assert abs(float(re.search(r"SOURCEENDED true true duration=([0-9.]+)",s)[1])-expected_end)<.002
assert abs(float(re.search(r"VIDEO ended true true t=([0-9.]+)",s)[1])-expected_end)<.002
print("MSE native actual visible playback and stall/resume/EOS PASS")
