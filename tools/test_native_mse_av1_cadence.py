#!/usr/bin/env python3
"""Native X11 silent AV1 WebM MSE cadence and responsiveness benchmark.

Display frame IDs are decoded from real pixels, not inferred from JS timers.
Use a 1280x900 X11 display, DPR 1, a fresh browser profile and an optimized
native browser. Optional RENDER_BENCH_FIXTURE selects the *exact* original
silent synthetic AV1 WebM fixture for a controlled comparison.
Set RENDER_BENCH_FPS=30 or 60 and RENDER_BENCH_SECONDS=6 or 4;
RENDER_4K_SOURCE_ONLY=1 verifies encoded IDs/dimensions without opening a browser.
"""
import ctypes as C, functools, hashlib, http.server, json, os, pathlib, re, struct, subprocess as S, sys, threading, time
from collections import Counter
from statistics import median
if len(sys.argv) != 4:
    raise SystemExit("usage: test_native_mse_av1_cadence.py <render-browser> <output-dir> <WxH>")
binary=pathlib.Path(sys.argv[1]).resolve()
out=pathlib.Path(sys.argv[2]).resolve()
width,height=map(int,sys.argv[3].split("x"))
out.mkdir(parents=True,exist_ok=True)
fps=int(os.environ.get("RENDER_BENCH_FPS","30")); seconds=int(os.environ.get("RENDER_BENCH_SECONDS","6")); total=fps*seconds
assert fps in (30,60) and 1<=seconds<=8 and total<=256
clip=out/"benchmark-silent.webm"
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
    S.run(["ffmpeg","-nostdin","-hide_banner","-loglevel","error","-filter_threads","1","-f","lavfi","-i",f"testsrc2=size={width}x{height}:rate={fps}:duration={seconds}","-vf",",".join(filters),"-an","-c:v","libaom-av1","-threads","2","-cpu-used","8","-row-mt","1","-tile-columns","2","-tile-rows","1","-g",str(fps//2),"-lag-in-frames","0","-auto-alt-ref","0","-crf","36","-flags","+global_header","-pix_fmt","yuv420p","-colorspace","bt709","-color_primaries","bt709","-color_trc","bt709","-color_range","tv","-cluster_time_limit","500","-y",str(clip)],check=True)
info=json.loads(S.check_output(["ffprobe","-v","error","-show_streams","-show_packets","-of","json",str(clip)],text=True)); assert len(info["streams"])==1 and info["streams"][0]["codec_type"]=="video"
stream=info["streams"][0]; assert stream["codec_name"]=="av1" and stream["profile"]=="Main" and stream["pix_fmt"]=="yuv420p" and stream["level"]<=13; assert (stream["width"],stream["height"],stream["r_frame_rate"])==(width,height,f"{fps}/1"),stream
# FFmpeg independently decodes the encoded IDs in presentation order. No audio.
raw=S.check_output(["ffmpeg","-nostdin","-v","error","-c:v","libaom-av1","-threads","1","-filter_threads","1","-i",str(clip),"-vf",f"crop={10*cell}:2:0:{band//2},scale=10:2:flags=neighbor,format=gray","-f","rawvideo","-pix_fmt","gray","-threads","1","-"])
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
# Parse actual EBML top-level headers; never search for Cluster magic inside compressed payload.
def vint(offset,element_id=False):
 first=data[offset]; assert first
 width=next(i for i in range(1,9) if first & (0x80>>(i-1)))
 assert not element_id or width<=4
 value=first if element_id else first & ~(0x80>>(width-1))
 for byte in data[offset+1:offset+width]:value=(value<<8)|byte
 return value,width,(not element_id and value==(1<<(7*width))-1)
def element(offset):
 ident,iw,_=vint(offset,True); n,sw,unknown=vint(offset+iw)
 payload=offset+iw+sw; return ident,payload,None if unknown else payload+n
ident,payload,end=element(0);assert ident==0x1a45dfa3 and end is not None
ident,payload,end=element(end);assert ident==0x18538067
off=payload;clusters=[]
while off<len(data):
 ident,payload,end=element(off)
 if ident==0x1f43b675:clusters.append(off)
 assert end is not None and end<=len(data)
 off=end
assert clusters
codec=f"av01.0.{stream['level']:02d}M.08"
expected_end=float(info["packets"][-1]["pts_time"])+1/fps
(out/"init.webm").write_bytes(data[:clusters[0]])
(out/"media.webm").write_bytes(data[clusters[0]:])
def natural_eos(log):
 m=re.search(r"VIDEO_END ([0-9.eE+-]+) true",log)
 return bool(m and abs(float(m.group(1))-expected_end)<.002)
# Keep high-resolution media out of giant script literals. The native browser
# obtains the synthetic bytes through actual local HTTP Fetch.
class LocalFixtureHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self,fmt,*args):
        pass
server=http.server.ThreadingHTTPServer(("127.0.0.1",0),functools.partial(LocalFixtureHandler,directory=str(out)))
threading.Thread(target=server.serve_forever,daemon=True).start()
fixture_url=f"http://127.0.0.1:{server.server_port}/fixture.html"
(out/"fixture.html").write_text('''<!doctype html><html><head><title>Native AV1 frame cadence</title><style>
body{background:white;margin:0;padding:20px;font:18px sans-serif}video{display:block;width:640px;height:360px;background:black}button{width:120px;height:40px}#probe{position:absolute;left:700px;top:20px;width:40px;height:40px;background:red;border:0}
</style></head><body><video id="v"></video><button id="play">Play</button><button id="probe"></button><script>
var v=document.getElementById("v"), m=new MediaSource(), b, ready=false, loaded=false, media=null, initReady=false;
function reportReady(){if(initReady&&media&&!ready){ready=true;console.log("INIT_READY");}}
fetch("media.webm").then(function(r){return r.arrayBuffer();}).then(function(buffer){media=buffer;reportReady();});
var url=URL.createObjectURL(m);
m.addEventListener("sourceopen",function(){
  console.log("MSE_AV1_SUPPORT "+MediaSource.isTypeSupported('video/webm; codecs="__CODEC__"'));
  b=m.addSourceBuffer('video/webm; codecs="__CODEC__"');
  b.addEventListener("updateend",function(){
    if(!initReady){initReady=true;reportReady();}
    else if(loaded){m.endOfStream();console.log("SOURCE_EOS");}
  });
  URL.revokeObjectURL(url);
  fetch("init.webm").then(function(r){return r.arrayBuffer();}).then(function(init){b.appendBuffer(init);});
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
def sample_process_tree(pid, stop, samples):
    # One short /proc sample per 100ms on a separate thread, not in the
    # display sampler. Sum of live RSS includes shared pages, not unique PSS.
    root=pathlib.Path(f"/proc/{pid}")
    def current_rss(process):
        text=(process/"status").read_text()
        return int(re.search(r"VmRSS:\s+(\d+) kB",text)[1])*1024
    while not stop.is_set():
        try:
            host=current_rss(root); children=set()
            for task in (root/"task").iterdir():
                try:children.update((task/"children").read_text().split())
                except OSError:pass
            workers=[]
            for child in sorted(children):
                path=pathlib.Path(f"/proc/{child}")
                try:
                    if not (path/"comm").read_text().strip().startswith("render-av1-work"):continue
                    workers.append({"pid":int(child),"rss_bytes":current_rss(path),"sampled_cpu_s":cpu(int(child))})
                except (OSError,TypeError,ValueError):pass
            samples.append({"monotonic":time.monotonic(),"host_rss_bytes":host,"workers":workers})
        except (OSError,TypeError,ValueError):pass
        stop.wait(.1)

logpath=out/"native.log"
with logpath.open("w") as logfile:
    proc=S.Popen([str(binary),fixture_url],stdout=logfile,stderr=S.STDOUT)
    try:
        for _ in range(150):
            windows=S.check_output(["xwininfo","-root","-tree"],text=True)
            m=re.search(r'(0x[0-9a-f]+) "Native AV1 frame cadence[^"]*"',windows)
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
        memory_samples=[];memory_stop=threading.Event()
        memory_thread=threading.Thread(target=sample_process_tree,args=(proc.pid,memory_stop,memory_samples),daemon=True)
        memory_thread.start()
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
            if marker_click is None and elapsed>min(.35,seconds/2):
                marker_click=time.monotonic()
                click(720,136)
            if marker_click is not None and marker_seen is None:
                pixel=pixels(xid,710,125,20,20,[(10,10)])
                if pixel and green(pixel[0]):marker_seen=time.monotonic()
            if natural_eos(logpath.read_text()):break
            if proc.poll() is not None:raise AssertionError(logpath.read_text())
            target=t+1/max(60,2*fps)
            if time.monotonic()<target:time.sleep(target-time.monotonic())
        end_time=time.monotonic();end_cpu=cpu(proc.pid);peak_rss=rss(proc.pid)
        memory_stop.set();memory_thread.join(timeout=1)
        log=logpath.read_text()
        eos=natural_eos(log)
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
        metrics={"resolution":sys.argv[3],"target_fps":fps,"duration_s":seconds,"encoded_bytes":len(data),"encoded_sha256":hashlib.sha256(data).hexdigest(),"observed_distinct_frames":len(distinct),"first_id":first[1],"last_id":last[1],"observed_id_gaps":missing,"observed_span_s":last[0]-first[0],"observed_fps":(len(distinct)-1)/max(.001,last[0]-first[0]) if len(distinct)>1 else None,"wall_eos_s":end_time-t0 if eos else None,"observed_wall_s":end_time-t0,"actual_eos":eos,"expected_end_seconds":expected_end,"play_fulfilled":play_fulfilled,"video_error":video_error,"monotone_barcode":monotone,"actual_codec":codec,"sampler_median_ms":median(sample_intervals),"sampler_max_ms":max(sample_intervals),"sampler_intervals_gt_frame_period":sum(x>1000/fps for x in sample_intervals),"cpu_s":end_cpu-start_cpu,"cpu_percent":100*(end_cpu-start_cpu)/(end_time-t0),"peak_rss_bytes":peak_rss,"click_to_visible_marker_ms":1000*(marker_seen-marker_click) if marker_seen is not None else None}
        if memory_samples:
            metrics["process_tree_rss_sampling"]={
                "interval_ms":100,
                "samples":len(memory_samples),
                "worker_observed":any(sample["workers"] for sample in memory_samples),
                "sampled_peak_worker_rss_bytes":max(sum(w["rss_bytes"] for w in sample["workers"]) for sample in memory_samples),
                "sampled_peak_host_plus_worker_rss_bytes":max(sample["host_rss_bytes"]+sum(w["rss_bytes"] for w in sample["workers"]) for sample in memory_samples),
                "note":"Sampled live RSS sum includes shared pages; not a hard cap or exact PSS.",
            }
        (out/"worker-memory-samples.json").write_text(json.dumps(memory_samples,indent=2))
        (out/"metrics.json").write_text(json.dumps(metrics,indent=2))
        (out/"samples.json").write_text(json.dumps(captures))
        print(json.dumps(metrics,indent=2))
        S.run(["import","-window",hex(xid),str(out/"visible-final.png")],check=False)
        assert "MSE_AV1_SUPPORT true" in log and f"SOURCE_GEOMETRY {width}x{height}" in log,log
        assert play_fulfilled and not video_error and eos and valid and monotone and marker_seen is not None,log
    finally:
        if "memory_stop" in locals():memory_stop.set();memory_thread.join(timeout=1)
        proc.terminate()
        server.shutdown()
        try:proc.wait(timeout=10)
        except S.TimeoutExpired:proc.kill();proc.wait()
