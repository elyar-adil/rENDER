"""Static diagnostic-only artifact policy, no network or browser execution."""
import hashlib
import tempfile
import unittest
from pathlib import Path

from public_css_static_diagnostic import (anonymous_text, fixture, geometry_map,
                                          sanitized_structure, validate_numeric_evidence,
                                          verify_bundle, summarize_geometry)


class EvidenceTests(unittest.TestCase):
    def test_anonymized_structure_never_copies_source_or_urls(self):
        raw=b"""<!doctype html><title>Real Name</title><main id="custom" class="identifier">
        Alice secret-123 <script>window.secret='sensitive'</script>
        <video src="https://media.invalid/a.mp4"></video><a href="https://identity.invalid/">link</a>
        <input name="email" value="a@example.invalid"><style>body{color:red}</style></main>"""
        result=sanitized_structure(raw,"utf-8")
        for value in ("Alice","Real Name","secret","sensitive","identity.invalid","media.invalid",
                      "https://","identifier","custom","a@example.invalid","color:red","<script","<video"):
            self.assertNotIn(value,result)
        self.assertIn("<main>",result)
        self.assertEqual(anonymous_text("Ab9 字!"),"Aa0 字·")

    def test_bundle_sha_and_identity_checked(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)/"fixture"
            capture=fixture(root)
            payload,_=verify_bundle(root,capture)
            self.assertEqual(hashlib.sha256(payload).hexdigest(),capture["document_sha256"])
            (root/"style-00.css").write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError,"stylesheet bytes"):
                verify_bundle(root,capture)

    def test_symlink_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d)/"fixture"; capture=fixture(root)
            source=root/"document.html"
            outside=Path(d)/"same.html"; outside.write_bytes(source.read_bytes())
            source.unlink(); source.symlink_to(outside)
            with self.assertRaisesRegex(ValueError,"unexpected replay file"):
                verify_bundle(root,capture)

    def test_numeric_geometry_and_closed_categories(self):
        r={"geometry":{"/0/1":[0,0,10,10,1,42]},"text_boxes":{"/0/1":1},
           "issue_counts":{"layout.UnresolvedUsedValue":1},"scroll_actual":0,"scroll_max":[0,100]}
        self.assertEqual(validate_numeric_evidence(r),r)
        self.assertEqual(summarize_geometry(r,100,100)["ordinal_boxes"],1)
        with self.assertRaisesRegex(ValueError,"ordinal"):
            validate_numeric_evidence({**r,"geometry":{"raw-id":[0,0,10,10,1,42]}})
        with self.assertRaisesRegex(ValueError,"ordinal"):
            validate_numeric_evidence({**r,"geometry":{"/0":[0,0,float("nan"),10,1,42]}})
        with self.assertRaisesRegex(ValueError,"diagnostic"):
            validate_numeric_evidence({**r,"issue_counts":{"raw message from page":1}})

    def test_geometry_map_no_original_text(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/"geometry.svg"
            r={"geometry":{"/0/1":[-5,0,15,10,1,42]},"scroll_actual":0}
            geometry_map(r,p,100,100)
            svg=p.read_text()
            self.assertIn('width="10.0"',svg)
            self.assertIn("not site screenshot",svg)
            self.assertNotIn("/0/1",svg)
            self.assertNotIn("href=",svg)


if __name__=="__main__":
    unittest.main()
