"""Test macOS AVIF setup decisions using an isolated mock runner."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("setup_macos_dav1d.sh")
MOCK_BREW = r'''#!/usr/bin/env bash
echo "$*" >> "$CALLS"
case "$1" in
  --prefix) echo "$PREFIX" ;;
  list) test ! -d "$PREFIX" || echo 'dav1d 1.5.4' ;;
  install|reinstall)
    mkdir -p "$PREFIX/lib/pkgconfig"
    echo repaired > "$PREFIX/lib/libdav1d.dylib"
    echo 'version' > "$PREFIX/lib/pkgconfig/dav1d.pc"
    echo 1.5.5 > "$PREFIX/version"
    echo x86_64 > "$PREFIX/arch"
    echo 'Redistribution and use in source and binary forms' > "$PREFIX/COPYING"
    ;;
  *) exit 1 ;;
esac
'''
MOCK_PKG = r'''#!/usr/bin/env bash
test "$PKG_CONFIG_PATH" = "$PREFIX/lib/pkgconfig"
case "$1" in
  --atleast-version=1.3.0) grep -q '^1.5.' "$PREFIX/version" ;;
  --modversion) cat "$PREFIX/version" ;;
  *) exit 1 ;;
esac
'''
MOCK_LIPO = r'''#!/usr/bin/env bash
test "$1" = "$PREFIX/lib/libdav1d.dylib" && test "$2" = -verify_arch
test "$3" = "$(cat "$PREFIX/arch")"
'''


class SetupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.prefix = self.root / "dav1d"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for name, text in {"brew": MOCK_BREW, "pkg-config": MOCK_PKG,
                           "lipo": MOCK_LIPO, "uname": "#!/bin/sh\necho x86_64\n"}.items():
            path = self.bin / name
            path.write_text(text)
            path.chmod(0o755)
        self.env = dict(os.environ, PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}",
                        PREFIX=str(self.prefix), CALLS=str(self.root / "calls"),
                        GITHUB_ENV=str(self.root / "github_env"))

    def installed(self, version="1.5.4", arch="x86_64", license_text=True):
        (self.prefix / "lib/pkgconfig").mkdir(parents=True)
        (self.prefix / "lib/libdav1d.dylib").write_text("existing")
        (self.prefix / "lib/pkgconfig/dav1d.pc").write_text("version")
        (self.prefix / "version").write_text(version)
        (self.prefix / "arch").write_text(arch)
        if license_text:
            (self.prefix / "COPYING").write_text("Redistribution and use in source and binary forms")

    def run_setup(self):
        result = subprocess.run(["bash", SCRIPT], env=self.env, check=True, capture_output=True, text=True)
        calls = (self.root / "calls").read_text()
        exported = (self.root / "github_env").read_text()
        self.assertIn(f"DAV1D_LIBRARY={self.prefix}/lib/libdav1d.dylib", exported)
        self.assertIn(f"DAV1D_LICENSE={self.prefix}/COPYING", exported)
        return result.stdout, calls

    def test_reuses_compatible_preinstalled_library(self):
        self.installed()
        stdout, calls = self.run_setup()
        self.assertIn("1.5.4", stdout)
        self.assertNotIn("install dav1d", calls)
        self.assertNotIn("reinstall dav1d", calls)

    def test_missing_library_installs(self):
        stdout, calls = self.run_setup()
        self.assertIn("install dav1d", calls)
        self.assertIn("1.5.5", stdout)

    def test_wrong_architecture_reinstalls(self):
        self.installed(arch="arm64")
        stdout, calls = self.run_setup()
        self.assertIn("reinstall dav1d", calls)
        self.assertIn("1.5.5", stdout)

    def test_old_version_reinstalls(self):
        self.installed(version="1.2.0")
        self.assertIn("reinstall dav1d", self.run_setup()[1])

    def test_missing_license_reinstalls(self):
        self.installed(license_text=False)
        self.assertIn("reinstall dav1d", self.run_setup()[1])


if __name__ == "__main__":
    unittest.main()
