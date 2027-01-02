"""Reduced, platform-independent tests for desktop artifact verification."""

import os
import json
import plistlib
import shutil
import struct
import tempfile
import unittest
import zlib
import zipfile
from pathlib import Path
from unittest.mock import patch

from package_desktop import (
    APP_ID, ICON_DIR, ICON_SIZES, ROOT, check_arch, collect_notices, icon_png_dimensions, png_patch, png_window_corners, macos_outer_window_smoke, png_window_content, window_content_ready,
    smoke_environment, verify_linux_icons, verify_mac_icon, write_portable_zip,
)


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def png(path, color, filter_method):
    width = height = 120
    row = bytes(color) * width
    if filter_method == 1:
        row = row[:3] + bytes(len(row) - 3)
    raw = (bytes([filter_method]) + row) * height
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) +
                     chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def rgba_window_png(path, rounded):
    width = height = 120
    rows = []
    for y in range(height):
        row = bytearray()
        for x in range(width):
            corner = x in (0, width - 1) and y in (0, height - 1)
            row.extend((23, 165, 107, 0 if rounded and corner else 255))
        rows.append(b"\x00" + row)
    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) +
                     chunk(b"IDAT", zlib.compress(b"".join(rows))) + chunk(b"IEND", b""))


class PackagingChecks(unittest.TestCase):
    def test_cldr_data_notice_is_packaged(self):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            metadata = work / "metadata.json"
            metadata.write_text(json.dumps({
                "packages": [{"name": "render-browser", "id": "browser"}],
                "resolve": {"nodes": [{"id": "browser", "deps": []}]},
                "workspace_members": ["browser"],
            }))
            destination = work / "package"
            destination.mkdir()
            collect_notices(destination, metadata)
            self.assertIn("UNICODE LICENSE V3", (destination / "third-party-notices" /
                          "cldr-bcp47-48" / "LICENSE").read_text())
            relative_notice = destination / "third-party-notices" / "cldr-relative-time-48" / "LICENSE"
            self.assertEqual(relative_notice.read_bytes(), (ROOT /
                "crates/render-js/src/runtime/builtins/intl/relative_time_data.LICENSE").read_bytes())
            emoji_notice = destination / "third-party-notices" / "unicode-emoji-17.0" / "LICENSE"
            self.assertEqual(emoji_notice.read_bytes(), (ROOT /
                "crates/render-js/src/regex/emoji_string_data.LICENSE").read_bytes())
            casefold_notice = destination / "third-party-notices" / "unicode-casefold-17.0" / "LICENSE"
            self.assertEqual(casefold_notice.read_bytes(), (ROOT /
                "crates/render-js/src/regex/simple_casefold_data.LICENSE").read_bytes())

    def test_outer_window_corner_mask_checks_real_alpha(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "window.png"
            rgba_window_png(path, True)
            self.assertEqual(png_window_corners(path),
                             {"width": 120, "height": 120, "corner_alpha": [0, 0, 0, 0],
                              "center_alpha": 255})
            rgba_window_png(path, False)
            with self.assertRaisesRegex(RuntimeError, "corners are not transparent"):
                png_window_corners(path)
            # An RGB screenshot may look rounded but cannot establish clipping.
            png(path, (23, 165, 107), 0)
            self.assertIsNone(png_window_corners(path))

    def test_window_content_rejects_blank_round_window(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "window.png"
            width, height = 400, 300
            header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
            def make_image(painted, *, strip=True, border=True, field=True,
                           ink=True, fixture=True, old_palette=False):
                rows = []
                for y in range(height):
                    row = bytearray()
                    for x in range(width):
                        color = (246, 246, 246)
                        if painted and strip and y < 30:
                            color = (233, 235, 240) if old_palette else (224, 232, 246)
                        elif painted and border and y in (35, 50) and 75 <= x < 385:
                            color = (236, 238, 242) if old_palette else (210, 220, 234)
                        elif painted and field and 35 < y < 50 and 75 <= x < 385:
                            color = (255, 255, 255)
                        elif painted and fixture and 65 <= y < 100 and x < 50:
                            color = (23, 165, 107)
                        if painted and ink and 6 <= y < 18 and 100 <= x < 130:
                            color = (60, 65, 70)
                        corner = x in (0, width - 1) and y in (0, height - 1)
                        row.extend((*color, 0 if corner else 255))
                    rows.append(b"\x00" + row)
                path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) +
                                 chunk(b"IDAT", zlib.compress(b"".join(rows))) + chunk(b"IEND", b""))
            make_image(False)
            self.assertEqual(png_window_corners(path)["corner_alpha"], [0, 0, 0, 0])
            self.assertFalse(window_content_ready(png_window_content(path)))
            make_image(True)
            self.assertTrue(window_content_ready(png_window_content(path)))
            # Each visible constituent is independently mandatory. A white
            # page plus a strip, the obsolete palette, or an unfilled address
            # outline cannot accidentally satisfy the new check.
            for missing in ("strip", "border", "field", "ink", "fixture"):
                with self.subTest(missing=missing):
                    make_image(True, **{missing: False})
                    self.assertFalse(window_content_ready(png_window_content(path)))
            make_image(True, old_palette=True)
            self.assertFalse(window_content_ready(png_window_content(path)))

    @patch("package_desktop.subprocess.Popen")
    @patch("package_desktop.run")
    @patch("package_desktop.shutil.which", return_value="/fake/tool")
    def test_macos_capture_permission_skip_never_launches_desktop(self, which, run, launch):
        with tempfile.TemporaryDirectory() as folder:
            work = Path(folder)
            run.return_value.stdout = "no-screen-recording\n"
            report = macos_outer_window_smoke(work / "browser", work, work / "fixture", {"CI": "true"})
            self.assertEqual(report["status"], "skipped")
            self.assertIn("permission", report["reason"])
            launch.assert_not_called()
            self.assertFalse((work / "outer-window.png").exists())

    def test_icon_assets_have_native_resolutions(self):
        for size in ICON_SIZES:
            self.assertEqual(icon_png_dimensions(ICON_DIR / f"render-{size}.png"), (size, size))
        ico = (ICON_DIR / "render.ico").read_bytes()
        reserved, kind, count = struct.unpack_from("<HHH", ico)
        self.assertEqual((reserved, kind), (0, 1))
        sizes = set()
        for index in range(count):
            width, height = ico[6 + index * 16:8 + index * 16]
            sizes.add((width or 256, height or 256))
            length, offset = struct.unpack_from("<II", ico, 14 + index * 16)
            self.assertLessEqual(offset + length, len(ico))
            self.assertGreater(length, 0)
        self.assertTrue({(n, n) for n in (16, 32, 48, 256)} <= sizes)
        icns = (ICON_DIR / "render.icns").read_bytes()
        self.assertEqual(icns[:4], b"icns")
        self.assertEqual(struct.unpack_from(">I", icns, 4)[0], len(icns))
        pos, kinds = 8, set()
        while pos < len(icns):
            kind, length = struct.unpack_from(">4sI", icns, pos)
            self.assertGreaterEqual(length, 8)
            kinds.add(kind)
            pos += length
        self.assertEqual(pos, len(icns))
        self.assertTrue({b"ic07", b"ic08", b"ic09", b"ic10"} <= kinds)

    def test_linux_extracted_icon_matches_desktop_entry(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            portable, installed = root / "rENDER", root / "installed"
            portable.mkdir()
            shutil.copy2(ICON_DIR / "render-256.png", portable / "render.png")
            desktop = installed / "usr/share/applications" / f"{APP_ID}.desktop"
            desktop.parent.mkdir(parents=True)
            desktop.write_text(f"[Desktop Entry]\nIcon={APP_ID}\nStartupWMClass={APP_ID}\n"
                               "Exec=render-browser %u\n", encoding="utf-8")
            for size in ICON_SIZES:
                icon = installed / "usr/share/icons/hicolor" / f"{size}x{size}" / "apps" / f"{APP_ID}.png"
                icon.parent.mkdir(parents=True)
                shutil.copy2(ICON_DIR / f"render-{size}.png", icon)
            self.assertEqual(verify_linux_icons(portable, installed)["hicolor_sizes"], list(ICON_SIZES))
            desktop.write_text("Icon=web-browser\n", encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "launcher icon/identity mismatch"):
                verify_linux_icons(portable, installed)

    @patch("package_desktop.output", return_value="pixelWidth: 512\npixelHeight: 512\n")
    def test_mac_bundle_icon_metadata_and_asset(self, native_decode):
        with tempfile.TemporaryDirectory() as folder:
            app = Path(folder) / "rENDER.app"
            resources = app / "Contents/Resources"
            resources.mkdir(parents=True)
            icon = resources / "render.icns"
            shutil.copy2(ICON_DIR / "render.icns", icon)
            metadata = app / "Contents/Info.plist"
            with metadata.open("wb") as stream:
                plistlib.dump({"CFBundleIdentifier": APP_ID, "CFBundleIconFile": "render.icns"}, stream)
            self.assertEqual(verify_mac_icon(app), {"bundle_icon": "render.icns"})
            native_decode.assert_called_once_with("sips", "-g", "pixelWidth", "-g", "pixelHeight", icon)
            with metadata.open("wb") as stream:
                plistlib.dump({"CFBundleIdentifier": APP_ID}, stream)
            with self.assertRaisesRegex(RuntimeError, "icon metadata missing"):
                verify_mac_icon(app)

    def test_accepts_actual_patch_and_sub_filter(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "page.png"
            for method in (0, 1):
                png(path, (23, 165, 107), method)
                self.assertEqual(png_patch(path, (120, 120)), [120, 120, 14400])

    def test_rejects_blank_or_wrong_size_screenshot(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "page.png"
            png(path, (255, 255, 255), 0)
            with self.assertRaises(RuntimeError):
                png_patch(path)
            png(path, (23, 165, 107), 0)
            with self.assertRaises(RuntimeError):
                png_patch(path, (120, 100))

    def test_rejects_wrong_elf_architecture(self):
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "binary"
            header = bytearray(64)
            header[:6] = b"\x7fELF\x02\x01"
            struct.pack_into("<H", header, 18, 62)
            binary.write_bytes(header)
            check_arch(binary, "linux-x64")
            struct.pack_into("<H", header, 18, 183)
            binary.write_bytes(header)
            with self.assertRaises(RuntimeError):
                check_arch(binary, "linux-x64")

    def test_windows_browser_uses_gui_and_headless_keeps_console(self):
        with tempfile.TemporaryDirectory() as folder:
            image = bytearray(64 + 24 + 240)
            image[:2] = b"MZ"
            struct.pack_into("<I", image, 60, 64)
            image[64:70] = b"PE\0\0\x64\x86"
            struct.pack_into("<H", image, 64 + 20, 240)
            struct.pack_into("<H", image, 64 + 24, 0x20b)
            for name, subsystem in (("render-browser.exe", 2), ("render-headless.exe", 3)):
                path = Path(folder) / name
                struct.pack_into("<H", image, 64 + 24 + 68, subsystem)
                path.write_bytes(image)
                check_arch(path, "win32-x64")
                struct.pack_into("<H", image, 64 + 24 + 68, 5 - subsystem)
                path.write_bytes(image)
                with self.assertRaisesRegex(RuntimeError, "wrong Windows subsystem"):
                    check_arch(path, "win32-x64")
                path.write_bytes(image[:100])
                with self.assertRaisesRegex(RuntimeError, "missing PE32"):
                    check_arch(path, "win32-x64")

    def test_windows_smoke_uses_case_insensitive_system_root_without_build_path(self):
        from pathlib import PureWindowsPath
        extracted = PureWindowsPath(r"D:\extract\rENDER")
        work = PureWindowsPath(r"D:\smoke")
        for key in ("SYSTEMROOT", "SystemRoot", "sYsTeMrOoT", "windir"):
            env = smoke_environment(
                extracted, work, "win32-x64",
                {key: r"C:\Windows", "Path": r"C:\vcpkg\installed\x64-windows\bin",
                 "ComSpec": r"C:\Windows\System32\cmd.exe", "Dyld_Library_Path": "bad"},
            )
            self.assertEqual(env["SYSTEMROOT"], r"C:\Windows")
            self.assertEqual(env["PATH"], r"D:\extract\rENDER;C:\Windows\System32;C:\Windows")
            self.assertEqual(env["COMSPEC"], r"C:\Windows\System32\cmd.exe")
            self.assertEqual(env["RENDER_PROFILE_DIR"], r"D:\smoke\profile")
            self.assertNotIn("DYLD_LIBRARY_PATH", env)
            self.assertNotIn("Path", env)
        with self.assertRaisesRegex(RuntimeError, "SYSTEMROOT or WINDIR"):
            smoke_environment(extracted, work, "win32-x64", {"PATH": "not a root"})

    def test_unix_smoke_preserves_case_sensitive_environment(self):
        from pathlib import PurePosixPath
        env = smoke_environment(PurePosixPath("/extract"), PurePosixPath("/smoke"), "linux-x64",
                                {"PATH": "/usr/bin", "LD_LIBRARY_PATH": "/build", "Mixed": "case"})
        self.assertEqual(env["PATH"], "/usr/bin")
        self.assertEqual(env["Mixed"], "case")
        self.assertEqual(env["RENDER_PROFILE_DIR"], "/smoke/profile")
        self.assertNotIn("LD_LIBRARY_PATH", env)

    def test_archive_preserves_epoch_timestamped_vendored_file(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            directory = root / "rENDER"
            directory.mkdir()
            dll = directory / "dav1d.dll"
            dll.write_bytes(b"vendor dll bytes")
            # Windows vcpkg artifacts may carry this reproducible timestamp.
            os.utime(dll, (0, 0))
            archive = root / "rENDER.zip"
            write_portable_zip(directory, archive)
            with zipfile.ZipFile(archive) as bundle:
                self.assertIsNone(bundle.testzip())
                self.assertEqual(bundle.read("rENDER/dav1d.dll"), b"vendor dll bytes")
                self.assertEqual(bundle.getinfo("rENDER/dav1d.dll").date_time[:3], (1980, 1, 1))

    @patch("package_desktop.run")
    def test_apple_lipo_requires_input_before_verify_arch(self, run):
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "rENDER"
            binary.write_bytes(b"native binary")
            check_arch(binary, "darwin-arm64")
            run.assert_called_once_with("lipo", binary, "-verify_arch", "arm64")
            run.reset_mock()
            check_arch(binary, "darwin-x64")
            run.assert_called_once_with("lipo", binary, "-verify_arch", "x86_64")

    def test_rejects_wrong_windows_architecture(self):
        with tempfile.TemporaryDirectory() as folder:
            binary = Path(folder) / "binary.exe"
            header = bytearray(64 + 24)
            header[:2] = b"MZ"
            struct.pack_into("<I", header, 60, 64)
            header[64:70] = b"PE\0\0\x64\x86"
            binary.write_bytes(header)
            check_arch(binary, "win32-x64")
            header[68:70] = b"\x64\xaa"
            binary.write_bytes(header)
            with self.assertRaises(RuntimeError):
                check_arch(binary, "win32-x64")


if __name__ == "__main__":
    unittest.main()
