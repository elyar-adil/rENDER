"""Unit and actual loopback fixture checks. Never contacts public websites."""
import http.server
import importlib.util
import os
from pathlib import Path
import tempfile
import threading
import unittest

spec=importlib.util.spec_from_file_location("public_site_smoke", Path(__file__).with_name("public_site_smoke.py"))
m=importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

HTML=b"""<!doctype html><html><head><title>Fixture public shell</title>
<link rel="stylesheet" href="/external.css"><script src="/external.js"></script>
<meta http-equiv="refresh" content="0;url=/redirected"><style>@import url(/external.css)</style></head>
<body><header><h1>Fixture menu</h1><a href="/outside" onclick="fetch('/event')">Home</a></header>
<img src="/image"><video autoplay src="/media.mp4"><source src="/source"></video>
<audio autoplay src="/sound"></audio><iframe src="/frame"></iframe>
<form action="/post" method="post"><button>Search</button><input src="/input"></form>
<p style="background:url(/background)">Visible shell</p></body></html>"""


class PolicyTest(unittest.TestCase):
    def test_projection_strips_all_resource_or_execution_attributes(self):
        p=m.Projection();p.feed(HTML.decode())
        html=p.shell()
        for value in ("href=", "src=", "onclick=", "style=", "<script", "<style", "<video",
                      "<audio", "<iframe", "http-equiv", "action=", "url(", "/external",
                      "/media", "/outside", "/post"):
            self.assertNotIn(value, html)
        self.assertIn("Fixture menu", html)
        self.assertIn("Visible shell", html)
        self.assertIn('<button disabled type="button">',html)
        self.assertFalse(p.denial())

    def test_explicit_denial_is_not_a_rendered_shell(self):
        p=m.Projection();p.feed("<title>Just a moment</title><body>Verify you are human</body>")
        self.assertTrue(p.denial())

    def test_visible_login_form_is_access_wall(self):
        p=m.Projection();p.feed("<body><form action='/login'><input type='password'></form></body>")
        self.assertTrue(p.denial())

    def test_sign_in_link_is_not_itself_a_login_wall(self):
        p=m.Projection();p.feed("<body><header><a href='/login'>Sign in</a><a>Home</a></header></body>")
        self.assertFalse(p.denial())

    def test_credentialed_proxy_fails_closed(self):
        from unittest.mock import patch
        with patch.dict(os.environ,{"HTTPS_PROXY":"http://name:secret@proxy.example:80"},clear=True):
            with self.assertRaises(ValueError):
                m.child_environment(Path("/tmp/example"))

    def test_normal_runner_proxy_is_preserved_without_override(self):
        from unittest.mock import patch
        with patch.dict(os.environ,{"HTTPS_PROXY":"http://proxy.example:80","GH_TOKEN":"not-for-sites","NO_PROXY":"localhost"},clear=True):
            e=m.child_environment(Path("/tmp/example"))
            self.assertEqual(e["HTTPS_PROXY"],"http://proxy.example:80")
            self.assertEqual(e["NO_PROXY"],"localhost")
            self.assertNotIn("GH_TOKEN",e)
            self.assertNotIn("RENDER_USER_AGENT",e)


class Handler(http.server.BaseHTTPRequestHandler):
    seen=[]
    def do_HEAD(self):
        self.respond(False)
    def do_GET(self):
        self.respond(True)
    def respond(self,body):
        type(self).seen.append((self.command,self.path))
        status,content_type,payload=200,"text/html; charset=utf-8",HTML
        if self.path=="/denied":
            status,payload=403,b"Access denied"
        if self.path=="/redirect":
            self.send_response(302);self.send_header("Location","/login");self.send_header("Content-Length","0");self.end_headers();return
        if self.path=="/nonhtml":
            # Fake metadata only, no media content or audio is served.
            content_type,payload="audio/mpeg",b""
        if self.path=="/challenge":
            payload=b"<!doctype html><title>Just a moment</title><body>Verify you are human</body>"
        self.send_response(status)
        if self.path == "/challenge-header": self.send_header("cf-mitigated", "challenge")
        if self.path == "/attachment": self.send_header("Content-Disposition", "attachment")
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length",str(len(payload)))
        self.end_headers()
        if body:self.wfile.write(payload)
    def log_message(self,*args):
        pass


@unittest.skipUnless(os.environ.get("RENDER_PUBLIC_PROBE") and os.environ.get("RENDER_PUBLIC_BROWSER"),
                     "actual probe/browser paths required; CI explicitly sets them")
class ActualFixtureTest(unittest.TestCase):
    def setUp(self):
        Handler.seen=[]
        self.server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
        threading.Thread(target=self.server.serve_forever,daemon=True).start()
        self.root=tempfile.TemporaryDirectory()
        self.probe=Path(os.environ["RENDER_PUBLIC_PROBE"]).resolve()
        self.browser=Path(os.environ["RENDER_PUBLIC_BROWSER"]).resolve()
    def tearDown(self):
        self.server.shutdown();self.server.server_close();self.root.cleanup()
    def probe_route(self,path):
        return m.attempt("fixture",self.probe,self.browser,Path(self.root.name),
                         fixture=f"http://127.0.0.1:{self.server.server_port}{path}")
    def test_real_document_and_offline_browser_render_no_remote_resource_requests(self):
        result=self.probe_route("/ok")
        self.assertEqual(result["outcome"],"static_shell_rendered",result)
        self.assertEqual(Handler.seen,[("HEAD","/ok"),("GET","/ok")])
        self.assertTrue((Path(self.root.name)/result["screenshot"]).is_file())
        self.assertEqual(result["render"]["page_fetches"],0)
    def test_real_transport_respects_denied_redirect_and_nonhtml_head(self):
        for route,outcome in [("/denied","access_denied"),("/redirect","redirect_not_followed"),("/nonhtml","head_not_html"),("/challenge-header","access_denied"),("/attachment","head_not_html")]:
            with self.subTest(route=route):
                Handler.seen=[]
                result=self.probe_route(route)
                self.assertEqual(result["outcome"],outcome,result)
                self.assertEqual(Handler.seen,[("HEAD",route)])
    def test_challenge_html_never_rendered_or_followed(self):
        result=self.probe_route("/challenge")
        self.assertEqual(result["outcome"],"access_wall_stop")
        self.assertEqual(Handler.seen,[("HEAD","/challenge"),("GET","/challenge")])
        self.assertFalse(list(Path(self.root.name).glob("*.png")))


if __name__=="__main__":
    unittest.main()
