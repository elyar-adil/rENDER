"""Audit the native result transport against the stock pinned harness."""
import os
from pathlib import Path
import shutil
import tempfile
import unittest
import urllib.request
import hashlib

import browser_reftest as browser
import browser_testharness as harness


class Evidence(unittest.TestCase):
    def test_real_status_and_assertions_required(self):
        token='nonce'
        result=dict(token=token,harnessStatus=0,numTests=1,numAsserts=2,
                    results=[dict(name='actual',status=0)],
                    finalTests=[dict(name='actual',status=0)])
        self.assertEqual(harness.verdict(result,token),'pass')
        self.assertEqual(harness.verdict(dict(result,numAsserts=0),token),'incomplete')
        self.assertEqual(harness.verdict(dict(result,numTests=2),token),'incomplete')
        self.assertEqual(harness.verdict(dict(result,harnessStatus=2),token),'timeout')
        failed=dict(result,results=[dict(name='actual',status=1)],
                    finalTests=[dict(name='actual',status=1)])
        self.assertEqual(harness.verdict(failed,token),'fail')
        self.assertEqual(harness.verdict(result,'other'),'incomplete')
        self.assertIsNone(harness.metadata('testharness','a.html','/a.html',[None,{'testdriver':True}])[0])
        self.assertEqual(harness.metadata('testharness','a.any.js','/a.any.html',[None,{}])[0],
                         dict(long_timeout=False,generated_window='AnyHtmlHandler'))
        self.assertEqual(harness.metadata('testharness','a.window.js','/a.window.html?x',[None,{'timeout':'long'}])[0],
                         dict(long_timeout=True,generated_window='WindowHandler'))
        self.assertEqual(harness.metadata('testharness','a.any.js','/a.any.window-module.html',[None,{}])[0],
                         dict(long_timeout=False,generated_window='WindowModulesHandler'))
        self.assertEqual(harness.metadata('testharness','a.any.js','/a.any.html?x',
            [None,{'timeout':'long','script_metadata':[['script','support.js'],['global','window'],['variant','?x'],['timeout','long']]}])[0],
            dict(long_timeout=True,generated_window='AnyHtmlHandler'))
        self.assertIsNone(harness.metadata('testharness','a.any.js','/a.any.html',
            [None,{'script_metadata':[['script','/resources/testdriver.js']]}])[0])
        self.assertIsNone(harness.metadata('testharness','a.any.js','/a.any.html',
            [None,{'script_metadata':[['unknown','value']]}])[0])
        for source,url in [('a.any.js','/a.any.worker.html'),('b.js','/a.any.html'),
                           ('a.https.any.js','/a.https.any.html'),('a.any.js','/a.any.html?pipe=trickle(d1)')]:
            self.assertIsNone(harness.metadata('testharness',source,url,[None,{}])[0])
        original=dict(source='a.any.js',browser_harness=dict(generated_window='AnyHtmlHandler'))
        self.assertFalse(harness.valid_generated_evidence(original,None))
        data=dict(source='a.any.js',handler='AnyHtmlHandler',revision=harness.PIN,status=200,
                  source_sha256='a'*64,wrapper_sha256='b'*64)
        self.assertTrue(harness.valid_generated_evidence(original,data))
        self.assertFalse(harness.valid_generated_evidence(original,dict(data,status=404)))
        self.assertFalse(harness.valid_generated_evidence(original,dict(data,source='other.any.js')))


@unittest.skipUnless(os.environ.get('RENDER_WPT_ROOT'),
                     'verified pinned WPT checkout required for upstream wrapper')
class OfficialGeneratedWindow(unittest.TestCase):
    def test_actual_pinned_generated_bytes_and_fail_closed(self):
        root=Path(os.environ['RENDER_WPT_ROOT']).resolve()
        sources=[
            ('dom/events/Event-dispatch-listener-order.window.js',
             '/dom/events/Event-dispatch-listener-order.window.html','WindowHandler'),
            ('dom/events/EventTarget-removeEventListener.any.js',
             '/dom/events/EventTarget-removeEventListener.any.html','AnyHtmlHandler'),
        ]
        official=harness.OfficialWindowServer(root)
        try:
            with browser.server(root,harness.HarnessHandler) as host:
                for source,url,handler in sources:
                    host.generated_target=(url,source,handler)
                    expected_status,expected_headers,expected_bytes,evidence=official.response(url,source,handler)
                    self.assertEqual(expected_status,200)
                    self.assertEqual(evidence['source_sha256'],hashlib.sha256((root/source).read_bytes()).hexdigest())
                    with urllib.request.urlopen(host.origin+url,timeout=10) as response:
                        actual=response.read()
                        self.assertEqual(response.status,200)
                        self.assertEqual(response.headers.get('Content-Type'),'text/html')
                    self.assertEqual(actual,expected_bytes)
                    self.assertEqual(host.generated_evidence,evidence)
                    self.assertTrue(harness.valid_generated_evidence(
                        dict(source=source,browser_harness=dict(generated_window=handler)),evidence))
                # No accidental wrapper when a non-generated test is active.
                host.generated_target=None
                with self.assertRaises(urllib.error.HTTPError) as failure:
                    urllib.request.urlopen(host.origin+sources[0][1],timeout=10)
                self.assertEqual(failure.exception.code,404)
        finally:
            official.close()


@unittest.skipUnless(os.environ.get('RENDER_WPT_REAL_BROWSER') and os.environ.get('RENDER_WPT_ROOT'),
                     'compiled browser and verified pinned WPT checkout required')
class ActualHarness(unittest.TestCase):
    def test_original_harness_and_fail_closed(self):
        engine=os.environ['RENDER_WPT_REAL_BROWSER']
        stock=Path(os.environ['RENDER_WPT_ROOT'])/'resources'
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/'resources').mkdir()
            for filename in ('testharness.js','testharnessreport.js'):
                shutil.copyfile(stock/filename,root/'resources'/filename)
            start='''<!doctype html><meta charset="utf-8"><script src="/resources/testharness.js"></script>
<script src="/resources/testharnessreport.js"></script><div id="log"></div><script>'''
            def write(name,body):
                (root/name).write_text(start+body+'</script>')
            write('pass.html',"test(function(){assert_equals(2+3,5);},'synchronous'); promise_test(function(){return Promise.resolve().then(function(){assert_true(true);});},'promise');")
            write('fail.html',"test(function(){assert_equals(2,3);},'genuine failure');")
            write('empty.html',"test(function(){},'no real assertions');")
            (root/'no-report.html').write_text('''<!doctype html><script src="/resources/testharness.js"></script>
<script>test(function(){assert_true(true);},'no transport');</script>''')
            with browser.server(root,harness.HarnessHandler) as host:
                driver=harness.Driver(host,engine)
                def case(name):return driver.case(dict(url='/'+name,browser_harness=dict(long_timeout=False)),5)
                good=case('pass.html')
                self.assertEqual(good['outcome'],'pass',good)
                self.assertEqual(good['evidence']['record']['numTests'],2)
                self.assertGreaterEqual(good['evidence']['assertions_evaluated'],2)
                harness.validate_pass({},good['evidence'])
                bad=case('fail.html');self.assertEqual(bad['outcome'],'fail',bad)
                empty=case('empty.html');self.assertEqual(empty['outcome'],'incomplete',empty)
                missing=case('no-report.html');self.assertNotEqual(missing['outcome'],'pass',missing)


if __name__=='__main__':
    unittest.main()
