import importlib.util
from pathlib import Path
import tempfile
import unittest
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

if __name__=="__main__":unittest.main()
