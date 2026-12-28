#!/usr/bin/env python3
"""Package and verify the native rENDER desktop binaries (no release API calls)."""

import argparse
import hashlib
import json
import ntpath
import os
import platform
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import zipfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ICON_DIR = ROOT / "crates/render-browser/assets"
APP_ID = "org.elyar-adil.render"
ICON_SIZES = (16, 32, 48, 64, 128, 256, 512)
TARGETS = {
    "linux-x64": ("Linux", "x86_64"),
    "win32-x64": ("Windows", "x86_64"),
    "darwin-arm64": ("Darwin", "aarch64"),
    "darwin-x64": ("Darwin", "x86_64"),
}
FIXTURE = """<!doctype html><style>
html,body{display:block;margin:0;background:white}
#patch{width:50px;height:40px;background:#17a56b}
</style><div id="patch"></div>"""


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def output(*args):
    return run(*args, capture_output=True, text=True).stdout


def machine():
    return {"amd64": "x86_64", "arm64": "aarch64"}.get(
        platform.machine().lower(), platform.machine().lower()
    )


def check_arch(path, target):
    """Reject mislabeled architectures before archiving."""
    with path.open("rb") as stream:
        header = stream.read(64)
        if target.startswith("linux"):
            require(header[:6] == b"\x7fELF\x02\x01", f"not a little-endian ELF64: {path}")
            require(struct.unpack_from("<H", header, 18)[0] == 62, f"not x86_64: {path}")
        elif target.startswith("win"):
            require(len(header) == 64 and header[:2] == b"MZ", f"not a PE binary: {path}")
            stream.seek(struct.unpack_from("<I", header, 60)[0])
            pe = stream.read(24)
            require(len(pe) == 24 and pe[:6] == b"PE\0\0\x64\x86", f"not x64 PE: {path}")
            expected = {"render-browser.exe": 2, "render-headless.exe": 3}.get(path.name.lower())
            if expected is not None:
                # PE32+ OptionalHeader.Subsystem is a WORD at byte 68.
                optional = stream.read(struct.unpack_from("<H", pe, 20)[0])
                require(len(optional) >= 70 and optional[:2] == b"\x0b\x02",
                        f"missing PE32+ optional header: {path}")
                actual = struct.unpack_from("<H", optional, 68)[0]
                require(actual == expected,
                        f"wrong Windows subsystem for {path.name}: expected {expected}, got {actual}")
        else:
            arch = "arm64" if target.endswith("arm64") else "x86_64"
            run("lipo", path, "-verify_arch", arch)


def collect_notices(destination, metadata):
    """Carry the Cargo-declared licenses and available upstream notice files."""
    shutil.copy2(ROOT / "LICENSE", destination / "LICENSE")
    notices = destination / "third-party-notices"
    notices.mkdir()
    data = json.loads(metadata.read_text(encoding="utf-8"))
    by_id = {pkg["id"]: pkg for pkg in data["packages"]}
    # Only packages reachable from the browser target's normal dependency graph.
    nodes = {item["id"]: item for item in data["resolve"]["nodes"]}
    browser = next(pkg for pkg in data["packages"] if pkg["name"] == "render-browser"
                   and pkg["id"] in data["workspace_members"])
    pending = [browser["id"]]
    seen = set()
    rows = []
    while pending:
        pkg_id = pending.pop()
        if pkg_id in seen:
            continue
        seen.add(pkg_id)
        pkg = by_id[pkg_id]
        for dep in nodes[pkg_id]["deps"]:
            if any(kind["kind"] in (None, "build") for kind in dep["dep_kinds"]):
                pending.append(dep["pkg"])
        if pkg_id in data["workspace_members"]:
            continue
        root = Path(pkg["manifest_path"]).parent
        dest = notices / f'{pkg["name"]}-{pkg["version"]}'
        dest.mkdir()
        files = set()
        if pkg["license_file"]:
            files.add(root / pkg["license_file"])
        for pattern in ("LICENSE*", "COPYING*", "NOTICE*", "COPYRIGHT*", "UNLICENSE*", "license*"):
            files.update(file for file in root.glob(pattern) if file.is_file())
        supplement = ROOT / "tools/desktop-notices" / dest.name
        files.update(file for file in supplement.glob("*") if file.is_file())
        license_files = any(file.name.upper().startswith(("LICENSE", "COPYING", "UNLICENSE")) for file in files)
        if not license_files:
            # Some authors publish a Cargo license declaration but omit the
            # license file. Retain their own manifest/README; never fabricate a
            # copyright notice or claim this is a full legal review.
            files.update(file for file in root.glob("README*") if file.is_file())
            for manifest in (root / "Cargo.toml.orig", root / "Cargo.toml"):
                if manifest.is_file():
                    files.add(manifest)
        for file in sorted(files):
            if file.is_file():
                shutil.copy2(file, dest / file.name)
        rows.append({
            "name": pkg["name"], "version": pkg["version"], "license": pkg["license"],
            "repository": pkg["repository"], "license_text_present": license_files,
            "notice_files": sorted(file.name for file in dest.iterdir()),
        })
    (notices / "packages.json").write_text(
        json.dumps(sorted(rows, key=lambda pkg: (pkg["name"], pkg["version"])), indent=2) + "\n",
        encoding="utf-8",
    )


def package_readme(target, version):
    common = (
        f"rENDER {version} ({target}) — developer desktop preview\n"
        "This archive is not a signed/notarized public release. The included LICENSE applies.\n"
        "No profile or user data is packaged.\n"
    )
    if target.startswith("linux"):
        return common + (
            "Run ./render-browser or install the matching .deb with apt.\n"
            "The portable archive requires compatible glibc, libdav1d7, the X11/Wayland libraries, "
            "and installed Latin/CJK fonts. See repository README.\n"
        )
    if target.startswith("win"):
        return common + "Extract the entire folder, then run render-browser.exe. Keep dav1d.dll next to the executables.\n"
    return common + "Extract and open rENDER.app. It is ad-hoc signed only, not notarized by Apple.\n"


def stage_flat(args, staging, version):
    directory = staging / "rENDER"
    directory.mkdir()
    ext = ".exe" if args.target.startswith("win") else ""
    for name in ("render-browser", "render-headless"):
        source = args.bin_dir / (name + ext)
        check_arch(source, args.target)
        shutil.copy2(source, directory / source.name)
        if args.target.startswith("linux"):
            links = output("ldd", source)
            require("not found" not in links and "libdav1d.so.7" in links,
                    f"missing or incompatible Linux runtime dependencies: {links}")
    if args.target.startswith("linux"):
        shutil.copy2(ICON_DIR / "render-256.png", directory / "render.png")
    if ext:
        require(args.dav1d_library and args.dav1d_license, "Windows requires dav1d DLL and license")
        check_arch(args.dav1d_library, args.target)
        shutil.copy2(args.dav1d_library, directory / "dav1d.dll")
        shutil.copy2(args.dav1d_license, directory / "dav1d-LICENSE.txt")
    collect_notices(directory, args.cargo_metadata)
    (directory / "START-HERE.txt").write_text(package_readme(args.target, version), encoding="utf-8")
    return directory


def linux_deb(directory, out, version):
    """System package: use the distro's dav1d runtime rather than bundling it."""
    deb = directory.parent / "deb"
    bin_dir = deb / "usr/bin"
    docs = deb / "usr/share/doc/render-browser"
    applications = deb / "usr/share/applications"
    controls = deb / "DEBIAN"
    for path in (bin_dir, docs, applications, controls):
        path.mkdir(parents=True)
    for name in ("render-browser", "render-headless"):
        shutil.copy2(directory / name, bin_dir / name)
    shutil.copy2(directory / "LICENSE", docs / "copyright")
    shutil.copy2(directory / "START-HERE.txt", docs / "START-HERE.txt")
    shutil.copytree(directory / "third-party-notices", docs / "third-party-notices")
    for size in ICON_SIZES:
        icons = deb / "usr/share/icons/hicolor" / f"{size}x{size}" / "apps"
        icons.mkdir(parents=True)
        shutil.copy2(ICON_DIR / f"render-{size}.png", icons / f"{APP_ID}.png")
    (applications / f"{APP_ID}.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=rENDER\nComment=Native experimental browser\n"
        f"Exec=render-browser %u\nIcon={APP_ID}\nStartupWMClass={APP_ID}\n"
        "Terminal=false\nCategories=Network;WebBrowser;\n",
        encoding="utf-8",
    )
    glibc = os.confstr("CS_GNU_LIBC_VERSION").split()[-1]
    require(re.fullmatch(r"\d+\.\d+", glibc), f"unrecognized glibc version {glibc}")
    dependencies = [
        f"libc6 (>= {glibc})", "libgcc-s1", "libdav1d7 (>= 1.3.0)",
        "libx11-6", "libx11-xcb1", "libxcb1", "libxcb-shm0", "libxcb-render0",
        "libxext6", "libxcursor1", "libxi6", "libxrandr2", "libxinerama1", "libxfixes3",
        "libxrender1", "libxkbcommon0", "libxkbcommon-x11-0",
        "libwayland-client0", "libwayland-cursor0", "libwayland-egl1", "libegl1", "libgl1",
        "libvulkan1", "fonts-dejavu-core", "fonts-liberation", "fonts-noto-cjk",
    ]
    control = (
        f"Package: render-browser\nVersion: {version}\nArchitecture: amd64\n"
        "Maintainer: rENDER project <noreply@github.com>\n"
        "Section: web\nPriority: optional\n"
        f"Depends: {', '.join(dependencies)}\n"
        "Description: Native experimental Rust browser\n"
        " A self-contained browser engine with native window and headless tools.\n"
    )
    (controls / "control").write_text(control, encoding="utf-8")
    run("dpkg-deb", "--root-owner-group", "--build", deb, out)
    require(output("dpkg-deb", "--field", out, "Architecture").strip() == "amd64", "bad deb arch")
    require(output("dpkg-deb", "--field", out, "Version").strip() == version, "bad deb version")


def mac_dependencies(binary):
    lines = output("otool", "-L", binary).splitlines()[1:]
    return [line.strip().split(" (compatibility version", 1)[0] for line in lines if line.strip()]


def mac_bundle(args, staging, version):
    require(args.dav1d_library and args.dav1d_license, "macOS requires dav1d dylib and license")
    app = staging / "rENDER.app"
    contents = app / "Contents"
    binaries = contents / "MacOS"
    frameworks = contents / "Frameworks"
    resources = contents / "Resources"
    for directory in (binaries, frameworks, resources):
        directory.mkdir(parents=True)
    refs = set()
    for name in ("render-browser", "render-headless"):
        source = args.bin_dir / name
        check_arch(source, args.target)
        shutil.copy2(source, binaries / name)
        candidates = [ref for ref in mac_dependencies(source) if "libdav1d" in ref]
        require(len(candidates) == 1, f"expected one dav1d dependency in {source}: {candidates}")
        refs.add(candidates[0])
    require(len(refs) == 1, f"inconsistent dav1d linkage: {refs}")
    old_ref = refs.pop()
    library_name = Path(old_ref).name
    require(re.fullmatch(r"libdav1d(?:\.\d+)*\.dylib", library_name),
            f"unexpected dav1d library name: {library_name}")
    dylib = frameworks / library_name
    shutil.copy2(args.dav1d_library, dylib)
    check_arch(dylib, args.target)
    run("install_name_tool", "-id", f"@rpath/{library_name}", dylib)
    for name in ("render-browser", "render-headless"):
        run("install_name_tool", "-change", old_ref, f"@loader_path/../Frameworks/{library_name}", binaries / name)
    for binary in (dylib, binaries / "render-browser", binaries / "render-headless"):
        for dependency in mac_dependencies(binary):
            require(dependency.startswith(("/usr/lib/", "/System/Library/"))
                    or dependency in (f"@rpath/{library_name}", f"@loader_path/../Frameworks/{library_name}"),
                    f"unbundled macOS library {dependency} in {binary}")
    collect_notices(resources, args.cargo_metadata)
    shutil.copy2(args.dav1d_license, resources / "dav1d-LICENSE.txt")
    (resources / "START-HERE.txt").write_text(package_readme(args.target, version), encoding="utf-8")
    shutil.copy2(ICON_DIR / "render.icns", resources / "render.icns")
    with (contents / "Info.plist").open("wb") as stream:
        plistlib.dump({
            "CFBundleName": "rENDER", "CFBundleDisplayName": "rENDER",
            "CFBundleIdentifier": APP_ID,
            "CFBundleIconFile": "render.icns",
            "CFBundlePackageType": "APPL", "CFBundleExecutable": "render-browser",
            "CFBundleShortVersionString": version, "CFBundleVersion": version,
            "NSHighResolutionCapable": True,
        }, stream)
    for item in (dylib, binaries / "render-headless", binaries / "render-browser", app):
        run("codesign", "--force", "--sign", "-", "--timestamp=none", item)
    run("codesign", "--verify", "--deep", "--strict", app)
    return app


def icon_png_dimensions(path):
    data = path.read_bytes()
    require(data[:8] == b"\x89PNG\r\n\x1a\n" and data[12:16] == b"IHDR",
            f"not a PNG icon: {path}")
    return struct.unpack_from(">II", data, 16)


def verify_linux_icons(portable, installed):
    require((portable / "render.png").read_bytes() == (ICON_DIR / "render-256.png").read_bytes(),
            "portable archive missing the approved icon")
    desktop = installed / "usr/share/applications" / f"{APP_ID}.desktop"
    entries = desktop.read_text(encoding="utf-8").splitlines()
    require(f"Icon={APP_ID}" in entries and f"StartupWMClass={APP_ID}" in entries
            and "Exec=render-browser %u" in entries, "Linux desktop launcher icon/identity mismatch")
    for size in ICON_SIZES:
        path = installed / "usr/share/icons/hicolor" / f"{size}x{size}" / "apps" / f"{APP_ID}.png"
        require(icon_png_dimensions(path) == (size, size), f"incorrect icon size: {path}")
        require(path.read_bytes() == (ICON_DIR / f"render-{size}.png").read_bytes(),
                f"incorrect icon artwork: {path}")
    return {"hicolor_sizes": list(ICON_SIZES), "desktop_id": APP_ID}


def verify_mac_icon(app):
    contents = app / "Contents"
    with (contents / "Info.plist").open("rb") as stream:
        metadata = plistlib.load(stream)
    require(metadata.get("CFBundleIdentifier") == APP_ID
            and metadata.get("CFBundleIconFile") == "render.icns", "macOS icon metadata missing")
    path = contents / "Resources/render.icns"
    data = path.read_bytes()
    require(data == (ICON_DIR / "render.icns").read_bytes()
            and data[:4] == b"icns" and struct.unpack_from(">I", data, 4)[0] == len(data),
            "macOS bundle icon missing or invalid")
    # The native image service must be able to decode the actual installed icon.
    dimensions = output("sips", "-g", "pixelWidth", "-g", "pixelHeight", path)
    require(re.search(r"pixelWidth: [1-9]\d*", dimensions)
            and re.search(r"pixelHeight: [1-9]\d*", dimensions),
            f"macOS cannot decode bundle icon: {dimensions}")
    return {"bundle_icon": "render.icns"}


def verify_windows_icon(browser):
    # Test the extracted executable through the shell's actual icon extraction
    # API, not an adjacent .ico that Explorer would never use for this exe.
    import ctypes
    from ctypes import wintypes
    shell = ctypes.windll.shell32.ExtractIconExW
    shell.argtypes = (wintypes.LPCWSTR, ctypes.c_int, ctypes.POINTER(wintypes.HICON),
                      ctypes.POINTER(wintypes.HICON), wintypes.UINT)
    shell.restype = wintypes.UINT
    destroy = ctypes.windll.user32.DestroyIcon
    destroy.argtypes = (wintypes.HICON,)
    destroy.restype = wintypes.BOOL
    count = shell(str(browser), -1, None, None, 0)
    require(0 < count < 0xFFFFFFFF, "Windows executable has no icon group")
    large, small = wintypes.HICON(), wintypes.HICON()
    try:
        count = shell(str(browser), 0, ctypes.byref(large), ctypes.byref(small), 1)
        require(0 < count < 0xFFFFFFFF and large and small,
                "Windows shell cannot extract the application icon")
    finally:
        for icon in (large, small):
            if icon:
                destroy(icon)
    return {"executable_shell_icon": True}


def png_rows(path):
    """Decode non-interlaced 8-bit RGB(A) PNG rows for screenshot checks."""
    data = path.read_bytes()
    require(data.startswith(b"\x89PNG\r\n\x1a\n"), f"not a PNG: {path}")
    pos = 8
    compressed = bytearray()
    width = height = channels = 0
    while pos + 12 <= len(data):
        length, kind = struct.unpack_from(">I4s", data, pos)
        chunk = data[pos + 8:pos + 8 + length]
        if kind == b"IHDR":
            width, height, bits, color, compression, filtering, interlace = struct.unpack(">IIBBBBB", chunk)
            require(bits == 8 and color in (2, 6) and (compression, filtering, interlace) == (0, 0, 0),
                    f"unsupported screenshot PNG encoding: {path}")
            channels = 3 if color == 2 else 4
        elif kind == b"IDAT":
            compressed.extend(chunk)
        elif kind == b"IEND":
            break
        pos += length + 12
    require(width > 100 and height >= 100 and channels, f"invalid screenshot dimensions {width}×{height}")
    raw = zlib.decompress(compressed)
    stride = width * channels
    require(len(raw) == height * (stride + 1), "truncated PNG image data")
    def rows():
        previous = bytearray(stride)
        for y in range(height):
            start = y * (stride + 1)
            method = raw[start]
            require(0 <= method <= 4, "invalid PNG filter")
            row = bytearray(raw[start + 1:start + 1 + stride])
            if method:
                for i in range(stride):
                    a = row[i - channels] if i >= channels else 0
                    b = previous[i]
                    c = previous[i - channels] if i >= channels else 0
                    if method == 1:
                        predictor = a
                    elif method == 2:
                        predictor = b
                    elif method == 3:
                        predictor = (a + b) // 2
                    else:
                        p = a + b - c
                        pa, pb, pc = abs(p-a), abs(p-b), abs(p-c)
                        predictor = a if pa <= pb and pa <= pc else b if pb <= pc else c
                    row[i] = (row[i] + predictor) & 255
            yield row
            previous = row
    return width, height, channels, rows()


def png_patch(path, size=None):
    """Assert the renderer's exact green fixture patch in an internal frame."""
    width, height, channels, rows = png_rows(path)
    if size:
        require((width, height) == size, f"unexpected headless size {(width, height)}")
    count = sum(sum(row[i:i+3] == b"\x17\xa5\x6b"
                    for i in range(0, len(row), channels)) for row in rows)
    require(count >= 1000, f"page's green test patch is missing from {path} ({count} pixels)")
    return [width, height, count]


def png_window_corners(path):
    """Check the WindowServer's actual transparent corners, not our frame."""
    width, height, channels, rows = png_rows(path)
    if channels != 4:
        # Some screenshot paths flatten the alpha channel. Such an image
        # cannot prove the outer geometry, irrespective of its visible color.
        return None
    corners = []
    middle = None
    for y, row in enumerate(rows):
        if y in (0, height - 1):
            corners.extend((row[3], row[-1]))
        elif y == height // 2:
            middle = row[(width // 2) * 4 + 3]
    require(middle is not None and middle >= 240,
            f"captured window center is not opaque: {middle}")
    require(all(alpha <= 16 for alpha in corners),
            f"WindowServer window corners are not transparent: {corners}")
    return {"width": width, "height": height, "corner_alpha": corners, "center_alpha": middle}


# These light-mode swatches are the current Palette::new(ChromeTheme::Light)
# values from crates/render-browser/src/chrome.rs. The packaging self-test
# checks that they stay in sync with the product palette. Address hover and
# focus are real paint states, not alternate acceptance tolerances.
WINDOW_CHROME_LIGHT = {
    "tab_strip": (224, 232, 246),
    "toolbar": (246, 247, 249),
    "address": (255, 255, 255),
    "address_hover": (242, 246, 255),
    "address_focused": (255, 255, 255),
    "address_border": (210, 220, 234),
    "accent": (0, 122, 255),
}


def png_window_content(path):
    """Measure visible fixture and both actual browser control rows."""
    width, height, channels, rows = png_rows(path)
    result = {"fixture_green_pixels": 0, "tab_strip_pixels": 0,
              "address_field_pixels": 0, "chrome_ink_pixels": 0,
              "toolbar_pixels": 0, "address_border_pixels": 0,
              "tab_ink_pixels": 0, "toolbar_ink_pixels": 0}
    # The fixture's 50x40 green patch starts at the page's top-left,
    # immediately after the two chrome rows. Its observed first row gives
    # the chrome height even on Retina or when WindowServer fits a window
    # to the available display. Keep the previous top-quarter search and
    # exclude the traffic-light group when measuring browser glyphs.
    bottom = min(height, max(120, height // 4))
    chrome_left = max(8, width // 8)
    left_probe = max(4, width // 100)
    top_rows = []
    green_top = None
    for y, row in enumerate(rows):
        if y >= bottom:
            break
        top_rows.append(row)
        for x in range(width):
            i = x * channels
            if channels == 4 and row[i + 3] < 240:
                continue
            red, green, blue = row[i:i+3]
            if abs(red - 23) <= 24 and abs(green - 165) <= 24 and abs(blue - 107) <= 24:
                result["fixture_green_pixels"] += 1
                # The left edge distinguishes the actual fixture patch
                # from any similarly colored native controls.
                if x < left_probe and green_top is None:
                    green_top = y
    if green_top is None or green_top < 32:
        return result

    # The native Mac layout has a 40-point tab strip and 50-point toolbar;
    # derive their physical split from the observed page origin. Never count
    # the white page itself as the now-white address field.
    tab_bottom = round(green_top * 40 / 90)
    toolbar_height = green_top - tab_bottom
    address_left = max(chrome_left, width // 4)
    address_inner_top = tab_bottom + toolbar_height // 4
    address_inner_bottom = green_top - toolbar_height // 4
    toolbar_swatches = ("toolbar", "address", "address_hover", "address_border", "accent")

    def distance(rgb, expected):
        return max(abs(value - wanted) for value, wanted in zip(rgb, expected))

    for y, row in enumerate(top_rows[:green_top]):
        for x in range(chrome_left, width):
            i = x * channels
            if channels == 4 and row[i + 3] < 240:
                continue
            rgb = row[i:i+3]
            dark = max(rgb) < 170
            if y < tab_bottom:
                if distance(rgb, WINDOW_CHROME_LIGHT["tab_strip"]) <= 7:
                    result["tab_strip_pixels"] += 1
                if dark:
                    result["tab_ink_pixels"] += 1
            else:
                # A single nearest intended swatch avoids overlapping
                # white/toolbar/hover tolerances counting the same area.
                best = min(toolbar_swatches,
                           key=lambda name: distance(rgb, WINDOW_CHROME_LIGHT[name]))
                if distance(rgb, WINDOW_CHROME_LIGHT[best]) <= 7:
                    if best == "toolbar":
                        result["toolbar_pixels"] += 1
                    elif x >= address_left:
                        if best in ("address", "address_hover") and address_inner_top <= y < address_inner_bottom:
                            result["address_field_pixels"] += 1
                        elif best in ("address_border", "accent"):
                            result["address_border_pixels"] += 1
                if dark:
                    result["toolbar_ink_pixels"] += 1
    result["chrome_ink_pixels"] = result["tab_ink_pixels"] + result["toolbar_ink_pixels"]
    return result


def window_content_ready(measurement):
    # Preserve each original threshold and require separated chrome geometry:
    # visible text/icons in both rows, a distinct toolbar and address outline.
    return (measurement["fixture_green_pixels"] >= 300
            and measurement["tab_strip_pixels"] >= 200
            and measurement["address_field_pixels"] >= 200
            and measurement["chrome_ink_pixels"] >= 30
            and measurement["toolbar_pixels"] >= 200
            and measurement["address_border_pixels"] >= 200
            and measurement["tab_ink_pixels"] >= 30
            and measurement["toolbar_ink_pixels"] >= 30)

MACOS_WINDOW_ID_SWIFT = """import Foundation
import CoreGraphics
import Darwin

// This check never requests Screen Recording permission. CI may legitimately
// lack a GUI capture session even while its hidden native-window smoke works.
guard CGPreflightScreenCaptureAccess() else {
    print("no-screen-recording")
    exit(0)
}
guard CommandLine.arguments.count == 2, let pid = Int(CommandLine.arguments[1]) else {
    print("capture-available")
    exit(0)
}
for _ in 0..<40 {
    if let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                kCGNullWindowID) as? [[String: Any]] {
        for window in windows {
            guard let owner = window[kCGWindowOwnerPID as String] as? NSNumber,
                  owner.intValue == pid,
                  let layer = window[kCGWindowLayer as String] as? NSNumber,
                  layer.intValue == 0,
                  let bounds = window[kCGWindowBounds as String] as? [String: Any],
                  let width = bounds["Width"] as? NSNumber,
                  let height = bounds["Height"] as? NSNumber,
                  width.doubleValue > 300, height.doubleValue > 200,
                  let id = window[kCGWindowNumber as String] as? NSNumber else { continue }
            print(id.uint32Value)
            exit(0)
        }
    }
    Thread.sleep(forTimeInterval: 0.25)
}
print("no-onscreen-fixture-window")
"""


class VisibleWindowIncomplete(RuntimeError):
    """A captured real window remained blank or lacked the browser UI."""


def _capture_macos_visible_window(browser, work, fixture, env, helper, *, software=False):
    """Open one visible fixture instance and wait for actual onscreen pixels."""
    def skipped(reason):
        print(f"macOS WindowServer corner capture skipped: {reason}")
        return {"status": "skipped", "reason": reason}

    label = "outer-window-softbuffer-diagnostic" if software else "outer-window"
    capture = work / f"{label}.png"
    log_path = work / f"{label}.log"
    visible_env = dict(env, RENDER_DEBUG_PRESENT="1", RENDER_DEBUG_FRAME="1",
                       RENDER_CHROME_THEME="light")
    if software:
        # Diagnostic contrast only: a working fallback must never turn a
        # failed default Metal presentation check into a successful package.
        visible_env["RENDER_FORCE_SOFTBUFFER"] = "1"
    else:
        visible_env.pop("RENDER_FORCE_SOFTBUFFER", None)
    with log_path.open("wb") as log:
        child = subprocess.Popen([str(browser), str(fixture)], env=visible_env, stdout=log, stderr=log)
        try:
            try:
                result = run("swift", helper, child.pid, capture_output=True, text=True, timeout=45)
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
                require(child.poll() is None, "visible fixture browser exited before WindowServer capture")
                return skipped(f"window discovery unavailable: {error}")
            window_id = result.stdout.strip()
            require(child.poll() is None, "visible fixture browser exited before WindowServer capture")
            if not window_id.isdecimal():
                return skipped(f"could not obtain fixture window ID: {window_id}")
            # Native WindowServer may publish the window before the adapter,
            # render worker or first drawable is ready. Wait for *actual*
            # fixture pixels and native chrome, not merely the opaque frame.
            deadline = time.monotonic() + (18 if software else 35)
            last_content = None
            while time.monotonic() < deadline:
                require(child.poll() is None, "visible fixture browser exited before drawing")
                capture.unlink(missing_ok=True)
                try:
                    run("screencapture", "-x", "-o", "-l", window_id, "-t", "png", capture,
                        capture_output=True, timeout=15)
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
                    capture.unlink(missing_ok=True)
                    if last_content is None:
                        return skipped(f"window-only capture unavailable: {error}")
                    # We already captured this actual window. A later failure
                    # to capture cannot excuse previously observed blank pixels.
                    time.sleep(1)
                    continue
                if not capture.is_file():
                    if last_content is None:
                        return skipped("WindowServer did not produce a window image")
                    time.sleep(1)
                    continue
                geometry = png_window_corners(capture)
                if geometry is None:
                    capture.unlink(missing_ok=True)
                    if last_content is None:
                        return skipped("WindowServer capture did not preserve PNG alpha")
                    time.sleep(1)
                    continue
                last_content = png_window_content(capture)
                print(f"macOS {label} capture: {json.dumps(last_content)}")
                if window_content_ready(last_content):
                    print("Verified actual WindowServer window corners and visible content:",
                          json.dumps({**geometry, **last_content}))
                    print(log_path.read_text(encoding="utf-8", errors="replace")[-12000:])
                    return {"status": "passed", **geometry, **last_content}
                time.sleep(1.5)
            print(f"macOS {label} failed to display fixture/chrome; visible browser log:")
            print(log_path.read_text(encoding="utf-8", errors="replace")[-16000:])
            raise VisibleWindowIncomplete(f"{label} did not display fixture and browser chrome: {last_content}")
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


def macos_outer_window_smoke(browser, work, fixture, env):
    """Check actual composited window shape and visible pixels without screen-wide capture."""
    def skipped(reason):
        print(f"macOS WindowServer corner capture skipped: {reason}")
        return {"status": "skipped", "reason": reason}

    if env.get("CI") != "true" and env.get("RENDER_MACOS_OUTER_SMOKE") != "1":
        return skipped("outer-window capture only in CI or explicit opt-in")
    if not shutil.which("swift") or not shutil.which("screencapture"):
        return skipped("native capture helper unavailable")
    helper = work / "find-fixture-window.swift"
    helper.write_text(MACOS_WINDOW_ID_SWIFT, encoding="utf-8")
    try:
        probe = run("swift", helper, "--preflight", capture_output=True, text=True, timeout=45)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        return skipped(f"could not query WindowServer capture capability: {error}")
    if probe.stdout.strip() != "capture-available":
        return skipped("Screen Recording permission not available")
    try:
        return _capture_macos_visible_window(browser, work, fixture, env, helper)
    except VisibleWindowIncomplete as error:
        # A second isolated software-presenter probe helps distinguish a
        # default Metal surface issue from a capture or application issue.
        # Even if it works, the mandatory default-window check still fails.
        try:
            contrast = _capture_macos_visible_window(browser, work, fixture, env, helper, software=True)
            print("Forced softbuffer diagnostic only:", json.dumps(contrast))
        except (RuntimeError, OSError, subprocess.SubprocessError) as contrast_error:
            print(f"Forced softbuffer diagnostic also failed: {contrast_error}")
        raise error


def smoke_environment(binaries, work, target, environ=None):
    env = dict(os.environ if environ is None else environ)
    windows = target.startswith("win")
    if windows:
        # Windows' environment is case-insensitive, while dict copies of
        # os.environ aren't. Python normally exposes uppercase keys, notably
        # SYSTEMROOT. Canonicalize the child environment before restricting PATH.
        env = {key.upper(): value for key, value in env.items()}
    # Never open a user's existing profile or accidentally pick up build libraries.
    env["RENDER_PROFILE_DIR"] = str(work / "profile")
    for key in ("LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"):
        env.pop(key, None)
    if windows:
        root = env.get("SYSTEMROOT") or env.get("WINDIR")
        require(root and ntpath.isabs(root), "Windows smoke requires an absolute SYSTEMROOT or WINDIR")
        # CreateProcess needs SystemRoot even if the input only exposed WINDIR.
        # The extracted folder and OS runtime directories are sufficient for
        # the smoke; inherited vcpkg/build directories must not mask missing DLLs.
        env["SYSTEMROOT"] = root
        env["PATH"] = ";".join((str(binaries), ntpath.join(root, "System32"), root))
    return env


def smoke(binaries, work, native, target):
    ext = ".exe" if target.startswith("win") else ""
    browser, headless = (binaries / (name + ext) for name in ("render-browser", "render-headless"))
    for binary in (browser, headless):
        check_arch(binary, target)
    env = smoke_environment(binaries, work, target)
    run(browser, "--help", env=env, timeout=60)
    fixture = work / "fixture.html"
    fixture.write_text(FIXTURE, encoding="utf-8")
    image = work / "headless.png"
    result = run(headless, "--url", fixture.as_uri(), "--out", image, "--width", "120",
                 "--height", "100", "--wait-ms", "30000", "--print-health", env=env,
                 timeout=90, capture_output=True, text=True)
    health = json.loads(result.stdout.strip().splitlines()[-1])
    require(health["ready_state"] == "complete" and not health["timed_out"], f"headless page not ready: {health}")
    report = {"headless": png_patch(image, (120, 100)), "native": None}
    if native:
        image = work / "native.png"
        prefix = ["xvfb-run", "-a"] if target.startswith("linux") else []
        run(*prefix, browser, "--screenshot", image, "--screenshot-delay", "7000", fixture, env=env, timeout=90)
        report["native"] = png_patch(image)
        if target.startswith("darwin"):
            report["macos_outer_window"] = macos_outer_window_smoke(browser, work, fixture, env)
    print("Verified screenshot dimensions and green page pixels:", json.dumps(report))
    return report


def write_portable_zip(directory, archive):
    """Accept vendored files whose reproducible-build mtime predates DOS ZIP."""
    # vcpkg and Cargo cache artifacts can intentionally have an epoch mtime.
    # Clamp out-of-range ZIP timestamps rather than dropping the DLL/notices or
    # changing their contents; archive integrity and native smoke still apply.
    with zipfile.ZipFile(
        archive, "w", compression=zipfile.ZIP_DEFLATED, strict_timestamps=False
    ) as bundle:
        for file in sorted(directory.rglob("*")):
            if file.is_file():
                bundle.write(file, file.relative_to(directory.parent))


def package(args):
    require((platform.system(), machine()) == TARGETS[args.target],
            f"{args.target} must be built on its native OS/architecture (got {platform.system()} {machine()})")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    require(re.fullmatch(r"\d+\.\d+\.\d+", version), f"invalid release version: {version}")
    args.out.mkdir(parents=True, exist_ok=True)
    prefix = f"rENDER-{version}-{args.target}"
    result_files = []
    with tempfile.TemporaryDirectory(prefix="render-desktop-") as temporary:
        staging = Path(temporary)
        if args.target.startswith("darwin"):
            app = mac_bundle(args, staging, version)
            archive = args.out / (prefix + ".zip")
            run("ditto", "-c", "-k", "--keepParent", app, archive)
            extracted = staging / "extracted"
            run("ditto", "-x", "-k", archive, extracted)
            installed_app = extracted / app.name
            run("codesign", "--verify", "--deep", "--strict", installed_app)
            icon_report = verify_mac_icon(installed_app)
            binaries = installed_app / "Contents/MacOS"
        else:
            directory = stage_flat(args, staging, version)
            extracted = staging / "extracted"
            extracted.mkdir()
            if args.target.startswith("linux"):
                archive = args.out / (prefix + ".tar.gz")
                with tarfile.open(archive, "w:gz") as bundle:
                    bundle.add(directory, arcname=directory.name)
                with tarfile.open(archive, "r:gz") as bundle:
                    bundle.extractall(extracted, filter="data")
                deb = args.out / (prefix + ".deb")
                linux_deb(directory, deb, version)
                installed = staging / "installed-deb"
                run("dpkg-deb", "-x", deb, installed)
                for name in ("render-browser", "render-headless"):
                    require((installed / "usr/bin" / name).read_bytes() == (extracted / directory.name / name).read_bytes(),
                            f"deb executable differs from portable archive: {name}")
                icon_report = verify_linux_icons(extracted / directory.name, installed)
                result_files.append(deb)
            else:
                archive = args.out / (prefix + ".zip")
                write_portable_zip(directory, archive)
                with zipfile.ZipFile(archive) as bundle:
                    require(bundle.testzip() is None, "corrupt zip")
                    bundle.extractall(extracted)
            binaries = extracted / directory.name
            if args.target.startswith("win"):
                icon_report = verify_windows_icon(binaries / "render-browser.exe")
        result_files.append(archive)
        work = staging / "smoke"
        work.mkdir()
        report = smoke(binaries, work, args.native_smoke, args.target)
        report["icon"] = icon_report
        for screenshot in ("headless.png", "native.png", "outer-window.png"):
            if (work / screenshot).is_file():
                shutil.copy2(work / screenshot, args.out / f"{prefix}-{screenshot}")
    checksum = args.out / "SHA256SUMS.txt"
    lines = []
    for file in sorted(result_files):
        with file.open("rb") as stream:
            lines.append(f"{hashlib.file_digest(stream, 'sha256').hexdigest()}  {file.name}\n")
    checksum.write_text("".join(lines), encoding="utf-8")
    (args.out / "smoke.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Packaged:", ", ".join(str(file) for file in result_files))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--out", type=Path, default=ROOT / "release")
    parser.add_argument("--cargo-metadata", type=Path, required=True)
    parser.add_argument("--dav1d-library", type=Path)
    parser.add_argument("--dav1d-license", type=Path)
    parser.add_argument("--native-smoke", action="store_true", help="also launch real native browser and verify PNG")
    args = parser.parse_args()
    for name in ("bin_dir", "out", "cargo_metadata", "dav1d_library", "dav1d_license"):
        path = getattr(args, name)
        if path:
            setattr(args, name, path.resolve())
    package(args)


if __name__ == "__main__":
    main()
