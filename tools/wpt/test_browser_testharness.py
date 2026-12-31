"""Audit the native result transport against the stock pinned harness."""
import os
from pathlib import Path
import shutil
import tempfile
import unittest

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
        self.assertIsNone(harness.metadata('testharness','a.any.js','/a.any.html',[None,{}])[0])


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
