#!/usr/bin/env python3
"""Actual native 640x360 pixel readback of a single coded 3840x2160 AV1 frame.

Use the same locally generated silent one-frame WebM with each production
binary on an authenticated DPR-1 X11 display. Compare complete RGB hashes,
not frame-clock timers or only a few test colors. Requires X11, xdotool,
ImageMagick, Pillow, FFmpeg and explicit experimental AV1 opt-in.
"""
import functools
import hashlib
import http.server
import json
import pathlib
import re
import subprocess
import sys
import threading
import time
from PIL import Image
from av1_fixture_utils import clusters, describe

if len(sys.argv) != 4:
    raise SystemExit('usage: test_native_mse_av1_scaled_pixels.py BINARY ONE_FRAME_WEBM OUTPUT_DIR')
binary, source, out = (pathlib.Path(s).resolve() for s in sys.argv[1:])
out.mkdir(parents=True, exist_ok=True)
clip = source.read_bytes()
assert len(clip) < 16 * 1024 * 1024
stream, packets, codec = describe(source)
assert (stream['width'], stream['height'], len(packets)) == (3840, 2160, 1), stream
assert float(packets[0]['pts_time']) == 0
starts = clusters(clip)
(out / 'init.webm').write_bytes(clip[:starts[0]])
(out / 'media.webm').write_bytes(clip[starts[0]:])
(out / 'fixture.html').write_text('''<!doctype html><html><head><title>Native AV1 exact scaled pixel proof</title><style>
html,body{margin:0;background:white}body{padding:20px}video{display:block;width:640px;height:360px;background:black}button{width:120px;height:40px}
</style></head><body><video id="v"></video><button id="play">Play</button><script>
var v=document.getElementById('v'),m=new MediaSource(),b,media,initReady=false,ready=false;
function report(){if(initReady&&media&&!ready){ready=true;console.log('INIT_READY')}}
fetch('media.webm').then(r=>r.arrayBuffer()).then(x=>{media=x;report()});
var url=URL.createObjectURL(m);m.addEventListener('sourceopen',function(){b=m.addSourceBuffer('video/webm; codecs="__CODEC__"');b.addEventListener('updateend',()=>{if(!initReady){initReady=true;report()}else{m.endOfStream();console.log('SOURCE_EOS')}});URL.revokeObjectURL(url);fetch('init.webm').then(r=>r.arrayBuffer()).then(x=>b.appendBuffer(x))});v.src=url;
v.addEventListener('loadedmetadata',()=>console.log('SOURCE_GEOMETRY '+v.videoWidth+'x'+v.videoHeight));v.addEventListener('ended',e=>console.log('VIDEO_END '+v.currentTime+' '+e.isTrusted));v.addEventListener('error',()=>console.log('VIDEO_ERROR'));
document.getElementById('play').addEventListener('click',()=>{v.play().then(()=>console.log('PLAY_FULFILLED'),()=>console.log('PLAY_REJECTED'));b.appendBuffer(media)});
</script></body></html>'''.replace('__CODEC__', codec))


class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_args):
        pass


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Handler, directory=str(out)))
threading.Thread(target=server.serve_forever, daemon=True).start()
log = out / 'native.log'
with log.open('w') as file:
    proc = subprocess.Popen([str(binary), f'http://127.0.0.1:{server.server_port}/fixture.html'], stdout=file, stderr=subprocess.STDOUT)
    try:
        for _ in range(200):
            windows = subprocess.check_output(['xwininfo', '-root', '-tree'], text=True)
            match = re.search(r'(0x[0-9a-f]+) "Native AV1 exact scaled pixel proof[^"]*"', windows)
            if match and 'INIT_READY' in log.read_text():
                break
            assert proc.poll() is None, log.read_text()
            time.sleep(.1)
        else:
            raise AssertionError(log.read_text())
        xid = str(int(match[1], 16))
        subprocess.run(['xdotool', 'windowmove', xid, '0', '0'], check=True)
        subprocess.run(['xdotool', 'windowsize', xid, '1100', '740'], check=True)
        subprocess.run(['xdotool', 'windowfocus', xid], check=True)
        time.sleep(.4)
        subprocess.run(['xdotool', 'mousemove', '--window', xid, '80', '496', 'click', '1'], check=True)
        for _ in range(300):
            text = log.read_text()
            if re.search(r'VIDEO_END [0-9.eE+-]+ true', text):
                break
            assert 'VIDEO_ERROR' not in text and proc.poll() is None, text
            time.sleep(.05)
        else:
            raise AssertionError(log.read_text())
        assert 'SOURCE_GEOMETRY 3840x2160' in text and 'PLAY_FULFILLED' in text, text
        time.sleep(.4)
        image_path = out / 'native-640x360.png'
        subprocess.run(['import', '-window', match[1], '-crop', '640x360+20+116', str(image_path)], check=True)
        image = Image.open(image_path).convert('RGB')
        assert image.size == (640, 360), image.size
        assert len(set(image.getdata())) > 32, 'video image was blank'
        result = {
            'source_sha256': hashlib.sha256(clip).hexdigest(),
            'coded_resolution': [3840, 2160], 'display_resolution': list(image.size),
            'native_rgb_sha256': hashlib.sha256(image.tobytes()).hexdigest(),
            'actual_eos': True, 'codec': codec, 'coded_frames': 1,
        }
        (out / 'result.json').write_text(json.dumps(result, indent=2))
        print(json.dumps(result, indent=2))
    finally:
        proc.terminate()
        server.shutdown()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
