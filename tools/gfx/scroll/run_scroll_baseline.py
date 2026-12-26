"""Actual neutral scroll baseline; observations, not claimed feature passes."""
import argparse
import hashlib
import http.server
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
from html.parser import HTMLParser

from fixtures import fixture_pages

W, H = 640, 480
DPRS = (1, 1.5, 2)
OFFSETS = (0.0, 16.25, 16.5, 200.0, 600.0, 200.0, 0.0)
COLD = 3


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
            require((depth,kind,compression,filtering,interlace)==(8,6,0,0,0), "RGBA8 PNG")
        elif tag == b"IDAT":
            compressed.extend(payload)
        elif tag == b"IEND":
            break
    require(width is not None and height is not None, "PNG size")
    stride = width*4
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
                left = row[x-4] if x>=4 else 0
                above, diagonal = prior[x], prior[x-4] if x>=4 else 0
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
    return width,height,bytes(out)


def rgba_hash(pixels):
    return hashlib.sha256(pixels).hexdigest()


def diff(left,right):
    require(left[:2]==right[:2], "surface dimensions differ")
    if left[2]==right[2]:
        return 0,0,None
    w,_=left[:2]
    count=max_delta=0
    bounds=None
    for index in range(0,len(left[2]),4):
        a,b=left[2][index:index+4],right[2][index:index+4]
        if a==b:
            continue
        count+=1
        max_delta=max(max_delta,max(abs(x-y) for x,y in zip(a,b)))
        x,y=(index//4)%w,(index//4)//w
        bounds=[x,y,x,y] if bounds is None else [min(x,bounds[0]),min(y,bounds[1]),max(x,bounds[2]),max(y,bounds[3])]
    return count,max_delta,bounds


def pixel(decoded,x,y,dpr):
    w,h,raw=decoded
    px,py=int(x*dpr),int(y*dpr)
    require(0<=px<w and 0<=py<h,"sample bounds")
    at=(py*w+px)*4
    return list(raw[at:at+4])


class Record(HTMLParser):
    attrs=None
    def handle_starttag(self,tag,attrs):
        data=dict(attrs)
        if data.get("id")=="probe-record":
            self.attrs={k:v for k,v in data.items() if k.startswith("data-")}


def run(binary,url,dpr,work,name,deadline,diagnostic=False):
    env=os.environ.copy()
    for key in ("HTTP_PROXY","HTTPS_PROXY","ALL_PROXY","http_proxy","https_proxy","all_proxy",
                "RENDER_DEBUG_COMPOSITOR","RENDER_DEBUG_COMPOSITOR_SCROLL",
                "RENDER_DEBUG_COMPOSITOR_COMPARE","RENDER_DEBUG_COMPOSITOR_DUMP",
                "RENDER_RASTER_PROFILE","RENDER_STAGE_TIMING"):
        env.pop(key,None)
    env["NO_PROXY"]="127.0.0.1,localhost"
    dump=work/"dump"
    if diagnostic:
        dump.mkdir(exist_ok=True)
        env["RENDER_DEBUG_COMPOSITOR"]="1"
        env["RENDER_DEBUG_COMPOSITOR_COMPARE"]="1"
        env["RENDER_DEBUG_COMPOSITOR_DUMP"]=str(dump)
    out=work/(name+".png")
    dom=work/(name+".html")
    remain=deadline-time.monotonic()
    require(remain>0,"baseline global deadline")
    started=time.perf_counter_ns()
    result=subprocess.run([str(binary),"--url",url,"--width",str(W),"--height",str(H),
                           "--dpr",str(dpr),"--wait-ms","12000","--out",str(out),
                           "--dump-dom",str(dom),"--print-health"],capture_output=True,text=True,
                          env=env,timeout=min(90,remain),check=False)
    process_ns=time.perf_counter_ns()-started
    if result.returncode:
        print(result.stderr,flush=True)
    require(result.returncode==0,"headless exit")
    health=json.loads(result.stdout)
    require(not health["timed_out"] and health["ready_state"]=="complete","page did not settle")
    require(health["surface"]=={"width":math.ceil(W*dpr),"height":math.ceil(H*dpr)},"surface DPR")
    elapsed=health.pop("elapsed_ms")
    parser=Record()
    parser.feed(dom.read_text())
    return health,elapsed,process_ns,decode_rgba(out.read_bytes()),parser.attrs or {},result.stderr


def compare_diagnostic(stderr,dump):
    lines=[line for line in stderr.splitlines() if line.startswith("render-headless scroll-baseline ")]
    fallbacks=[line for line in stderr.splitlines() if "render-headless compositor fallback" in line]
    if not lines:
        require(fallbacks,"no compositor comparison or fallback")
        return {"retained":False,"reason":fallbacks[-1]}
    require(len(lines)>=len(OFFSETS) and len(lines)%len(OFFSETS)==0,"incomplete compositor sequence")
    sequence=lines[-len(OFFSETS):]
    rows=[]
    for index,(line,offset) in enumerate(zip(sequence,OFFSETS)):
        fields=dict(entry.split("=",1) for entry in line.split()[2:] if "=" in entry)
        require(int(fields["index"])==index and float(fields["offset_css"])==offset,"comparison offset sequence")
        composite=decode_rgba((dump/f"baseline-composite-{index}.png").read_bytes())
        full=decode_rgba((dump/f"baseline-full-{index}.png").read_bytes())
        mismatched,delta,bounds=diff(composite,full)
        require(mismatched==int(fields["mismatched_exact"]) and delta==int(fields["max_delta"]),"diagnostic exact pixel count")
        rows.append({"index":index,"offset_css":offset,"mismatched_exact":mismatched,"max_delta":delta,
                     "bounds":bounds,"composite_sha256":rgba_hash(composite[2]),"full_sha256":rgba_hash(full[2]),
                     "compositor_us":int(fields["compositor_us"]),"full_us":int(fields["full_us"]),
                     "bands_total":int(fields["bands_total"])})
    return {"retained":True,"comparison_sequences":len(lines)//len(OFFSETS),"rows":rows}


def script_record(name,dpr,health,decoded,record):
    info={"dom":record,"scripts_failed":health["scripts_failed"],"scripts_threw":health["scripts_threw"],
          "root_geometry":{g["id"]:g for g in health["geometry"] if g["id"] in {"fixed","sticky","nest","nested-blue"}}}
    if name.startswith("script_root"):
        target=0 if name.endswith("top") else 200
        info["expected"]={"data-root-y":str(target),"data-fixed-top":"0",
                          "data-root-hit":"fixed-button","data-clicked":"yes",
                          "data-sticky-top":"140" if target==0 else "48"}
        info["fixed_rgb"]=pixel(decoded,5,5,dpr)
        info["fixed_expected_rgba"]=[18,81,156,255]
        sample_y=150 if target==0 else 60
        info["sticky_rgb"]=pixel(decoded,5,sample_y,dpr)
        info["sticky_expected_rgba"]=[30,163,94,255]
    else:
        target=0 if name.endswith("top") else 120
        info["expected"]={"data-nested-top":str(target),"data-root-y":"0",
                          "data-nested-hit":"nested-red" if target==0 else "nested-blue"}
        info["nested_rgb"]=pixel(decoded,50,130,dpr)
        info["nested_expected_rgba"]=[200,25,25,255] if target==0 else [35,65,210,255]
    return info


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--headless",type=Path,required=True)
    parser.add_argument("--work-dir",type=Path,required=True)
    args=parser.parse_args()
    require(args.headless.is_absolute() and args.headless.is_file(),"absolute headless binary")
    require(args.work_dir.is_absolute() and args.work_dir.is_dir(),"absolute work directory")
    pages=fixture_pages()
    payloads={f"/{key}.html":value for key,value in pages.items()}
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body=payloads.get(self.path)
            if body is None:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type","text/html; charset=utf-8")
            self.send_header("Content-Length",str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        def log_message(self,*args):
            pass
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
    thread=threading.Thread(target=server.serve_forever,daemon=True)
    thread.start()
    deadline=time.monotonic()+720
    try:
        with tempfile.TemporaryDirectory(prefix="scroll-baseline-",dir=args.work_dir) as tmp:
            root=Path(tmp)
            for name in pages:
                for dpr in DPRS:
                    case=root/f"{name}-{dpr}"
                    case.mkdir()
                    url=f"http://127.0.0.1:{server.server_port}/{name}.html"
                    if name.startswith("script_"):
                        health,elapsed,process,decoded,record,_=run(args.headless,url,dpr,case,"script",deadline)
                        print("SCROLL_BASELINE_SCRIPT "+json.dumps({"fixture":name,"dpr":dpr,"ready_ms":elapsed,"process_ns":process,
                              "rgba_sha256":rgba_hash(decoded[2]),"health":health,"observation":script_record(name,dpr,health,decoded,record)},separators=(",",":")),flush=True)
                        continue
                    ref=None
                    for index in range(COLD):
                        health,elapsed,process,decoded,_,_=run(args.headless,url,dpr,case,f"cold-{index}",deadline)
                        current=(health,rgba_hash(decoded[2]))
                        if ref is None:
                            ref=current
                            print("SCROLL_BASELINE_HEALTH "+json.dumps({"fixture":name,"dpr":dpr,"health":health},separators=(",",":")),flush=True)
                        require(current==ref,"cold repeated baseline differs")
                        print(f"SCROLL_BASELINE_COLD fixture={name} dpr={dpr} sample={index} ready_ms={elapsed} process_ns={process} images_loaded={health['images_loaded']} rgba_sha256={current[1]}",flush=True)
                    health,_,_,decoded,_,stderr=run(args.headless,url,dpr,case,"diagnostic",deadline,True)
                    require((health,rgba_hash(decoded[2]))==ref,"diagnostic output differs from cold")
                    result=compare_diagnostic(stderr,case/"dump")
                    print("SCROLL_BASELINE_COMPARE "+json.dumps({"fixture":name,"dpr":dpr,"result":result},separators=(",",":")),flush=True)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
    print("SCROLL_BASELINE_COMPLETE 27 cold, 9 comparator cases, 12 script cases; actual observations (not feature pass counts)")


if __name__=="__main__":
    main()
