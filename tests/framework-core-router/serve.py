#!/usr/bin/env python3
"""Only loopback, known offline fixture resources; no external proxy or auth."""
import argparse,json,pathlib,re
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from urllib.parse import urlsplit,parse_qs
P=pathlib.Path(__file__).resolve().parent/'web'
class Handler(BaseHTTPRequestHandler):
 def do_GET(self):
  url=urlsplit(self.path);path=url.path
  if path=='/api/items.json':return self.reply(200,'application/json',json.dumps({'items':['Mercury','Venus','Earth']}).encode())
  if path=='/events/':return self.reply(200,'text/html',(P/'events.html').read_bytes())
  if path=='/observe.js':return self.reply(200,'text/javascript',(P/'observe.js').read_bytes())
  if path=='/app.css':return self.reply(200,'text/css',(P/'app.css').read_bytes())
  if m:=re.fullmatch(r'/assets/((?:react|vue)-(?:core|router)\.js)',path):return self.reply(200,'text/javascript',(P/'assets'/m[1]).read_bytes())
  if m:=re.fullmatch(r'/(react|vue)/(core/?|router(?:/.*)?)',path):
   framework=m[1]; kind='core' if m[2].startswith('core') else 'router'; obs='<script src="/observe.js"></script>' if parse_qs(url.query).get('observe')==['1'] else '';body=f'<!doctype html><html><head><meta charset="utf-8"><title>{framework} {kind} fixture</title><meta name="viewport" content="width=device-width, initial-scale=1"><link rel="stylesheet" href="/app.css">{obs}</head><body><div id="app"></div><script type="module" src="/assets/{framework}-{kind}.js"></script></body></html>'.encode();return self.reply(200,'text/html',body)
  if path=='/favicon.ico':return self.reply(204,'image/x-icon',b'')
  self.reply(404,'text/plain',b'not found')
 def reply(self,status,content_type,body):
  self.send_response(status);self.send_header('Content-Type',content_type);self.send_header('Content-Length',str(len(body)));self.send_header('Cache-Control','no-store');self.end_headers();self.wfile.write(body)
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--port',type=int,default=0);a=p.parse_args();s=ThreadingHTTPServer(('127.0.0.1',a.port),Handler);print('PORT',s.server_port,flush=True);s.serve_forever()
