"""Embedded Test262 adapter proof and fail-closed controls."""
import copy
import hashlib
import os
from pathlib import Path
import urllib.request
import unittest
import browser_reftest as browser
import browser_test262 as embedded
import browser_testharness as harness


def case_row():
    source="infrastructure/test262/basic.js"
    url="/infrastructure/test262/basic.test262.html"
    profile,reason=embedded.metadata("test262",source,url,[None,{}])
    assert reason is None
    return dict(source=source,url=url,browser_test262=profile)


class Evidence(unittest.TestCase):
    def test_classic_only_exact_original_paths(self):
        self.assertEqual(case_row()["browser_test262"]["script"],"/infrastructure/test262/basic.js")
        for source,url in [
            ("infrastructure/test262/basic.js","/infrastructure/test262/basic.test262-module.html"),
            ("infrastructure/test262/basic.js","/infrastructure/test262/other.test262.html"),
            ("infrastructure/test262/basic.js","/infrastructure/test262/basic.test262.html?pipe=x"),
            ("some/a.js","/some/a.test262.html")]:
            self.assertIsNone(embedded.metadata("test262",source,url,[None,{}])[0])
        p,_=embedded.metadata("test262","infrastructure/test262/strict.js",
                               "/infrastructure/test262/strict.test262.strict.html",[None,{}])
        self.assertEqual(p["script"],"/infrastructure/test262/strict.test262.strict.js")
        permitted,_=embedded.metadata("test262","infrastructure/test262/basic.js",
             "/infrastructure/test262/basic.test262.html",[None,{"script_metadata":[["script","/resources/test262/compareArray.js"]]}])
        self.assertEqual(permitted["helpers"],["/resources/test262/compareArray.js"])
        for helper in ("assert.js","sta.js"):
            permitted,_=embedded.metadata("test262",case_row()["source"],case_row()["url"],
                [None,{"script_metadata":[["script","/third_party/test262/harness/"+helper]]}])
            self.assertEqual(permitted["helpers"],["/third_party/test262/harness/"+helper])
        for value in (None, [["script","https://example.com/helper.js"]], [["script","/resources/test262/../a.js"]]):
            self.assertIsNone(embedded.metadata("test262","infrastructure/test262/basic.js",
                "/infrastructure/test262/basic.test262.html",[None,{"script_metadata":value}])[0])

    def test_zero_debug_asserts_do_not_relax_ordinary_harness(self):
        result=dict(token="nonce",harnessStatus=0,numTests=1,numAsserts=0,
                    results=[dict(name="Test",status=0,message="")],
                    finalTests=[dict(name="Test",status=0,message="")])
        self.assertEqual(embedded.parent_status(result,"nonce"),"pass")
        self.assertEqual(harness.verdict(result,"nonce"),"incomplete")
        self.assertEqual(embedded.parent_status(dict(result,numTests=0),"nonce"),"incomplete")
        for status in (1,2,3):
            failure=copy.deepcopy(result)
            failure["results"][0]["status"]=failure["finalTests"][0]["status"]=status
            self.assertEqual(embedded.parent_status(failure,"nonce"),"fail")

    def test_original_native_execution_required(self):
        row=case_row(); p=row["browser_test262"]
        sourcehash="a"*64
        expected={row["url"]:p["outer"],p["child"]:"Test262WindowTestHandler"}
        scripts=list(embedded.REQUIRED_HARNESS)+[p["script"]]
        evidence=dict(exit_status=0,ready_state="complete",timed_out=False,dom_elements=5,
            bad_requests=[],finished_requests=True,scripts_failed=0,scripts_threw=0,
            testharness_evidence=dict(waiting=False,blocked_file_fonts=0),
            reporter=dict(original="b"*64,callback="c"*64),
            source_metadata=dict(source=row["source"],source_sha256=sourcehash,
                negative=None,module=False,async_test=False,only_strict=False,includes=[]),
            wrappers=[dict(path=path,handler=handler,revision=embedded.PIN,status=200,
                           source_sha256=sourcehash,wrapper_sha256="d"*64)
                      for path,handler in expected.items()],
            request_paths=scripts+list(expected)+["/resources/testharness.js","/resources/testharnessreport.js"],
            child_script_trace=[dict(status="completed",document=p["child"],script=s) for s in scripts],
            record=dict(token="nonce",harnessStatus=0,numTests=1,numAsserts=0,
                        results=[dict(name="Test",status=0,message="")],
                        finalTests=[dict(name="Test",status=0,message="")]),
            pass_evidence="full")
        embedded.validate_pass(row,evidence)
        # The original pinned manifest uses a metadata alias, but the
        # actual upstream child executes the immutable real harness path.
        with_helper=copy.deepcopy(row)
        with_helper["browser_test262"]["helpers"]=["/resources/test262/propertyHelper.js"]
        real_helper=copy.deepcopy(evidence)
        real_helper["source_metadata"]["includes"]=["propertyHelper.js"]
        path="/third_party/test262/harness/propertyHelper.js"
        real_helper["request_paths"].append(path)
        real_helper["child_script_trace"].insert(-1,dict(status="completed",document=p["child"],script=path))
        embedded.validate_pass(with_helper,real_helper)
        for key in ("manifest","request","trace","source","order"):
            bad_row=copy.deepcopy(with_helper); bad_evidence=copy.deepcopy(real_helper)
            if key=="manifest": bad_row["browser_test262"]["helpers"]=["/resources/test262/other.js"]
            if key=="request": bad_evidence["request_paths"].remove(path)
            if key=="trace": bad_evidence["child_script_trace"].pop(-2)
            if key=="source": bad_evidence["source_metadata"]["includes"]=[]
            if key=="order": bad_evidence["child_script_trace"].append(bad_evidence["child_script_trace"].pop(-2))
            with self.assertRaises(ValueError):
                embedded.validate_pass(bad_row,bad_evidence)
        neg=copy.deepcopy(evidence)
        neg["source_metadata"]["negative"]={"phase":"parse","type":"SyntaxError"}
        neg["child_script_trace"][-1].update(status="execution-error",failure_phase="parse",error_type="SyntaxError")
        embedded.validate_pass(row,neg)
        for field,value in [("failure_phase","runtime"),("error_type",None),("status","completed")]:
            incorrect=copy.deepcopy(neg)
            incorrect["child_script_trace"][-1][field]=value
            with self.assertRaises(ValueError):
                embedded.validate_pass(row,incorrect)
        for key in ("wrappers","request_paths","child_script_trace","source_metadata","record","reporter"):
            invalid=copy.deepcopy(evidence); invalid.pop(key)
            with self.assertRaises((ValueError,TypeError,AttributeError)):
                embedded.validate_pass(row,invalid)
        for mutate in (
            lambda e:e["child_script_trace"].pop(),
            lambda e:e["child_script_trace"].insert(0,e["child_script_trace"].pop()),
            lambda e:e["child_script_trace"][-1].update(document=row["url"]),
            lambda e:e["child_script_trace"][-1].update(status="execution-error"),
            lambda e:e["source_metadata"].update(negative={"phase":"parse","type":"SyntaxError"}),
            lambda e:e["wrappers"][1].update(wrapper_sha256="not a hash"),
            lambda e:e["record"]["finalTests"][0].update(status=1)):
            invalid=copy.deepcopy(evidence); mutate(invalid)
            with self.assertRaises(ValueError):
                embedded.validate_pass(row,invalid)

    def test_reject_cross_origin_or_truncated_native_trace(self):
        for invalid in (None,dict(truncated=True,records=[]),
                         dict(truncated=False,records=[dict(document="http://evil.test/doc",
                              script="http://127.0.0.1:88/t.js",status="completed")])):
            with self.assertRaises(ValueError):
                embedded.script_trace(invalid,"http://127.0.0.1:88")


@unittest.skipUnless(os.environ.get("RENDER_WPT_ROOT"),"verified original WPT required")
class OriginalWrappers(unittest.TestCase):
    def test_original_outer_inner_and_strict_script(self):
        root=Path(os.environ["RENDER_WPT_ROOT"])
        row=case_row(); source=row["source"]
        with browser.server(root,embedded.Handler) as host:
            upstream=embedded.OfficialTest262Server(root)
            host.official_window_server=upstream
            for source,url in [(source,row["url"]),("infrastructure/test262/strict.js",
                                                   "/infrastructure/test262/strict.test262.strict.html")]:
                profile,_=embedded.metadata("test262",source,url,[None,{}])
                host.test262_row=dict(source=source,url=url,browser_test262=profile)
                host.source_meta=upstream.source_metadata(source)
                self.assertEqual(host.source_meta["source_sha256"],hashlib.sha256((root/source).read_bytes()).hexdigest())
                host.test262_wrappers=[]
                routes=[url,profile["child"]]
                if profile["script"].endswith(".test262.strict.js"): routes.append(profile["script"])
                for route in routes:
                    expected=upstream.response(route,host.source_meta)
                    self.assertEqual(expected[0],200)
                    with urllib.request.urlopen(host.origin+route,timeout=10) as response:
                        self.assertEqual(response.read(),expected[2])
                    self.assertEqual(host.test262_wrappers[-1],expected[3])
                self.assertEqual(len(routes),len(host.test262_wrappers))


@unittest.skipUnless(os.environ.get("RENDER_WPT_ROOT") and os.environ.get("RENDER_WPT_REAL_BROWSER"),
                     "compiled exact native binary and pinned WPT required")
class ActualEngine(unittest.TestCase):
    def test_real_original_positive_and_failing_controls(self):
        infra="infrastructure/test262/"
        strict="third_party/test262/test/language/arguments-object/10.5-1-s"
        cases=[(infra+"basic.js","/"+infra+"basic.test262.html","pass"),
               (infra+"basic-failure.js","/"+infra+"basic-failure.test262.html","fail"),
               (infra+"async.js","/"+infra+"async.test262.html","pass"),
               (infra+"async-failure.js","/"+infra+"async-failure.test262.html","fail"),
               (strict+".js","/"+strict+".test262.strict.html","pass"),
               (infra+"strict-failure.js","/"+infra+"strict-failure.test262.strict.html","fail"),
               # The existing original parse-negative smoketest must actually
               # fail compilation with a native SyntaxError before evaluation.
               (infra+"strict.js","/"+infra+"strict.test262.html","pass")]
        with browser.server(Path(os.environ["RENDER_WPT_ROOT"]),embedded.Handler) as host:
            driver=embedded.Driver(host,os.environ["RENDER_WPT_REAL_BROWSER"])
            for source,url,expected in cases:
                profile,_=embedded.metadata("test262",source,url,[None,{}])
                row=dict(source=source,url=url,browser_test262=profile)
                result=driver.case(row,10)
                self.assertEqual(result["outcome"],expected,repr(result))
                if expected=="pass": embedded.validate_pass(row,result["evidence"])
            # Real official frontmatter includes propertyHelper.js, and the
            # manifest's alias is not an actual URL in the generated child.
            source="third_party/test262/test/language/arguments-object/10.6-11-b-1.js"
            url="/"+source[:-3]+".test262.html"
            profile,_=embedded.metadata("test262",source,url,
                [None,{"script_metadata":[["script","/resources/test262/propertyHelper.js"]]}])
            row=dict(source=source,url=url,browser_test262=profile)
            result=driver.case(row,10)
            self.assertEqual(result["outcome"],"pass",repr(result))
            self.assertIn("/third_party/test262/harness/propertyHelper.js",result["evidence"]["request_paths"])
            self.assertNotIn("/resources/test262/propertyHelper.js",result["evidence"]["request_paths"])
            embedded.validate_pass(row,result["evidence"])


if __name__=="__main__":
    unittest.main()
