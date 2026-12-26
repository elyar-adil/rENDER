#!/usr/bin/env python3
"""Independent actual pinned HTMLElement.click test, exact official WPT pass required."""
import argparse,hashlib,http.server,json,pathlib,re,subprocess,threading
from html.parser import HTMLParser
a=argparse.ArgumentParser();a.add_argument('--wpt-root',required=True,type=pathlib.Path);a.add_argument('--binary',required=True,type=pathlib.Path);a.add_argument('--out',required=True,type=pathlib.Path);x=a.parse_args();W=x.wpt_root.resolve();out=x.out.resolve();out.mkdir(parents=True,exist_ok=False)
files={'uievents/interface/click-event.htm':'b45dc29063e62eafffa8690a86dfeca3eb768c48','resources/testharness.js':'c7ce4f51e1db075809f861255417c27478b2c179','resources/testharnessreport.js':'405a2d8b06f00fe8292e0e9d5b917e193cfd416c'}
for p,h in files.items():assert subprocess.check_output(['git','hash-object',str(W/p)],text=True).strip()==h
sink='''<script>setup({output:false});add_completion_callback(function(tests,status){var r=[];for(var i=0;i<tests.length;i++)r.push({name:tests[i].name,status:tests[i].status,message:tests[i].message});document.documentElement.setAttribute('data-render-wpt-results',JSON.stringify({status:status.status,tests:r}));});</script>'''
class Handler(http.server.SimpleHTTPRequestHandler):
 def __init__(self,*a,**kw):super().__init__(*a,directory=W,**kw)
 def do_GET(self):
  path=self.path.split('?',1)[0].lstrip('/')
  if path!='uievents/interface/click-event.htm':return super().do_GET()
  data=(W/path).read_text();tag='<script src="/resources/testharness.js"></script>';assert data.count(tag)==1;data=data.replace(tag,tag+sink,1).encode();self.send_response(200);self.send_header('Content-Type','text/html; charset=utf-8');self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)
 def log_message(self,*a):pass
class Parser(HTMLParser):
 result=None
 def handle_starttag(self,t,attrs):
  if t=='html' and 'data-render-wpt-results' in dict(attrs):self.result=json.loads(dict(attrs)['data-render-wpt-results'])
server=http.server.ThreadingHTTPServer(('127.0.0.1',0),Handler);threading.Thread(target=server.serve_forever,daemon=True).start()
try:
 dom=out/'dom.html';png=out/'result.png';r=subprocess.run([str(x.binary.resolve()),'--url',f'http://127.0.0.1:{server.server_port}/uievents/interface/click-event.htm','--out',str(png),'--dump-dom',str(dom),'--width','800','--height','600','--wait-ms','20000','--print-health'],text=True,capture_output=True,timeout=45);(out/'native.log').write_text(r.stdout+'\n'+r.stderr);p=Parser();p.feed(dom.read_text() if dom.exists() else '');report={'pin':'c7fdee80f3f17b4e9813964916afdfd57ace863f','files':files,'binary_sha256':hashlib.sha256(x.binary.read_bytes()).hexdigest(),'process_exit':r.returncode,'result':p.result,'scope':'official unchanged synthetic HTMLElement.click assertion; official synthetic PointerEvent click contract'};(out/'summary.json').write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report,indent=2));assert r.returncode==0 and p.result is not None and p.result['status']==0 and len(p.result['tests'])==1 and p.result['tests'][0]['name']=='synthetic click event is a PointerEvent' and p.result['tests'][0]['status']==0
finally:server.shutdown();server.server_close()
