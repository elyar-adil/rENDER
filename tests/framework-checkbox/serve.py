#!/usr/bin/env python3
"""Serve only independently authored loopback test pages and exact package bundles."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit
P=Path(__file__).resolve().parent
class Handler(BaseHTTPRequestHandler):
 def do_GET(self):
  path=urlsplit(self.path).path
  if path in ('/react/','/vue/'):
   fw=path.strip('/')
   body=f'<!doctype html><html><head><meta charset="utf-8"><title>{fw} checkbox fixture</title><meta name="viewport" content="width=device-width, initial-scale=1"><link rel="stylesheet" href="/app.css"><script src="/observe.js"></script></head><body><div id="app"></div><script type="module" src="/assets/{fw}.js"></script></body></html>'.encode()
   return self.reply(200,'text/html',body)
  sources={'/visual/':('web/visual.html','text/html'),'/plain/':('web/plain.html','text/html'),'/app.css':('web/app.css','text/css'),'/observe.js':('web/observe.js','text/javascript'),'/assets/react.js':('web/assets/react.js','text/javascript'),'/assets/vue.js':('web/assets/vue.js','text/javascript')}
  if path in sources:
   file,kind=sources[path];return self.reply(200,kind,(P/file).read_bytes())
  if path=='/favicon.ico':return self.reply(204,'image/x-icon',b'')
  self.reply(404,'text/plain',b'not found')
 def reply(self,status,kind,body):
  self.send_response(status);self.send_header('Content-Type',kind);self.send_header('Content-Length',str(len(body)));self.send_header('Cache-Control','no-store');self.end_headers();self.wfile.write(body)
if __name__=='__main__':
 ap=argparse.ArgumentParser();ap.add_argument('--port',type=int,default=0);args=ap.parse_args()
 srv=ThreadingHTTPServer(('127.0.0.1',args.port),Handler);print('PORT',srv.server_port,flush=True);srv.serve_forever()
