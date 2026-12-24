"""Policy and comparison regression tests. No public route is contacted."""
import io
import math
from email.message import Message
from pathlib import Path
import tempfile
import unittest

from public_css_prefetch import (Stop, collect, request_text, resolve_document,
                                 screen_document, style_allowed, document_allowed, validate_proxies, MAX_CSS)


class Response:
    def __init__(self, status=200, mime="text/html", body=b"", headers=()):
        self.code=status
        self.headers=Message()
        if mime:
            self.headers["Content-Type"]=mime
        for k,v in headers:
            self.headers[k]=v
        self.body=io.BytesIO(body)
        self.body_reads=0
        self.url=None

    def geturl(self): return self.url
    def __enter__(self): return self
    def __exit__(self,*a): self.body.close()
    def read1(self,n):
        self.body_reads+=1
        return self.body.read(n)


class Opener:
    def __init__(self, responses):
        self.responses=list(responses)
        self.requests=[]

    def open(self,request,timeout):
        self.requests.append((request.get_method(),request.full_url,dict(request.header_items())))
        if not self.responses:
            raise AssertionError("unexpected network request")
        response=self.responses.pop(0)
        response.url=request.full_url
        return response


class PolicyTests(unittest.TestCase):
    def test_ambient_proxy_policy_fails_closed(self):
        validate_proxies({})
        validate_proxies({"https":"http://example.invalid:8080"})
        for proxies in ({"all":"socks5://example.invalid:1080"},{"http":"http://example.invalid:8080"},
                        {"https":"socks5://example.invalid:1080"},{"https":"https://user:pass@example.invalid:8080"}):
            with self.assertRaisesRegex(Stop,"runner_proxy_policy_unsupported"):
                validate_proxies(proxies)

    def test_405_head_allows_ordinary_get_only(self):
        head=Response(405,"text/plain")
        get=Response(body=b"<html><body>Welcome</body></html>")
        opener=Opener([head,get])
        trace=[]
        url,meta,body=resolve_document("zhihu",opener,trace)
        self.assertEqual(url,"https://www.zhihu.com/")
        self.assertEqual([r[0] for r in opener.requests],["HEAD","GET"])
        self.assertEqual(head.body_reads,0)
        self.assertGreater(get.body_reads,0)
        self.assertEqual(meta["status"],200)
        self.assertIn(b"Welcome",body)
        self.assertEqual([t["status"] for t in trace],[405,200])
        for _,_,headers in opener.requests:
            self.assertFalse({"cookie","authorization","range","proxy-authorization"} & {h.lower() for h in headers})

    def test_denials_stop_before_body_or_get(self):
        for status in [401,403,407,429,451,405]:
            with self.subTest(status=status):
                head=Response(status,"text/plain",b"deny",headers=(("CF-Mitigated","challenge"),) if status==405 else ())
                opener=Opener([head])
                trace=[]
                with self.assertRaisesRegex(Stop,"access_denial"):
                    resolve_document("bilibili",opener,trace)
                self.assertEqual(len(opener.requests),1)
                self.assertEqual(head.body_reads,0)
                self.assertEqual(trace[0]["status"],status)

    def test_root_redirect_same_site_only(self):
        head=Response(302,headers=(("Location","https://bilibili.com/"),))
        opener=Opener([head,Response(),Response(body=b"<!doctype html><p>ok")])
        trace=[]
        url,_,_=resolve_document("bilibili",opener,trace)
        self.assertEqual(url,"https://bilibili.com/")
        self.assertEqual([r[0] for r in opener.requests],["HEAD","HEAD","GET"])
        self.assertEqual(head.body_reads,0)

    def test_redirects_never_follow_auth_cross_origin_or_query(self):
        for target in ("https://passport.bilibili.com/","https://bilibili.com/login",
                       "https://bilibili.com/?token=secret","https://evil.invalid/",
                       "http://www.bilibili.com/","https://bilibili.com@evil.invalid/"):
            with self.subTest(target=target):
                response=Response(302,headers=(("Location",target),))
                opener=Opener([response])
                with self.assertRaisesRegex(Stop,"unsafe_or_looping"):
                    resolve_document("bilibili",opener,[])
                self.assertEqual(len(opener.requests),1)
                self.assertEqual(response.body_reads,0)

    def test_never_consume_wrong_mime_even_after_html_head(self):
        head=Response()
        body=Response(mime="audio/mpeg",body=b"NOT-A-REAL-MEDIA-FIXTURE")
        opener=Opener([head,body])
        with self.assertRaisesRegex(Stop,"response_mime_denied"):
            resolve_document("youtube",opener,[])
        self.assertEqual(body.body_reads,0)

    def test_headers_denied_before_read(self):
        for headers,reason in [(("Content-Disposition","attachment"),"attachment"),(("Content-Encoding","gzip"),"encoding"),
                                (("Content-Length","100"),"length"),(("Content-Range","bytes 0-2/3"),"range")]:
            response=Response(mime="text/css",body=b"abc",headers=(headers,))
            with self.subTest(headers=headers), self.assertRaisesRegex(Stop,reason):
                request_text(Opener([response]),"https://www.youtube.com/s/desktop/test.css","GET","text/css",10)
            self.assertEqual(response.body_reads,0)

    def test_original_cors_is_never_fabricated(self):
        opener=Opener([Response(mime="text/css",body=b"a{}"),
                       Response(mime="text/css",body=b"b{}",headers=(("Access-Control-Allow-Origin","https://chatgpt.com"),))])
        url="https://cdn.oaistatic.com/assets/a.css"
        meta,_=request_text(opener,url,"GET","text/css",10)
        self.assertNotIn("access-control-allow-origin",meta["replay_headers"])
        meta,_=request_text(opener,url,"GET","text/css",10)
        self.assertEqual(meta["replay_headers"]["access-control-allow-origin"],"https://chatgpt.com")

    def test_body_bound_without_length(self):
        response=Response(mime="text/css",body=b"x"*11)
        with self.assertRaisesRegex(Stop,"body_over_bound"):
            request_text(Opener([response]),"https://www.youtube.com/s/desktop/test.css","GET","text/css",10)

    def test_allowlisted_exact_style_urls_only(self):
        self.assertTrue(style_allowed("chatgpt","https://cdn.oaistatic.com/assets/foo.css"))
        self.assertTrue(style_allowed("x","https://abs.twimg.com/responsive-web/client-web/foo.css"))
        for url in ("https://cdn.oaistatic.com/assets/foo.js","https://cdn.oaistatic.com/assets/foo.css?secret=1",
                    "https://cdn.oaistatic.com/assets/../foo.css","https://cdn.oaistatic.com/assets/foo%2ecss",
                    "https://evil.invalid/assets/foo.css","https://cdn.oaistatic.com@evil.invalid/assets/foo.css",
                    "file:///etc/passwd","https://cdn.oaistatic.com/api/foo.css","data:text/css,body{}"):
            self.assertFalse(style_allowed("chatgpt",url),url)
        self.assertFalse(document_allowed("chatgpt","https://chatgpt.com/auth/login"))

    def test_discovery_does_not_select_script_media_or_preload(self):
        d=screen_document("""<!doctype html><body><article>Welcome</article>
                            <link rel=stylesheet href='/assets/a.css'>
                            <link rel=preload as=script href='/assets/a.js'>
                            <script src='/assets/b.js'></script><video src='blob:example'></video>""")
        self.assertEqual(d.styles,["/assets/a.css"])
        self.assertEqual(d.counts["video"],1)
        with self.assertRaisesRegex(Stop,"meta_refresh"):
            screen_document("<meta http-equiv=refresh content='1;url=file:///example'>")
        with self.assertRaisesRegex(Stop,"access_wall"):
            screen_document("<title>Access denied</title>")

    def test_max_attempts_counts_failures_not_just_successes(self):
        html = "<body>Welcome"+''.join(f"<link rel=stylesheet href='/assets/s{i}.css'>" for i in range(MAX_CSS+6))
        opener=Opener([Response(),Response(body=html.encode())]+[Response(404,"text/plain") for _ in range(MAX_CSS)])
        with tempfile.TemporaryDirectory() as directory:
            report={}
            collect("chatgpt",Path(directory)/"chatgpt",report,opener)
            self.assertEqual(report["outcome"],"offline_bundle_ready")
            self.assertEqual(len(opener.requests),2+MAX_CSS)
            self.assertEqual(report["excluded_styles"],6)
            self.assertEqual(len(list((Path(directory)/"chatgpt").glob("*.css"))),0)


class ComparisonTests(unittest.TestCase):
    def test_exact_geometry_and_known_deltas(self):
        from public_css_compare import geometry_delta
        a={"geometry":{"/0":[0,0,100,100,1,100],"/0/0":[5,5,20,10,1,101]},"scroll_max":[0,300],"scroll_actual":100}
        b={"geometry":{"/0":[0,0,100,100,1,100],"/0/0":[12,5,20,10,2,101],"/0/1":[0,0,2,2,1,102]},
           "scroll_max":[0,290],"scroll_actual":90}
        x=geometry_delta(a,b,100,100)
        self.assertEqual(x["shared_boxes"],2)
        self.assertEqual(x["geometry_over_2px"],1)
        self.assertEqual(x["fragment_rect_count_mismatch"],1)
        self.assertEqual(x["scroll_extent_delta"],[0,10])
        self.assertEqual(x["chrome_only_boxes"],1)
        self.assertEqual(x["largest_geometry_deltas"][0]["max_delta"],7)

    def test_pixel_counts_use_real_pngs(self):
        from public_css_compare import pixel_delta
        from PIL import Image
        with tempfile.TemporaryDirectory() as directory:
            a=Path(directory)/"a.png"; b=Path(directory)/"b.png"
            im=Image.new("RGB",(2,2),"white"); im.save(a)
            im.putpixel((0,0),(0,0,0)); im.save(b)
            x=pixel_delta(a,b,2,2)
            self.assertEqual(x["different_pixels_gt8"],1)
            self.assertTrue(math.isclose(x["fraction_gt8"],0.25))
            self.assertEqual(pixel_delta(a,a,2,2)["different_pixels_gt8"],0)


if __name__ == "__main__":
    unittest.main()
