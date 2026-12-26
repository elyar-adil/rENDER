"""Pinned-scroll baseline. Same neutral bytes on actual headless and Chromium."""
import argparse
import base64
import socket
import urllib.request
import hashlib
import http.server
from html.parser import HTMLParser
import json
import math
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import threading
import time
import zlib
from fixtures import DPRS, OFFSETS, W, H, NODES, POINTS, fixture, nested_fixture, dynamic_fixture

def require(condition, description):
    if not condition:
        raise RuntimeError(description)


def decode_rgba(data):
    require(data[:8] == b"\x89PNG\r\n\x1a\n", "PNG signature")
    offset, compressed = 8, bytearray()
    width = height = None
    while offset + 12 <= len(data):
        size = struct.unpack_from(">I", data, offset)[0]
        tag = data[offset+4:offset+8]
        payload = data[offset+8:offset+8+size]
        crc = struct.unpack_from(">I", data, offset+8+size)[0]
        require(zlib.crc32(tag+payload) & 0xffffffff == crc, "PNG CRC")
        offset += size + 12
        if tag == b"IHDR":
            width, height, depth, kind, compression, filtering, interlace = struct.unpack(">IIBBBBB", payload)
            require(depth==8 and kind in (2,6) and (compression,filtering,interlace)==(0,0,0), "RGB/RGBA8 PNG")
        elif tag == b"IDAT":
            compressed.extend(payload)
        elif tag == b"IEND":
            break
    require(width is not None and height is not None, "PNG size")
    bpp = 4 if kind==6 else 3
    stride = width*bpp
    rows = zlib.decompress(compressed)
    require(len(rows)==height*(stride+1), "PNG scanline size")
    out = bytearray()
    prior = bytearray(stride)
    for y in range(height):
        start = y*(stride+1)
        mode = rows[start]
        row = bytearray(rows[start+1:start+1+stride])
        require(mode <= 4, "PNG filter")
        if mode:
            for x in range(stride):
                left = row[x-bpp] if x>=bpp else 0
                above, diagonal = prior[x], prior[x-bpp] if x>=bpp else 0
                if mode==1:
                    pred=left
                elif mode==2:
                    pred=above
                elif mode==3:
                    pred=(left+above)//2
                else:
                    estimate=left+above-diagonal
                    distances=(abs(estimate-left),abs(estimate-above),abs(estimate-diagonal))
                    pred=(left,above,diagonal)[distances.index(min(distances))]
                row[x]=(row[x]+pred)&255
        out.extend(row)
        prior=row
    if bpp==3:
        out=bytearray(c for i in range(0,len(out),3) for c in (*out[i:i+3],255))
    return width,height,bytes(out)



class Record(HTMLParser):
    def __init__(self):
        super().__init__()
        self.attrs = None
    def handle_starttag(self, tag, attrs):
        data = dict(attrs)
        if data.get("id") == "record":
            self.attrs = data


def records(dom, prefix):
    parser = Record()
    parser.feed(dom)
    attrs = parser.attrs or {}
    require(attrs.get("data-finished") == "yes" and "data-error" not in attrs,
            f"page probe did not complete: {attrs.get('data-error')}")
    rows = [json.loads(attrs[f"data-step-{i}"]) for i in range(prefix)]
    for i, row in enumerate(rows):
        require(row["y"] == OFFSETS[i], "actual root scroll offset")
        require(set(row["rects"]) == set(NODES), "missing measured element")
        require(len(row["hits"]) == len(POINTS), "missing hit")
        for value in row["rects"].values():
            require(len(value["bounding"]) == 4 and len(value["clients"]) == 1
                    and len(value["clients"][0]) == 4, "actual DOMRect/clientRects")
            require(all(isinstance(x, (int, float)) and math.isfinite(x)
                        for x in value["bounding"] + value["clients"][0]), "invalid rect")
    return rows


def summarize(decoded, dpr):
    w, h, raw = decoded
    require((w, h) == (math.ceil(W*dpr), math.ceil(H*dpr)), "surface DPR")
    samples = []
    for x, y in POINTS:
        i = (int(y*dpr)*w + int(x*dpr))*4
        samples.append(list(raw[i:i+4]))
    return {"width":w,"height":h,"rgba_sha256":hashlib.sha256(raw).hexdigest(),
            "samples":samples}


def render_case(binary, url, dpr, dest):
    out, dom = dest/"image.png", dest/"page.html"
    env = os.environ.copy()
    for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy",
                "RENDER_DEBUG_COMPOSITOR","RENDER_DEBUG_COMPOSITOR_SCROLL",
                "RENDER_DEBUG_COMPOSITOR_COMPARE","RENDER_DEBUG_COMPOSITOR_DUMP"):
        env.pop(key,None)
    env["NO_PROXY"]="127.0.0.1,localhost"
    result = subprocess.run([str(binary),"--url",url,"--width",str(W),"--height",str(H),
                    "--dpr",str(dpr),"--wait-ms","12000","--out",str(out),
                    "--dump-dom",str(dom),"--print-health"],capture_output=True,text=True,
                    env=env,timeout=90,check=False)
    require(result.returncode==0, result.stderr[-2000:])
    health=json.loads(result.stdout)
    require(not health["timed_out"] and health["ready_state"]=="complete", "page did not settle")
    require(health["scripts_failed"]==0 and health["scripts_threw"]==0, "page JS failure")
    return dom.read_text(), summarize(decode_rgba(out.read_bytes()),dpr),health


class Cdp:
    """Minimal bounded localhost WebSocket client for the installed Chrome."""
    def __init__(self, url):
        require(url.startswith("ws://127.0.0.1:"),"CDP loopback only")
        hostpath=url[len("ws://"):].split("/",1)
        host,port=hostpath[0].split(":")
        self.sock=socket.create_connection((host,int(port)),timeout=15)
        self.sock.settimeout(15)
        self.file=self.sock.makefile("rb")
        self.serial=0
        key=base64.b64encode(os.urandom(16)).decode()
        request=f"GET /{hostpath[1]} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        self.sock.sendall(request.encode())
        require(self.file.readline().startswith(b"HTTP/1.1 101"),"CDP upgrade rejected")
        headers={}
        for _ in range(32):
            line=self.file.readline()
            if line==b"\r\n":break
            k,v=line.decode().split(":",1);headers[k.lower()]=v.strip()
        accept=base64.b64encode(hashlib.sha1((key+"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        require(headers.get("sec-websocket-accept")==accept,"CDP WebSocket handshake")
    def exact(self,n):
        data=self.file.read(n)
        require(len(data)==n,"CDP short frame")
        return data
    def send(self,payload,opcode=1):
        mask=os.urandom(4)
        n=len(payload)
        head=bytes([0x80|opcode])
        if n<126:head+=bytes([0x80|n])
        elif n<65536:head+=bytes([0xfe])+struct.pack(">H",n)
        else:head+=bytes([0xff])+struct.pack(">Q",n)
        self.sock.sendall(head+mask+bytes(v^mask[i%4] for i,v in enumerate(payload)))
    def receive(self):
        chunks=[]
        count=0
        while True:
            a,b=self.exact(2)
            require(not b&0x80 and not a&0x70,"unexpected CDP frame flags")
            n=b&127
            if n==126:n=struct.unpack(">H",self.exact(2))[0]
            elif n==127:n=struct.unpack(">Q",self.exact(8))[0]
            require(n<=16*1024*1024,"CDP response bound")
            data=self.exact(n)
            opcode=a&15
            if opcode==9:self.send(data,10);continue
            require(opcode in (0,1),"unexpected CDP frame")
            count+=n
            require(count<=16*1024*1024,"CDP message bound")
            chunks.append(data)
            if a&0x80:return json.loads(b"".join(chunks))
    def call(self,method,params=None):
        self.serial+=1
        self.send(json.dumps({"id":self.serial,"method":method,"params":params or {}}).encode())
        for _ in range(10000):
            value=self.receive()
            if value.get("id")==self.serial:
                require("error" not in value,f"CDP {method}: {value.get('error')}")
                return value["result"]
        raise RuntimeError("CDP response missing")
    def close(self):
        self.file.close()
        self.sock.close()


class Chrome:
    def __init__(self,binary,work):
        self.profile=tempfile.TemporaryDirectory(prefix="pinned-chrome-",dir=work)
        self.proc=subprocess.Popen([str(binary),"--headless","--no-sandbox",
          "--disable-background-networking","--disable-component-update","--no-proxy-server",
          "--disable-dev-shm-usage","--disable-sync","--no-first-run",
          "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
          "--remote-debugging-address=127.0.0.1","--remote-debugging-port=0",
          "--user-data-dir="+self.profile.name,"about:blank"],
          stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        self.cdp=None
        try:
            portfile=Path(self.profile.name)/"DevToolsActivePort"
            deadline=time.monotonic()+15
            while not portfile.is_file():
                require(self.proc.poll() is None and time.monotonic()<deadline,"installed Chrome startup")
                time.sleep(.05)
            port=int(portfile.read_text().splitlines()[0])
            opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(f"http://127.0.0.1:{port}/json/list",timeout=10) as response:
                targets=json.load(response)
            page=next(x for x in targets if x["type"]=="page")
            self.cdp=Cdp(page["webSocketDebuggerUrl"])
            self.cdp.call("Page.enable")
        except BaseException:
            self.close()
            raise
    def case(self,url,dpr):
        require(url.startswith("http://127.0.0.1:"),"neutral loopback fixture only")
        c=self.cdp
        c.call("Emulation.setDeviceMetricsOverride",{"width":W,"height":H,
          "deviceScaleFactor":dpr,"mobile":False})
        c.call("Page.navigate",{"url":url})
        deadline=time.monotonic()+12
        while True:
            result=c.call("Runtime.evaluate",{"expression":
              "location.href==="+json.dumps(url)+" && document.getElementById('record')?.getAttribute('data-finished')==='yes'",
              "returnByValue":True})
            if result.get("result",{}).get("value") is True:break
            require(time.monotonic()<deadline,"Chrome page probe did not settle")
            time.sleep(.04)
        result=c.call("Runtime.evaluate",{"expression":"document.documentElement.outerHTML","returnByValue":True})
        require("exceptionDetails" not in result,"Chrome DOM evidence")
        dom=result["result"]["value"]
        image=c.call("Page.captureScreenshot",{"format":"png","fromSurface":True})
        return dom,summarize(decode_rgba(base64.b64decode(image["data"])),dpr),{"reference":"installed_chrome_cdp"}
    def close(self):
        if self.cdp is not None:self.cdp.close()
        self.proc.terminate()
        try:self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:self.proc.kill();self.proc.wait(timeout=5)
        self.profile.cleanup()


def main():
    ap=argparse.ArgumentParser()
    ap.add_argument("--mode",choices=("render","candidate","chromium"),required=True)
    ap.add_argument("--binary",type=Path,required=True)
    ap.add_argument("--work-dir",type=Path,required=True)
    args=ap.parse_args()
    require(args.binary.is_absolute() and args.binary.is_file(),"absolute browser binary")
    require(args.work_dir.is_absolute() and args.work_dir.is_dir(),"absolute work directory")
    pages={f"/pinned-{i}.html":fixture(i) for i in range(1,len(OFFSETS)+1)}
    pages["/nested.html"] = nested_fixture()
    pages["/dynamic.html"] = dynamic_fixture()
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            data=pages.get(self.path)
            if data is None:
                self.send_error(404);return
            self.send_response(200)
            self.send_header("Content-Type","text/html; charset=utf-8")
            self.send_header("Content-Length",str(len(data)))
            self.end_headers();self.wfile.write(data)
        def log_message(self,*args):pass
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    browser=None
    pinned_defects=0
    try:
        if args.mode=="chromium":
            version=subprocess.run([str(args.binary),"--version"],capture_output=True,text=True,timeout=10,check=True)
            print("PINNED_CHROMIUM_VERSION "+version.stdout.strip(),flush=True)
            browser=Chrome(args.binary,args.work_dir)
        with tempfile.TemporaryDirectory(prefix="pinned-cssom-",dir=args.work_dir) as temp:
            root=Path(temp)
            for dpr in DPRS:
                previous=[]
                for prefix in range(1,len(OFFSETS)+1):
                    name=f"/pinned-{prefix}.html"
                    dest=root/f"{dpr}-{prefix}";dest.mkdir()
                    url=f"http://127.0.0.1:{server.server_port}{name}"
                    if browser is None:
                        dom,paint,health=render_case(args.binary,url,dpr,dest)
                    else:
                        dom,paint,health=browser.case(url,dpr)
                    row=records(dom,prefix)
                    if row[-1]["rects"]["fixed"]["bounding"][1] != 0:
                        pinned_defects += 1
                    require(row[:-1]==previous,"same-page prefix changed across cold runs")
                    previous=row
                    print("PINNED_CASE "+json.dumps({"mode":args.mode,"dpr":dpr,"prefix":prefix,
                          "fixture_sha256":hashlib.sha256(pages[name]).hexdigest(),"steps":row,
                          "paint":paint,"health":health},separators=(",",":")),flush=True)
                name="/nested.html"
                dest=root/f"{dpr}-nested";dest.mkdir()
                url=f"http://127.0.0.1:{server.server_port}{name}"
                if browser is None:
                    dom,paint,health=render_case(args.binary,url,dpr,dest)
                else:
                    dom,paint,health=browser.case(url,dpr)
                parser=Record();parser.feed(dom)
                attrs=parser.attrs or {}
                require(attrs.get("data-finished")=="yes","nested observation not complete")
                before=json.loads(attrs["data-nested-before"])
                after=json.loads(attrs["data-nested-after"])
                require(before["root_y"]==after["root_y"]==0 and before["nested_y"]==0
                        and after["nested_y"]==40,"nested diagnostic offset record")
                print("PINNED_NESTED_UNSUPPORTED "+json.dumps({"mode":args.mode,"dpr":dpr,
                      "fixture_sha256":hashlib.sha256(pages[name]).hexdigest(),"before":before,
                      "after":after,"paint":paint,"health":health},separators=(",",":")),flush=True)
                name="/dynamic.html"
                dest=root/f"{dpr}-dynamic";dest.mkdir()
                url=f"http://127.0.0.1:{server.server_port}{name}"
                if browser is None:
                    dom,paint,health=render_case(args.binary,url,dpr,dest)
                else:
                    dom,paint,health=browser.case(url,dpr)
                parser=Record();parser.feed(dom)
                attrs=parser.attrs or {}
                require(attrs.get("data-finished")=="yes" and "data-error" not in attrs,"dynamic geometry not complete")
                observations={key:json.loads(attrs["data-"+key]) for key in ("before","absolute","restored","hidden")}
                if args.mode != "render":
                    require([observations[key]["top"] for key in ("before","absolute","restored","hidden")]==[0,-160,12,0],"dynamic same-turn CSSOM rect")
                    require([observations[key]["count"] for key in ("before","absolute","restored","hidden")]==[1,1,1,0],"dynamic client rect count")
                print("PINNED_DYNAMIC "+json.dumps({"mode":args.mode,"dpr":dpr,
                      "fixture_sha256":hashlib.sha256(pages[name]).hexdigest(),"observations":observations,
                      "paint":paint,"health":health},separators=(",",":")),flush=True)
    finally:
        if browser is not None:browser.close()
        server.shutdown();server.server_close();thread.join(timeout=5)
    if args.mode=="render":
        require(pinned_defects>0,"known fixed CSSOM defect not reproduced")
    else:
        require(pinned_defects==0,"candidate/reference fixed CSSOM invariant")
    print(f"PINNED_BASELINE_COMPLETE cases=18 observed_steps=63 nested_diagnostics=3 dynamic=3 fixed_defects={pinned_defects}",flush=True)


if __name__=="__main__":
    main()
