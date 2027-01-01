import json
from pathlib import Path
import tempfile
import struct
import zlib
import unittest

from prepare_preview_assets import TARGETS, digest, prepare, verify_remote_assets
from package_desktop import png_patch, png_window_content, png_window_corners

def write_fixture_png(path, width, height, outer=False, green=True):
    # Tiny real RGB(A) captures of the packager's fixture colors, not metadata
    # stubs. The production verifier decodes them through the same PNG path.
    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data)))
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rgb, alpha = (255, 255, 255), 255
            if outer:
                if y < 5 and x >= width // 2:
                    rgb = (224, 232, 246)
                elif y in (10, 30) and x >= width // 2:
                    rgb = (210, 220, 234)
                elif 40 <= x < 80 and 12 <= y < 16:
                    rgb = (20, 30, 40)
                if x in (0, width - 1) and y in (0, height - 1):
                    alpha = 0
            if green and x < 50 and 65 <= y < 105:
                rgb = (23, 165, 107)
            rows.extend((*rgb, alpha))
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
                     + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))

class PreviewAssetTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.out = self.root / "output"
        for target, suffixes in TARGETS.items():
            folder = self.root / f"rENDER-{target}"
            folder.mkdir()
            prefix = f"rENDER-0.1.0-{target}"
            headless = folder / f"{prefix}-headless.png"
            native = folder / f"{prefix}-native.png"
            write_fixture_png(headless, 120, 100)
            write_fixture_png(native, 160, 120)
            report = {"headless": png_patch(headless, (120, 100)),
                      "native": png_patch(native)}
            if target.startswith("darwin"):
                outer = folder / f"{prefix}-outer-window.png"
                write_fixture_png(outer, 320, 240, outer=True)
                report["macos_outer_window"] = {"status": "passed", **png_window_corners(outer), **png_window_content(outer)}
            (folder / "smoke.json").write_text(json.dumps(report))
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

    def test_report_must_match_actual_fixture_pixels(self):
        folder = self.root / "rENDER-linux-x64"
        report = json.loads((folder / "smoke.json").read_text())
        report["native"][2] += 1
        (folder / "smoke.json").write_text(json.dumps(report))
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.1.0")

    def test_real_native_fixture_cannot_be_replaced_with_blank(self):
        folder = self.root / "rENDER-win32-x64"
        write_fixture_png(folder / "rENDER-0.1.0-win32-x64-native.png", 160, 120, green=False)
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.1.0")

    def test_outer_window_capture_not_optional(self):
        folder = self.root / "rENDER-darwin-x64"
        report = json.loads((folder / "smoke.json").read_text())
        report["macos_outer_window"] = {"status": "skipped"}
        (folder / "smoke.json").write_text(json.dumps(report))
        with self.assertRaises(ValueError):
            prepare(self.root, self.out, "0.1.0")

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
