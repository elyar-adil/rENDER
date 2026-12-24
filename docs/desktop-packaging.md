# Native desktop packaging

The [Desktop builds workflow](../.github/workflows/desktop.yml) builds rENDER's
own Rust desktop and headless binaries (no Electron or system WebView). Run it
manually from Actions, or push a version tag; a master change to packaging files
or the locked dependency graph, browser window or icon assets also runs it. It only uploads Actions artifacts and has read-only repository
permission. It does not create tags, draft/published releases, installers with
a paid signing identity, or Apple notarization.

A successful run contains the following platform artifacts. Extract the outer
Actions download ZIP first.

| Artifact | Package(s) | Install / launch |
| --- | --- | --- |
| `rENDER-linux-x64` | `.deb` and portable `.tar.gz` | Install the .deb with `sudo apt install ./rENDER-<version>-linux-x64.deb` on Ubuntu 24.04+ (or compatible distro); launch from applications or `render-browser`. Or extract tarball and run `./rENDER/render-browser` when system dependencies are available. |
| `rENDER-win32-x64` | portable `.zip` | Extract entire folder; launch `rENDER/render-browser.exe`. The bundled `dav1d.dll` must stay beside both executables. |
| `rENDER-darwin-arm64` | `.app.zip` | Unzip and open or move `rENDER.app` to Applications on Apple Silicon. |
| `rENDER-darwin-x64` | `.app.zip` | Unzip and open or move `rENDER.app` to Applications on Intel macOS. |

The packages contain `render-headless` for scripted PNG rendering, the project
license and the target Cargo dependency license metadata/available notice files.
Linux packages use the system's libdav1d ABI 7; `.deb` declares the required
runtime packages and fonts. The portable tarball requires them separately. The
native macOS and Windows packages bundle the appropriate dav1d library and its
license. Every package uses the approved rENDER artwork: macOS ships a
multi-resolution ICNS in the app bundle, Windows embeds a multi-resolution ICO
in the browser executable and sets the taskbar/window icons, and Linux installs
a hicolor theme icon with a matching desktop application ID (the portable
archive also carries a PNG). The icon assets are checked in, so ordinary builds
have no Python/Pillow dependency. To replace them with new approved square
artwork, install Pillow and run `python3 tools/generate_desktop_icons.py new-logo.png`.
The native Linux/Windows window icon is embedded,
so launching the portable executable does not require the icon asset next to it.

These are preview builds, not signed distribution releases. Mac app bundles
are ad-hoc signed with their relocated dylib, but **not** Apple Developer ID
signed or notarized. Windows executables are unsigned. OS warning dialogs may
therefore occur; this workflow does not disable OS security features.

## Reproduce locally

On the target OS, install Rust stable and the platform's native AVIF
prerequisites (see repository README). No cross-compilation is performed.

On Linux, for example:

```sh
sudo apt install pkg-config libdav1d-dev xvfb xauth fonts-dejavu-core fonts-liberation fonts-noto-cjk
cargo build --locked --release -p render-browser --bin render-browser --bin render-headless
cargo metadata --locked --format-version 1 --filter-platform x86_64-unknown-linux-gnu > desktop-metadata.json
python3 tools/test_package_desktop.py
python3 tools/package_desktop.py linux-x64 --bin-dir target/release --cargo-metadata desktop-metadata.json --native-smoke
```

The renderer's Linux desktop surface also needs the X11 or Wayland runtime
libraries and a working display. On a machine without a display server or
Xvfb, omit `--native-smoke` to perform the headless package test only; do not
claim the real window launch passed. The macOS CI step reuses the runner's installed dav1d when it has the required ABI,
matching native architecture and copyright file (no unnecessary Homebrew upgrade);
it installs/reinstalls only when the existing installation cannot satisfy these checks.
Windows/macOS require explicit
`--dav1d-library` and `--dav1d-license`; the workflow shows native setup.

## Verification contract

The packager rejects a mislabeled native binary architecture, verifies archive
extraction (including .deb executable parity, ZIP integrity, and macOS bundle
signature), runs the extracted native executable with `--help`, then renders a
local HTML fixture via the extracted headless executable. It checks the complete
page state, PNG dimensions and exact colored content pixels; the
`--native-smoke` path additionally opens the real native desktop shell and checks
its composed screenshot. On macOS the real winit window must report a titled,
resizable native window with enabled system close/minimize/zoom buttons; a
borderless-window regression fails the screenshot run. The compact tab strip
retains a transparent full-size AppKit titlebar, reserves the leading control
area, and lets the OS own the rounded outline, shadow, window resizing and
fullscreen button. The smoke PNG is the internal client raster, not a
WindowServer capture: it validates page/chrome content, not the system's
outer corner pixels or traffic-light artwork. For macOS CI (or explicit
`RENDER_MACOS_OUTER_SMOKE=1`), a separate visible fixture instance is
optionally captured by its own WindowServer window ID, without shadows or
desktop pixels. If Screen Recording access and RGBA output are available,
`outer-window.png` must have four transparent outer corners, an opaque
center, a visibly rendered green fixture patch and the tab/address chrome
itself. Capture waits for actual painted pixels rather than treating an empty
window as rendered. If the default presenter leaves a blank captured window,
a forced-softbuffer contrast can diagnose the issue but never rescue the
mandatory default visible-content assertion. If Screen Recording access or
the ability to capture RGBA is unavailable, the report records a skipped
capture reason, not a pass.
CI requests both mandatory smoke paths on each OS, using Xvfb on Linux. Every artifact carries the actual smoke PNGs, a JSON result and
`SHA256SUMS.txt` for its downloadable package files. An incomplete or failed
smoke test fails packaging rather than uploading apparently successful builds.

The workflow does not run the full WPT/test262 conformance corpora; those remain
separate gates in the Rust Core workflow. A successful desktop smoke is not a
claim of full browser compatibility.
