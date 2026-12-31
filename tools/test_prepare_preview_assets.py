import json
from pathlib import Path
import tempfile
import unittest

from prepare_preview_assets import TARGETS, digest, prepare, verify_remote_assets

class PreviewAssetTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.out = self.root / "output"
        for target, suffixes in TARGETS.items():
            folder = self.root / f"rENDER-{target}"
            folder.mkdir()
            (folder / "smoke.json").write_text(json.dumps({
                "headless": {"width": 120, "height": 100},
                "native": {"width": 1180, "height": 780},
            }))
            names = []
            for suffix in suffixes:
                path = folder / f"rENDER-0.1.0-{target}.{suffix}"
                path.write_bytes(path.name.encode())
                names.append(f"{digest(path)}  {path.name}\n")
            (folder / "SHA256SUMS.txt").write_text("".join(names))

    def tearDown(self):
        self.temp.cleanup()

    def test_all_five_packages_and_checksum(self):
        names = prepare(self.root, self.out, "0.1.0")
        self.assertEqual(len(names), 5)
        self.assertEqual(len(list(self.out.iterdir())), 6)
        assets = [{"name": p.name, "state": "uploaded", "size": p.stat().st_size,
                   "digest": f"sha256:{digest(p)}"} for p in self.out.iterdir()]
        verify_remote_assets(self.out, assets)
        with self.assertRaises(ValueError):
            verify_remote_assets(self.out, assets[:-1])
        assets[0]["digest"] = "sha256:" + "0"*64
        with self.assertRaises(ValueError):
            verify_remote_assets(self.out, assets)

    def test_missing_native_smoke(self):
        (self.root / "rENDER-darwin-arm64" / "smoke.json").write_text('{"headless":{"width":1,"height":1},"native":null}')
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.1.0")
        self.assertFalse(self.out.exists())

    def test_corrupted_asset(self):
        (self.root / "rENDER-win32-x64" / "rENDER-0.1.0-win32-x64.zip").write_bytes(b"corrupt")
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.1.0")
        self.assertFalse(self.out.exists())

    def test_wrong_version(self):
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.2.0")

if __name__ == "__main__":
    unittest.main()
