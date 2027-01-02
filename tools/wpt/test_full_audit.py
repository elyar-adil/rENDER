import importlib.util
from pathlib import Path
import tempfile
import unittest
import json
import subprocess
import sys
import threading
import urllib.request
spec=importlib.util.spec_from_file_location("full_audit",Path(__file__).with_name("full-audit.py"))
audit=importlib.util.module_from_spec(spec)
spec.loader.exec_module(audit)

class ManifestAudit(unittest.TestCase):
    def plan(self):
        return audit.index({"version":9,"items":{
            "support":{"resources":{"a.js":["hash",[]]}},
            "testharness":{"dom":{"a.html":["hash",[None,{}]],"test.any.js":["hash",["dom/test.any.html",{}],["dom/test.any.worker.html",{}]]}},
            "reftest":{"css":{"a.html":["hash",[None,[["/css/reference.html","=="]],{}]],
                                "mismatch.html":["hash",[None,[["/css/reference.html","!="]],{}]],
                                "fuzzy.html":["hash",[None,[["/css/reference.html","=="]],{"fuzzy":[1,2]}]]}},
            "manual":{"a.html":["hash",[None,{}]]}
        }})
    def test_every_variant_counts_but_support_does_not(self):
        rows=self.plan()
        self.assertEqual(len(rows),7)
        self.assertEqual(sum(r["adapter"] is not None for r in rows),2)
        self.assertEqual(len(set(x["id"] for x in rows)),7)
        self.assertEqual(audit.local_path("/a.html?x=1"),None)
        self.assertEqual(audit.local_path("/../a.html"),None)
    def test_missing_results_are_not_passes(self):
        p=self.plan()
        r=next(r for r in p if r["adapter"]=="offline-testharness")
        with tempfile.TemporaryDirectory() as d:
            f=Path(d)/"block.jsonl"
            def record(evidence):
                audit.write_rows(f,[dict(r,revision=audit.PIN,commit="a",outcome="pass",evidence=evidence)])
            record({"pass_evidence":"full","assertions_evaluated":3})
            a=audit.summarize(p,[f],"a")
            self.assertEqual(a["all_manifest"]["total"],7)
            self.assertEqual(a["all_manifest"]["outcomes"],{"not_run":6,"pass":1})
            record({"pass_evidence":"partial","assertions_evaluated":3})
            with self.assertRaises(ValueError):audit.summarize(p,[f],"a")
            with self.assertRaises(ValueError):audit.summarize(p,[f],"b")
    def test_full_accounting_requires_every_record_without_relabeling_outcomes(self):
        p=self.plan()
        with tempfile.TemporaryDirectory() as d:
            d=Path(d); plan=d/"plan.jsonl"; result=d/"result.jsonl"; summary=d/"summary.json"
            audit.write_rows(plan,p)
            records=[dict(r,revision=audit.PIN,commit="exact",outcome="not_run",evidence={"reason":"not executed"}) for r in p]
            cmd=[sys.executable,str(Path(audit.__file__)),"summarize","--plan",str(plan),"--commit","exact","--out",str(summary),"--require-records",str(result)]
            audit.write_rows(result,records[:-1])
            missing=subprocess.run(cmd,capture_output=True,text=True)
            self.assertEqual(missing.returncode,1)
            data=json.loads(summary.read_text());self.assertEqual(data["have_result_records"],6)
            self.assertEqual(data["all_manifest"]["outcomes"],{"not_run":7})
            audit.write_rows(result,records)
            accounted=subprocess.run(cmd,capture_output=True,text=True)
            self.assertEqual(accounted.returncode,0)
            self.assertEqual(json.loads(summary.read_text())["have_result_records"],7)
            self.assertEqual(subprocess.run(cmd[:-1]+["--require-full",str(result)],capture_output=True).returncode,1)
        ids=[set(r["id"] for r in p if int(r["id"],16)%64==i) for i in range(64)]
        self.assertEqual(sum(map(len,ids)),len(p));self.assertEqual(set.union(*ids),set(r["id"] for r in p))

    def test_empty_checkpoint_in_small_valid_block_is_not_an_unknown_block(self):
        p=self.plan()
        groups=[audit.select_rows(p,["dom"],64,shard) for shard in range(64)]
        expected={r["id"] for r in p if r["source"].startswith("dom/")}
        self.assertEqual({r["id"] for group in groups for r in group},expected)
        self.assertEqual(sum(map(len,groups)),len(expected))
        self.assertTrue(any(not group for group in groups))
        with self.assertRaises(ValueError): audit.select_rows(p,["missing"],64,0)

    def test_resume_rejects_old_revision_wrong_shard_and_vacuous_pass(self):
        p=self.plan()
        r=next(r for r in p if r["adapter"]=="offline-testharness")
        expected={r["id"]:r}
        with tempfile.TemporaryDirectory() as d:
            f=Path(d)/"resume.jsonl"
            good=dict(r,revision=audit.PIN,commit="exact",outcome="pass",
                      evidence={"pass_evidence":"full","assertions_evaluated":3})
            audit.write_rows(f,[good])
            self.assertEqual(audit.validate_records(expected,[f],"exact"),{r["id"]:good})
            for altered in (dict(good,commit="old"),dict(good,revision="wrong"),
                            dict(good,evidence={"pass_evidence":"full","assertions_evaluated":0})):
                audit.write_rows(f,[altered])
                with self.assertRaises(ValueError):
                    audit.validate_records(expected,[f],"exact")
            audit.write_rows(f,[good,good])
            with self.assertRaises(ValueError):
                audit.validate_records(expected,[f],"exact")
            audit.write_rows(f,[good])
            with self.assertRaises(ValueError):
                audit.validate_records({},[f],"exact")

class IndependentLanes(unittest.TestCase):
    def test_real_loopback_origins_request_logs_and_ids_are_independent(self):
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory)
            (root/"case.html").write_text("<p>actual fixture</p>")
            barrier=threading.Barrier(3)
            class Driver:
                def __init__(self,host,binary):
                    self.host=host
                def case(self,row,timeout):
                    mark=self.host.mark()
                    barrier.wait(timeout=8)
                    path="/case.html?id="+row["id"]
                    with urllib.request.urlopen(self.host.origin+path,timeout=5) as response:
                        self.assertion=response.read()
                    events,finished=self.host.completed(mark)
                    return dict(outcome="not_run",evidence=dict(
                        origin=self.host.origin,body=self.assertion.decode(),
                        paths=[e["path"] for e in events],finished=finished))
            rows=[dict(id=str(i)) for i in range(3)]
            results=list(audit.independent_browser_cases(rows,root,Path("unused"),None,Driver,2,3))
            self.assertEqual({r["id"] for r,v in results},{"0","1","2"})
            self.assertEqual(len({v["evidence"]["origin"] for r,v in results}),3)
            for row,value in results:
                proof=value["evidence"]
                self.assertTrue(proof["finished"])
                self.assertEqual(proof["paths"],["/case.html?id="+row["id"]])
                self.assertEqual(proof["body"],"<p>actual fixture</p>")
                self.assertEqual(value["outcome"],"not_run")

    def test_lane_error_preserves_every_id_and_fails_closed(self):
        class Driver:
            def __init__(self,host,binary):pass
            def case(self,row,timeout):
                if row["id"]=="bad":raise RuntimeError("test lane failure")
                return dict(outcome="not_run",evidence={"reason":"test orchestration only"})
        with tempfile.TemporaryDirectory() as directory:
            rows=[dict(id=x) for x in ("one","bad","two","three")]
            results={}
            with self.assertRaisesRegex(RuntimeError,"adapter lane failed"):
                for row,value in audit.independent_browser_cases(
                        rows,Path(directory),Path("unused"),None,Driver,2,2):
                    self.assertNotIn(row["id"],results)
                    results[row["id"]]=value["outcome"]
            self.assertEqual(results,{"one":"not_run","bad":"infrastructure",
                                      "two":"not_run","three":"not_run"})

if __name__=="__main__":unittest.main()
