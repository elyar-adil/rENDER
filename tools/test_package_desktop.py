"""Reduced, platform-independent tests for desktop artifact verification."""

import os
import struct
import tempfile
import unittest
import zlib
import zipfile
from pathlib import Path
from unittest.mock import patch

from package_desktop import check_arch, png_patch, write_portable_zip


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


class PackagingChecks(unittest.TestCase):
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
            header = bytearray(70)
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
