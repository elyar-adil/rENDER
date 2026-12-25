#!/usr/bin/env python3
"""Real native 4K 1:1 luma detail proof (not a throughput benchmark).
Requires authenticated X11 screen >=1280x900, DPR 1, FFmpeg, xdotool,
X11/XTest and Pillow. Generates and independently decodes silent own footage.
"""
import ctypes as C, functools, hashlib, http.server, json, os, pathlib, re, struct, subprocess as S, sys, threading, time
from PIL import Image
from av1_fixture_utils import describe, clusters
if len(sys.argv)!=3: raise SystemExit('usage: test_native_mse_av1_detail.py <render-browser> <output-dir>')
bin=pathlib.Path(sys.argv[1]).resolve();out=pathlib.Path(sys.argv[2]).resolve();out.mkdir(parents=True,exist_ok=True)
w,h=3840,2160;cx,cy=3000,1800;cw,ch=128,64;video_left=-2800;video_top=-1540;chrome_h=96;fps=2;seconds=2
screen_x=video_left+cx;screen_y=chrome_h+video_top+cy
# One-pixel luma columns at a distant coded coordinate cannot survive a 2x
# downscale/upscale. Independently verify the actual encoded pattern first.
pattern=Image.new('RGB',(cw,ch));pattern.putdata([(255,255,255) if x%2 else (0,0,0) for y in range(ch) for x in range(cw)]);pattern.save(out/'pattern.png')
clip=out/'proof-4k-silent.webm'
existing=os.environ.get('RENDER_4K_DETAIL_FIXTURE')
if existing:
 clip.write_bytes(pathlib.Path(existing).read_bytes())
else:
 S.run(['ffmpeg','-nostdin','-hide_banner','-loglevel','error','-filter_complex_threads','1','-f','lavfi','-i',f'testsrc2=size={w}x{h}:rate={fps}:duration={seconds}','-loop','1','-framerate',str(fps),'-i',str(out/'pattern.png'),'-filter_complex',f'[0:v][1:v]overlay=x={cx}:y={cy}:format=yuv420:shortest=1','-t',str(seconds),'-an','-c:v','libaom-av1','-threads','2','-cpu-used','8','-tile-columns','2','-tile-rows','1','-crf','14','-pix_fmt','yuv420p','-g','2','-lag-in-frames','0','-auto-alt-ref','0','-flags','+global_header','-colorspace','bt709','-color_primaries','bt709','-color_trc','bt709','-color_range','tv','-cluster_time_limit','1000','-y',str(clip)],check=True)
info=json.loads(S.check_output(['ffprobe','-v','error','-show_streams','-of','json',str(clip)],text=True));assert len(info['streams'])==1;stream=info['streams'][0];assert (stream['codec_type'],stream['width'],stream['height'],stream['r_frame_rate'])==('video',w,h,'2/1'),stream
raw=S.check_output(['ffmpeg','-nostdin','-v','error','-c:v','libaom-av1','-threads','1','-filter_threads','1','-i',str(clip),'-vf',f'crop={cw}:{ch}:{cx}:{cy},format=gray','-frames:v','1','-f','rawvideo','-pix_fmt','gray','-threads','1','-']);assert len(raw)==cw*ch
positions=[(x,y) for y in range(8,ch-8,4) for x in range(8,cw-8)]
encoded_score=sum((raw[y*cw+x]>180 if x%2 else raw[y*cw+x]<70) for x,y in positions)/len(positions)
assert encoded_score>.95,encoded_score
Image.frombytes('L',(cw,ch),raw).save(out/'source-checker-gray.png')
data=clip.read_bytes();assert len(data)<16*1024*1024
source_result={'encoded_sha256':hashlib.sha256(data).hexdigest(),'encoded_pattern_score':encoded_score,'resolution':[w,h],'target_fps':fps,'encoded_bytes':len(data),'note':'independent silent source verification only, not native playback'}
(out/'source-result.json').write_text(json.dumps(source_result,indent=2))
if os.environ.get('RENDER_4K_SOURCE_ONLY')=='1':print(json.dumps(source_result,indent=2));raise SystemExit(0)
offsets=clusters(data);stream,packets,codec=describe(clip);expected_end=float(packets[-1]["pts_time"])+1/fps
(out/'init.webm').write_bytes(data[:offsets[0]]);(out/'media.webm').write_bytes(data[offsets[0]:])
def natural_eos(log):
 m=re.search(r"VIDEO_END ([0-9.eE+-]+) true",log)
 return bool(m and abs(float(m.group(1))-expected_end)<.002)
class Local(http.server.SimpleHTTPRequestHandler):
 def log_message(self,*args):pass
server=http.server.ThreadingHTTPServer(('127.0.0.1',0),functools.partial(Local,directory=str(out)));threading.Thread(target=server.serve_forever,daemon=True).start()
(out/'fixture.html').write_text('''<!doctype html><html><head><title>Native AV1 4K detail proof</title><style>html,body{margin:0;padding:0;background:white}video{display:block;position:absolute;left:-2800px;top:-1540px;width:3840px;height:2160px;background:black}button{position:absolute;left:20px;top:10px;width:120px;height:40px;z-index:1}</style></head><body><video id="v"></video><button id="play">Play</button><script>
var v=document.getElementById('v'),m=new MediaSource(),b,media,initReady=false,ready=false;
function report(){if(initReady&&media&&!ready){ready=true;console.log('INIT_READY')}}
fetch('media.webm').then(r=>r.arrayBuffer()).then(x=>{media=x;report()});
var url=URL.createObjectURL(m);m.addEventListener('sourceopen',function(){b=m.addSourceBuffer('video/webm; codecs="__CODEC__"');b.addEventListener('updateend',()=>{if(!initReady){initReady=true;report()}else{m.endOfStream();console.log('SOURCE_EOS')}});URL.revokeObjectURL(url);fetch('init.webm').then(r=>r.arrayBuffer()).then(x=>b.appendBuffer(x))});v.src=url;
v.addEventListener('loadedmetadata',()=>console.log('SOURCE_GEOMETRY '+v.videoWidth+'x'+v.videoHeight));v.addEventListener('ended',e=>console.log('VIDEO_END '+v.currentTime+' '+e.isTrusted));v.addEventListener('error',()=>console.log('VIDEO_ERROR'));
document.getElementById('play').addEventListener('click',()=>{v.play().then(()=>console.log('PLAY_FULFILLED'),()=>console.log('PLAY_REJECTED'));b.appendBuffer(media)});
</script></body></html>'''.replace('__CODEC__',codec))
X=C.CDLL('libX11.so.6');T=C.CDLL('libXtst.so.6');X.XOpenDisplay.argtypes=[C.c_char_p];X.XOpenDisplay.restype=C.c_void_p;d=X.XOpenDisplay(None);assert d
X.XSetInputFocus.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_ulong];X.XFlush.argtypes=[C.c_void_p];X.XGetImage.argtypes=[C.c_void_p,C.c_ulong,C.c_int,C.c_int,C.c_uint,C.c_uint,C.c_ulong,C.c_int];X.XGetImage.restype=C.c_void_p;X.XGetPixel.argtypes=[C.c_void_p,C.c_int,C.c_int];X.XGetPixel.restype=C.c_ulong;X.XDestroyImage.argtypes=[C.c_void_p];T.XTestFakeMotionEvent.argtypes=[C.c_void_p,C.c_int,C.c_int,C.c_int,C.c_ulong];T.XTestFakeButtonEvent.argtypes=[C.c_void_p,C.c_uint,C.c_int,C.c_ulong]
def click(x,y):
 T.XTestFakeMotionEvent(d,0,x,y,0);T.XTestFakeButtonEvent(d,1,1,0);T.XTestFakeButtonEvent(d,1,0,0);X.XFlush(d)
def sample(xid):
 image=X.XGetImage(d,xid,screen_x,screen_y,cw,ch,0xffffffffffffffff,2)
 if not image:return 0,None
 try:
  vals=[X.XGetPixel(image,x,y)&0xffffff for x,y in positions]
  score=sum((min((p>>16)&255,(p>>8)&255,p&255)>160 if x%2 else max((p>>16)&255,(p>>8)&255,p&255)<100) for (x,y),p in zip(positions,vals))/len(vals)
  return score,vals
 finally:X.XDestroyImage(image)
log=out/'native.log';url=f'http://127.0.0.1:{server.server_port}/fixture.html'
with log.open('w') as f:
 proc=S.Popen([str(bin),url],stdout=f,stderr=S.STDOUT)
 try:
  for i in range(200):
   m=re.search(r'(0x[0-9a-f]+) "Native AV1 4K detail proof[^"]*"',S.check_output(['xwininfo','-root','-tree'],text=True))
   if m and 'INIT_READY' in log.read_text():break
   if proc.poll() is not None:raise AssertionError(log.read_text())
   time.sleep(.1)
  else:raise AssertionError('native source not ready: '+log.read_text())
  xid=int(m[1],16);S.run(['xdotool','windowmove',str(xid),'0','0'],check=True);S.run(['xdotool','windowsize',str(xid),'1100','740'],check=True);time.sleep(1)
  geometry=S.check_output(['xwininfo','-id',hex(xid)],text=True);(out/'window-geometry.txt').write_text(geometry)
  def field(name):return int(re.search(name+r':\s*(-?\d+)',geometry)[1])
  assert field('Width')>=1000 and field('Height')>=700,geometry
  xx=field('Absolute upper-left X');yy=field('Absolute upper-left Y');X.XSetInputFocus(d,xid,1,0);X.XFlush(d);click(xx+40,yy+chrome_h+20)
  best=0;proof=False;start=time.monotonic();deadline=start+120
  while time.monotonic()<deadline:
   score,vals=sample(xid);best=max(best,score)
   if score>.95 and not proof:
    proof=True;S.run(['import','-window',hex(xid),'-crop',f'{cw}x{ch}+{screen_x}+{screen_y}',str(out/'native-checker.png')],check=True)
    S.run(['import','-window',hex(xid),str(out/'native-full.png')],check=True)
    (out/'native-checker-samples.json').write_text(json.dumps({'positions':positions,'rgb24':vals,'score':score}))
   text=log.read_text()
   if natural_eos(text):break
   if 'VIDEO_ERROR' in text or proc.poll() is not None:raise AssertionError(text)
   time.sleep(.1)
  text=log.read_text();assert 'SOURCE_GEOMETRY 3840x2160' in text and 'PLAY_FULFILLED' in text and natural_eos(text) and proof,(best,text)
  result={'encoded_sha256':hashlib.sha256(data).hexdigest(),'encoded_pattern_score':encoded_score,'native_actual_1px_pattern_score':best,'full_css_video_size':[w,h],'source_checker_origin':[cx,cy],'native_checker_window_origin':[screen_x,screen_y],'resolution':[w,h],'actual_eos':True,'codec':codec,'target_fps':fps,'wall_s':time.monotonic()-start,'note':'1:1 distant source pixel detail via clipped full-size element, not 4K30/60 throughput'};(out/'result.json').write_text(json.dumps(result,indent=2));print(json.dumps(result,indent=2))
 finally:
  proc.terminate();server.shutdown()
  try:proc.wait(timeout=10)
  except S.TimeoutExpired:proc.kill();proc.wait()
