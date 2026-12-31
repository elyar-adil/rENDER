"""Tests of the audit adapter, and optional real engine fixtures."""
import json
import os
from pathlib import Path
import tempfile
import unittest
from urllib.request import ProxyHandler, build_opener
from urllib.error import HTTPError

from PIL import Image
import browser_reftest as browser


class BrowserAudit(unittest.TestCase):
    def test_exact_and_fuzzy_channel_count(self):
        a=Image.new("RGB",(2,2),(255,255,255))
        b=a.copy()
        b.putpixel((0,0),(255,255,254))
        b.putpixel((1,1),(250,255,255))
        self.assertEqual(browser.compare_pixels(a,b),(5,2))
        self.assertTrue(browser.equality((5,2),[[0,5],[1,2]]))
        self.assertFalse(browser.equality((0,0),[[0,5],[1,2]]))
        self.assertFalse(browser.equality((5,2),[[0,4],[0,2]]))
        self.assertEqual(browser.compare_pixels(a,a),(0,0))

    def test_metadata_reference_specific_fuzzy_and_paths(self):
        src="css/a.html"
        refs=[["/css/a-ref.html","=="],["/css/no.html?x=1","!="]]
        meta={"fuzzy":[[None,[[0,1],[0,20]]],[["/"+src,refs[1][0],"!="],[[2,10],[3,99]]]]}
        result,why=browser.metadata("reftest",src,"/"+src,[None,refs,meta])
        self.assertIsNone(why)
        self.assertEqual(result["references"][0]["fuzzy"],[[0,1],[0,20]])
        self.assertEqual(result["references"][1]["fuzzy"],[[2,10],[3,99]])
        for url in ["/../p.html","/a/%2e%2e/p.html","/a/%2fp.html","http://example.test/a.html",
                    "/a/.git/a.html","/a.sub.html","/a.html?pipe=header(x,y)","/a.xhtml"]:
            self.assertFalse(browser.supported_document(url),url)
        self.assertTrue(browser.supported_document("/a.html?x=3#a"))
        self.assertIsNone(browser.metadata("reftest",src,"/"+src,[None,refs,{"testdriver":True}])[0])

    def test_proxy_denies_other_origins_and_paths(self):
        import http.client
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/"test.html").write_text("<!doctype html><p>static</p>")
            with browser.server(root) as host:
                def request(url):
                    c=http.client.HTTPConnection("127.0.0.1",host.server_port,timeout=2)
                    c.request("GET",url)
                    response=c.getresponse()
                    status=response.status
                    data=response.read()
                    c.close()
                    return status,data
                self.assertEqual(request(host.origin+"/test.html"),(200,b"<!doctype html><p>static</p>"))
                self.assertEqual(request("http://example.test/test.html")[0],403)
                self.assertEqual(request(host.origin+"/%2e%2e/test.html")[0],400)
                (root/"test.html.headers").write_text("X-Test: real")
                self.assertEqual(request(host.origin+"/test.html")[0],200)
                self.assertEqual(browser.static_headers(root/"test.html",root),[("X-Test","real")])
                (root/"__dir__.headers").write_text("Content-Type: text/html; charset=utf-8")
                self.assertEqual(browser.static_headers(root/"test.html",root),
                                 [("Content-Type","text/html; charset=utf-8"),("X-Test","real")])
                (root/"test.html.sub.headers").write_text("X-Test: {{domains[www]}}")
                self.assertEqual(request(host.origin+"/test.html")[0],501)

    def test_aggregator_rejects_fake_match(self):
        original={"browser":{"references":[{"url":"/ref.html","relation":"==","fuzzy":[[0,0],[0,0]]}]}}
        proof={"ready_state":"complete","timed_out":False,"dom_elements":3,"requests":1,"bad_requests":[],
               "exit_status":0,"pixel_sha256":"0"*64,"css_errors":0,"scripts_failed":0,"scripts_threw":0,
               "images_failed":0,"font_failures":0,
               "reftest_evidence":{"waiting":False,"diagnostics":0,"document_errors":0,"blocked_file_fonts":0}}
        cmp=dict(original["browser"]["references"][0],actual=[0,0],equal=True,health=dict(proof))
        evidence={"test":proof,"comparisons":[cmp],"viewport":[800,600],"pass_evidence":"full"}
        browser.validate_pass(original,evidence)
        cmp["actual"]=[1,2]
        with self.assertRaises(ValueError):browser.validate_pass(original,evidence)
        cmp["actual"]=[0,0]
        cmp["health"]["scripts_threw"]=1
        with self.assertRaises(ValueError):browser.validate_pass(original,evidence)
        cmp["health"]["scripts_threw"]=0
        evidence["comparisons"]=[]
        with self.assertRaises(ValueError):browser.validate_pass(original,evidence)


@unittest.skipUnless(os.environ.get("RENDER_WPT_REAL_BROWSER"),"optional compiled browser")
class RealBrowser(unittest.TestCase):
    def test_real_proxy_script_font_reference_and_checkpoint(self):
        engine=os.environ["RENDER_WPT_REAL_BROWSER"]
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/"shared.css").write_text("body{margin:0} #box{background:red;width:100px;height:100px}")
            (root/"change.js").write_text("""document.documentElement.addEventListener('TestRendered',function(){
                document.getElementById('box').style.backgroundColor='lime';
                document.documentElement.classList.remove('reftest-wait');
            });""")
            (root/"test.html").write_text("""<!doctype html><html class="reftest-wait"><head>
              <link rel="stylesheet" href="shared.css"><script src="change.js"></script></head>
              <body><div id="box"></div></body></html>""")
            (root/"ref.html").write_text("""<!doctype html><html><head><style>body{margin:0}
              #box{background:lime;width:100px;height:100px}</style></head><body><div id="box"></div></body></html>""")
            (root/"stuck.html").write_text("""<!doctype html><html class="reftest-wait"><head></head>
              <body style="margin:0"><div style="background:lime;width:100px;height:100px"></div></body></html>""")
            (root/"missing.html").write_text("""<!doctype html><html><head><script src="not-there.js"></script></head>
              <body style="margin:0"><div style="background:lime;width:100px;height:100px"></div></body></html>""")
            (root/"throws.html").write_text("""<!doctype html><html><head><script>throw new Error('expected failure');</script></head>
              <body style="margin:0"><div style="background:lime;width:100px;height:100px"></div></body></html>""")
            (root/"outside.html").write_text("""<!doctype html><html><head>
              <script src="http://example.invalid/a.js"></script></head>
              <body><div>no outside</div></body></html>""")
            (root/"navigation.html").write_text("""<!doctype html><html><body><script>
               location.href='file:///not-allowed.txt';
               </script></body></html>""")
            with browser.server(root) as host:
                driver=browser.Driver(host,engine)
                row={"url":"/test.html","browser":{"references":[{"url":"/ref.html","relation":"==","fuzzy":[[0,0],[0,0]]}],"long_timeout":False}}
                result=driver.case(row,5)
                self.assertEqual(result["outcome"],"pass",result)
                browser.validate_pass(row,result["evidence"])
                self.assertTrue(result["evidence"]["test"]["reftest_evidence"]["rendered_event_dispatched"])
                self.assertEqual(result["evidence"]["comparisons"][0]["actual"],[0,0])
                self.assertGreaterEqual(result["evidence"]["test"]["requests"],3)
                # Same green pixels but no complete checkpoint or missing
                # resources must not earn a pass.
                for page,expected in [("stuck.html",("timeout","incomplete")),("missing.html",("infrastructure",)),
                                      ("throws.html",("unsupported",)),("outside.html",("unsupported",)),
                                      ("navigation.html",("incomplete","unsupported"))]:
                    row["url"]="/"+page
                    value=driver.case(row,3)
                    self.assertIn(value["outcome"],expected,value)


if __name__=="__main__":
    unittest.main()
