#!/usr/bin/env bash
# Reuse the native runner's installed AVIF library when compatible.
set -euo pipefail
export HOMEBREW_NO_AUTO_UPDATE=1
arch="$(uname -m)"
case "$arch" in
  arm64|x86_64) ;;
  *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
esac

if ! command -v pkg-config >/dev/null 2>&1; then
  brew install pkg-config
fi

probe_dav1d() {
  prefix="$(brew --prefix dav1d 2>/dev/null)" || return 1
  test -f "$prefix/lib/libdav1d.dylib" || return 1
  test -f "$prefix/lib/pkgconfig/dav1d.pc" || return 1
  PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --atleast-version=1.3.0 dav1d || return 1
  lipo "$prefix/lib/libdav1d.dylib" -verify_arch "$arch" || return 1
  license="$(find -L "$prefix" -type f \( -iname 'COPYING*' -o -iname 'LICENSE*' \) -print -quit)" || return 1
  test -n "$license" && test -s "$license" || return 1
  grep -qi 'Redistribution and use' "$license" || return 1
}

if probe_dav1d; then
  echo "Using compatible preinstalled dav1d; no Homebrew upgrade needed."
else
  echo "Compatible native dav1d unavailable; installing/reinstalling."
  if brew list --versions dav1d | grep -q '^dav1d '; then
    brew reinstall dav1d
  else
    brew install dav1d
  fi
  if ! probe_dav1d; then
    echo "dav1d must provide >= 1.3.0, matching native dylib architecture, pkg-config metadata and its license." >&2
    exit 1
  fi
fi
PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --modversion dav1d
{
  echo "PKG_CONFIG_PATH=$prefix/lib/pkgconfig"
  echo "DAV1D_LIBRARY=$prefix/lib/libdav1d.dylib"
  echo "DAV1D_LICENSE=$license"
  echo "RUSTFLAGS=-C link-arg=-Wl,-headerpad_max_install_names"
} >> "$GITHUB_ENV"
