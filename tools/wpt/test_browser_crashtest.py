"""Negative accounting controls and a real native TestRendered handshake."""
import os
from pathlib import Path
import tempfile
import unittest

import browser_crashtest as crash
import browser_reftest as browser


def row(path):
    value, reason=crash.metadata("crashtest",path,"/"+path,[None,{}])
    assert value is not None, reason
    return dict(kind="crashtest",adapter="browser-crashtest",source=path,
                url="/"+path,browser_crashtest=value)


class CrashAudit(unittest.TestCase):
    def test_exact_context(self):
        self.assertIsNotNone(crash.metadata("crashtest","a-crash.html","/a-crash.html",[None,{}])[0])
        for source,url,data in [
            ("a.https.html","/a.https.html",[None,{}]),
            ("a.html","/b.html",[None,{}]),
            ("a.html","/a.html?pipe=header(x,y)",[None,{}]),
            ("a.html","/a.html",[None,{"testdriver":True}]),
            ("a.svg","/a.svg",[None,{}]),
        ]:
            self.assertIsNone(crash.metadata("crashtest",source,url,data)[0])

    def test_no_pass_without_exact_checkpoint(self):
        candidate=row("a-crash.html")
        p=dict(final_url="http://127.0.0.1:4000/a-crash.html",pixel_sha256="a"*64,
            ready_state="complete",timed_out=False,load_and_paint_checkpoint=True,
            original_document_request=True,dom_elements=3,requests=1,bad_requests=[],
            exit_status=0,scripts_queued=1,scripts_executed=0,completed_script_tasks=1,
            scripts_failed=0,scripts_threw=0,
            css_errors=0,images_failed=0,font_failures=0,
            crashtest_evidence=dict(waiting=False,rendered_event_dispatched=True,
                diagnostics=0,document_errors=0,blocked_file_fonts=0))
        evidence=dict(pass_evidence="full",viewport=list(browser.VIEWPORT),checkpoint=p)
        crash.validate_pass(candidate,evidence)
        for key,value in [
            ("load_and_paint_checkpoint",False),("original_document_request",False),
            ("completed_script_tasks",0),("completed_script_tasks",None),("scripts_executed",2),("exit_status",101),("timed_out",True),
            ("final_url","http://127.0.0.1:4000/not-the-original.html"),
        ]:
            with self.subTest(key=key),self.assertRaises(ValueError):
                crash.validate_pass(candidate,dict(evidence,checkpoint=dict(p,**{key:value})))
        with self.assertRaises(ValueError):
            crash.validate_pass(candidate,dict(evidence,checkpoint=dict(p,
                crashtest_evidence=dict(p["crashtest_evidence"],waiting=True))))


@unittest.skipUnless(os.environ.get("RENDER_WPT_REAL_BROWSER"),"compiled native browser required")
class ActualCrash(unittest.TestCase):
    def test_initial_paint_then_test_rendered_and_stuck_wait(self):
        engine=Path(os.environ["RENDER_WPT_REAL_BROWSER"])
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            (root/"plain-crash.html").write_text("<!doctype html><html><body><div>loaded</div></body></html>")
            (root/"paint-crash.html").write_text("""<!doctype html><html class="test-wait"><body style="margin:0">
            <div id="box" style="width:40px;height:40px;background:red"></div>
            <script>document.documentElement.addEventListener('TestRendered', function(){
              document.getElementById('box').style.backgroundColor='lime';
              document.documentElement.classList.remove('test-wait');
            });</script></body></html>""")
            (root/"external.js").write_text("document.getElementById('box').style.backgroundColor='lime';")
            (root/"mixed-crash.html").write_text("""<!doctype html><html><body style="margin:0">
            <div id="box" style="width:40px;height:40px;background:red"></div>
            <script>document.getElementById('box').style.width='50px';</script>
            <script src="external.js"></script></body></html>""")
            (root/"stuck-crash.html").write_text("<!doctype html><html class=test-wait><body>waiting</body></html>")
            (root/"error-crash.html").write_text("<!doctype html><html><body><script>throw new Error('not complete')</script></body></html>")
            with browser.server(root) as host:
                driver=crash.Driver(host,engine)
                plain=driver.case(row("plain-crash.html"),3)
                self.assertEqual(plain["outcome"],"pass",plain)
                crash.validate_pass(row("plain-crash.html"),plain["evidence"])
                status,image,checkpoint=driver.capture("/paint-crash.html",3)
                self.assertEqual(status,"ok",checkpoint)
                self.assertTrue(checkpoint["crashtest_evidence"]["rendered_event_dispatched"])
                self.assertTrue(checkpoint["load_and_paint_checkpoint"])
                self.assertEqual(image.getpixel((10,10)),(0,255,0))
                self.assertEqual(checkpoint["completed_script_tasks"],1)
                self.assertEqual(checkpoint["scripts_executed"],0)
                self.assertEqual(driver.case(row("paint-crash.html"),3)["outcome"],"pass")
                status,image,checkpoint=driver.capture("/mixed-crash.html",3)
                self.assertEqual(status,"ok",checkpoint)
                self.assertEqual(checkpoint["completed_script_tasks"],2)
                self.assertEqual(checkpoint["scripts_executed"],1)
                self.assertEqual(image.getpixel((45,10)),(0,255,0))
                self.assertEqual(driver.case(row("mixed-crash.html"),3)["outcome"],"pass")
                self.assertEqual(driver.case(row("stuck-crash.html"),1)["outcome"],"timeout")
                self.assertNotEqual(driver.case(row("error-crash.html"),3)["outcome"],"pass")


if __name__=="__main__":unittest.main()
