#!/usr/bin/env python3
"""Native X11 silent UHD MSE cadence and responsiveness benchmark.

Display frame IDs are decoded from real pixels, not inferred from JS timers.
Use a 1280x900 X11 display, DPR 1, a fresh browser profile and an optimized
native browser. Optional RENDER_BENCH_FIXTURE selects the *exact* original
silent synthetic AVC fragment fixture for a controlled comparison.
Set RENDER_BENCH_FPS=30 or 60 and RENDER_BENCH_SECONDS=6 or 4;
RENDER_4K_SOURCE_ONLY=1 verifies encoded IDs/dimensions without opening a browser.
"""
import ctypes as C, functools, hashlib, http.server, json, os, pathlib, re, struct, subprocess as S, sys, threading, time
from collections import Counter
from statistics import median
if len(sys.argv) != 4:
    raise SystemExit("usage: test_native_mse_uhd_cadence.py <render-browser> <output-dir> <WxH>")
binary=pathlib.Path(sys.argv[1]).resolve()
out=pathlib.Path(sys.argv[2]).resolve()
width,height=map(int,sys.argv[3].split("x"))
out.mkdir(parents=True,exist_ok=True)
fps=int(os.environ.get("RENDER_BENCH_FPS","30")); seconds=int(os.environ.get("RENDER_BENCH_SECONDS","6")); total=fps*seconds
assert fps in (30,60) and 2<seconds<=8 and total<=256
clip=out/"benchmark-silent.mp4"
# Draw a high contrast frame-ID barcode inside the *encoded* picture. White
# sync cell + 8 LSB-first binary cells. No soundtrack or audio is generated.
cell=width//20; band=height//18
filters=[f"drawbox=x=0:y=0:w={10*cell}:h={band}:color=black:t=fill",
         f"drawbox=x=0:y=0:w={cell}:h={band}:color=white:t=fill"]
for bit in range(8):
    filters.append(f"drawbox=x={(bit+1)*cell}:y=0:w={cell}:h={band}:color=white:t=fill:enable='bitand(n,{1<<bit})'")
existing=os.environ.get("RENDER_BENCH_FIXTURE")
if existing:
    clip.write_bytes(pathlib.Path(existing).read_bytes())
else:
    S.run(["ffmpeg","-nostdin","-hide_banner","-loglevel","error","-filter_threads","1","-f","lavfi","-i",f"testsrc2=size={width}x{height}:rate={fps}:duration={seconds}","-vf",",".join(filters),"-an","-c:v","libx264","-threads","2","-preset","fast","-crf",os.environ.get("RENDER_BENCH_CRF","30"),"-pix_fmt","yuv420p","-profile:v","high","-g",str(fps*2),"-bf","2","-refs",os.environ.get("RENDER_BENCH_REFS","2"),"-x264-params","b-adapt=0","-colorspace","bt709","-color_primaries","bt709","-color_trc","bt709","-color_range","tv","-movflags","+empty_moov+default_base_moof+frag_keyframe+negative_cts_offsets","-use_editlist","0","-y",str(clip)],check=True)
info=json.loads(S.check_output(["ffprobe","-v","error","-show_streams","-of","json",str(clip)],text=True)); assert len(info["streams"])==1 and info["streams"][0]["codec_type"]=="video"
stream=info["streams"][0]; assert (stream["width"],stream["height"],stream["r_frame_rate"])==(width,height,f"{fps}/1"),stream
# FFmpeg independently decodes the encoded IDs in presentation order. No audio.
raw=S.check_output(["ffmpeg","-nostdin","-v","error","-threads","1","-filter_threads","1","-i",str(clip),"-vf",f"crop={10*cell}:2:0:{band//2},scale=10:2:flags=neighbor,format=gray","-f","rawvideo","-pix_fmt","gray","-threads","1","-"])
assert len(raw)==20*total,(len(raw),total)
ids=[]
for pos in range(0,len(raw),20):
 row=raw[pos:pos+10];assert row[0]>160 and row[9]<100,row
 ids.append(sum(1<<j for j in range(8) if row[j+1]>160))
assert ids==list(range(total)),ids
(out/"fixture-source.json").write_text(json.dumps({"stream":stream,"decoded_ids":ids},indent=2))
data=clip.read_bytes()
assert len(data)<16*1024*1024,"fixture exceeds current MSE bounded media capacity"
if os.environ.get("RENDER_4K_SOURCE_ONLY")=="1":
    summary={"resolution":[width,height],"fps":fps,"frames":total,"encoded_bytes":len(data),"encoded_sha256":hashlib.sha256(data).hexdigest(),"independent_ids_verified":True,"note":"silent source verification only, not native playback"}
    (out/"source-result.json").write_text(json.dumps(summary,indent=2));print(json.dumps(summary,indent=2));raise SystemExit(0)
moofs=[]; off=0
while off<len(data):
    n,kind=struct.unpack_from(">I4s",data,off)
    assert n>=8 and off+n<=len(data)
    if kind==b"moof":moofs.append(off)
    off+=n
assert len(moofs)==(seconds+1)//2
avcc=data.index(b"avcC")+4
assert data[avcc]==1
codec="avc1."+data[avcc+1:avcc+4].hex()
(out/"init.mp4").write_bytes(data[:moofs[0]])
(out/"media.m4s").write_bytes(data[moofs[0]:])
# Keep high-resolution media out of giant script literals. The native browser
# obtains the synthetic bytes through actual local HTTP Fetch.
class LocalFixtureHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self,fmt,*args):
        pass
server=http.server.ThreadingHTTPServer(("127.0.0.1",0),functools.partial(LocalFixtureHandler,directory=str(out)))
threading.Thread(target=server.serve_forever,daemon=True).start()
fixture_url=f"http://127.0.0.1:{server.server_port}/fixture.html"
(out/"fixture.html").write_text('''<!doctype html><html><head><title>Native AVC frame cadence</title><style>
body{background:white;margin:0;padding:20px;font:18px sans-serif}video{display:block;width:640px;height:360px;background:black}button{width:120px;height:40px}#probe{position:absolute;left:700px;top:20px;width:40px;height:40px;background:red;border:0}
</style></head><body><video id="v"></video><button id="play">Play</button><button id="probe"></button><script>
var v=document.getElementById("v"), m=new MediaSource(), b, ready=false, loaded=false, media=null, initReady=false;
function reportReady(){if(initReady&&media&&!ready){ready=true;console.log("INIT_READY");}}
fetch("media.m4s").then(function(r){return r.arrayBuffer();}).then(function(buffer){media=buffer;reportReady();});
var url=URL.createObjectURL(m);
m.addEventListener("sourceopen",function(){
  b=m.addSourceBuffer('video/mp4; codecs="__CODEC__"');
  b.addEventListener("updateend",function(){
    if(!initReady){initReady=true;reportReady();}
    else if(loaded){m.endOfStream();console.log("SOURCE_EOS");}
  });
  URL.revokeObjectURL(url);
  fetch("init.mp4").then(function(r){return r.arrayBuffer();}).then(function(init){b.appendBuffer(init);});
});
v.src=url;
document.getElementById("play").addEventListener("click",function(){
  v.play().then(function(){console.log("PLAY_FULFILLED");},function(){console.log("PLAY_REJECTED");});
  loaded=true;b.appendBuffer(media);
});
document.getElementById("probe").addEventListener("click",function(e){this.style.background="lime";console.log("FOREGROUND_CLICK "+e.isTrusted);});
v.addEventListener("loadedmetadata",function(){console.log("SOURCE_GEOMETRY "+v.videoWidth+"x"+v.videoHeight);});
v.addEventListener("ended",function(e){console.log("VIDEO_END "+v.currentTime+" "+e.isTrusted);});
v.addEventListener("error",function(){console.log("VIDEO_ERROR");});
</script></body></html>'''.replace('__CODEC__',codec))
X=C.CDLL("libX11.so.6");T=C.CDLL("libXtst.so.6")
X.XOpenDisplay.argtypes=[C.c_char_p];X.XOpenDisplay.restype=C.c_void_p
d=X.XOpenDisplay(None);assert d
X.XSetInputFocus.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_ulong]
X.XFlush.argtypes=[C.c_void_p]
X.XGetImage.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_int,C.c_uint,C.c_uint,C.c_ulong,C.c_int];X.XGetImage.restype=C.c_void_p
X.XGetPixel.argtypes=[C.c_void_p,C.c_int,C.c_int];X.XGetPixel.restype=C.c_ulong
X.XDestroyImage.argtypes=[C.c_void_p];X.XDestroyImage.restype=C.c_int
T.XTestFakeMotionEvent.argtypes=[C.c_void_p,C.c_int,C.c_int,C.c_int,C.c_ulong]
T.XTestFakeButtonEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong]
def click(x,y):
    T.XTestFakeMotionEvent(d,0,x,y,0);T.XTestFakeButtonEvent(d,1,1,0);T.XTestFakeButtonEvent(d,1,0,0);X.XFlush(d)
def pixels(window,x,y,w,h,positions):
    image=X.XGetImage(d,window,x,y,w,h,0xffffffffffffffff,2)
    if not image: return None
    try:return [X.XGetPixel(image,*point)&0xffffff for point in positions]
    finally:X.XDestroyImage(image)
def white(px):
    return min((px>>16)&255,(px>>8)&255,px&255)>160
def green(px):
    return ((px>>8)&255)>160 and ((px>>16)&255)<100
def cpu(pid):
    fields=(pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")",1)[1].split())
    return (int(fields[11])+int(fields[12]))/os.sysconf("SC_CLK_TCK")
def rss(pid):
    s=pathlib.Path(f"/proc/{pid}/status").read_text()
    return int(re.search(r"VmHWM:\s+(\d+) kB",s)[1])*1024
logpath=out/"native.log"
with logpath.open("w") as logfile:
    proc=S.Popen([str(binary),fixture_url],stdout=logfile,stderr=S.STDOUT)
    try:
        for _ in range(150):
            windows=S.check_output(["xwininfo","-root","-tree"],text=True)
            m=re.search(r'(0x[0-9a-f]+) "Native AVC frame cadence[^"]*"',windows)
            if m and "INIT_READY" in logpath.read_text():break
            if proc.poll() is not None:raise AssertionError(logpath.read_text())
            time.sleep(.1)
        else:raise AssertionError("native source did not open: "+logpath.read_text())
        xid=int(m[1],16); X.XSetInputFocus(d,xid,1,0);X.XFlush(d)
        # Existing 1x native viewport is below the 96px chrome; body padding
        # is 20px. Detect the encoded top sync cell across nearby scan rows.
        # Marker offsets are measured relative to 640px displayed video width.
        rows=range(119,137,2);positions=[(16+32*i,y-119) for y in rows for i in range(10)]
        start_cpu=cpu(proc.pid);t0=time.monotonic()
        click(80,497)
        captures=[];marker_click=None;marker_seen=None;deadline=t0+120
        while time.monotonic()<deadline:
            t=time.monotonic();elapsed=t-t0
            p=pixels(xid,20,119,320,18,positions)
            decoded=None
            if p:
                codes=[]
                for i,y in enumerate(rows):
                    row=p[i*10:(i+1)*10]
                    if white(row[0]) and not white(row[9]):
                        bits=[int(white(v)) for v in row[1:9]]
                        code=sum(bit<<j for j,bit in enumerate(bits))
                        if code<total:codes.append(code)
                if codes:
                    code,count=Counter(codes).most_common(1)[0]
                    if count>=3:decoded=code
            captures.append((elapsed,decoded))
            if marker_click is None and elapsed>2.0:
                marker_click=time.monotonic()
                click(720,136)
            if marker_click is not None and marker_seen is None:
                pixel=pixels(xid,710,125,20,20,[(10,10)])
                if pixel and green(pixel[0]):marker_seen=time.monotonic()
            if f"VIDEO_END {seconds} true" in logpath.read_text():break
            if proc.poll() is not None:raise AssertionError(logpath.read_text())
            target=t+1/max(60,2*fps)
            if time.monotonic()<target:time.sleep(target-time.monotonic())
        end_time=time.monotonic();end_cpu=cpu(proc.pid);peak_rss=rss(proc.pid)
        log=logpath.read_text()
        eos=f"VIDEO_END {seconds} true" in log
        play_fulfilled="PLAY_FULFILLED" in log
        video_error="VIDEO_ERROR" in log
        valid=[(t,f) for t,f in captures if f is not None]
        # Retain every sampled ID (including duplicate frames) so irregular
        # sampler cadence can be distinguished from actual frame gaps.
        distinct=[]
        for t,f in valid:
            if not distinct or f!=distinct[-1][1]:distinct.append((t,f))
        first,last=(distinct[0],distinct[-1]) if distinct else ((0,None),(0,None))
        monotone=all(b[1]>=a[1] for a,b in zip(distinct,distinct[1:]))
        sample_intervals=[1000*(b[0]-a[0]) for a,b in zip(captures,captures[1:])]
        missing=sum(max(0,b[1]-a[1]-1) for a,b in zip(distinct,distinct[1:])) if monotone else None
        metrics={"resolution":sys.argv[3],"target_fps":fps,"duration_s":seconds,"encoded_bytes":len(data),"encoded_sha256":hashlib.sha256(data).hexdigest(),"observed_distinct_frames":len(distinct),"first_id":first[1],"last_id":last[1],"observed_id_gaps":missing,"observed_span_s":last[0]-first[0],"observed_fps":(len(distinct)-1)/max(.001,last[0]-first[0]) if len(distinct)>1 else None,"wall_eos_s":end_time-t0 if eos else None,"observed_wall_s":end_time-t0,"actual_eos":eos,"play_fulfilled":play_fulfilled,"video_error":video_error,"monotone_barcode":monotone,"actual_codec":codec,"sampler_median_ms":median(sample_intervals),"sampler_max_ms":max(sample_intervals),"sampler_intervals_gt_frame_period":sum(x>1000/fps for x in sample_intervals),"cpu_s":end_cpu-start_cpu,"cpu_percent":100*(end_cpu-start_cpu)/(end_time-t0),"peak_rss_bytes":peak_rss,"click_to_visible_marker_ms":1000*(marker_seen-marker_click) if marker_seen is not None else None}
        (out/"metrics.json").write_text(json.dumps(metrics,indent=2))
        (out/"samples.json").write_text(json.dumps(captures))
        print(json.dumps(metrics,indent=2))
        S.run(["import","-window",hex(xid),str(out/"visible-final.png")],check=False)
        assert f"SOURCE_GEOMETRY {width}x{height}" in log,log
        assert play_fulfilled and not video_error and eos and valid and monotone and marker_seen is not None,log
    finally:
        proc.terminate()
        server.shutdown()
        try:proc.wait(timeout=10)
        except S.TimeoutExpired:proc.kill();proc.wait()
