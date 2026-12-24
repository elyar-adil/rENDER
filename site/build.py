#!/usr/bin/env python3
"""Build both static Pages locales from one verified public preview release."""
import argparse
from datetime import datetime
import json
from pathlib import Path
import re
import shutil

ROOT = Path(__file__).resolve().parent
REPO = "https://github.com/elyar-adil/rENDER"
TAG = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)-preview\.([1-9][0-9]*)\Z")
# A real, previously verified public prerelease, never the current Cargo version.
FALLBACK_TAG = "v0.1.0-preview.1"
PLATFORM_SUFFIXES = (
    "darwin-arm64.zip", "darwin-x64.zip", "win32-x64.zip",
    "linux-x64.deb", "linux-x64.tar.gz",
)


def version_key(tag):
    match = TAG.fullmatch(tag) if isinstance(tag, str) else None
    if match is None:
        return None
    return tuple(int(part) for part in match.groups())


def expected_release(tag):
    key = version_key(tag)
    if key is None:
        raise ValueError(f"Invalid preview tag: {tag!r}")
    version = ".".join(str(part) for part in key[:3])
    names = [f"rENDER-{version}-{suffix}" for suffix in PLATFORM_SUFFIXES]
    names.append("SHA256SUMS.txt")
    return {
        "tag": tag,
        "notes": f"{REPO}/releases/tag/{tag}",
        "assets": {name: f"{REPO}/releases/download/{tag}/{name}" for name in names},
    }


def published(release):
    if not isinstance(release, dict) or release.get("draft") is not False or release.get("prerelease") is not True:
        return False
    timestamp = release.get("published_at")
    if not isinstance(timestamp, str):
        return False
    try:
        return datetime.fromisoformat(timestamp.replace("Z", "+00:00")).tzinfo is not None
    except ValueError:
        return False


def select_release(releases):
    """Accept only published preview tags containing all six exact uploaded assets."""
    selected = expected_release(FALLBACK_TAG)
    best = version_key(FALLBACK_TAG)
    if not isinstance(releases, list):
        return selected
    for release in releases:
        if not published(release):
            continue
        tag = release.get("tag_name")
        key = version_key(tag)
        if key is None or key < best:
            continue
        candidate = expected_release(tag)
        if release.get("html_url") != candidate["notes"]:
            continue
        entries = release.get("assets")
        if not isinstance(entries, list):
            continue
        actual = {}
        for asset in entries:
            if not isinstance(asset, dict):
                continue
            name = asset.get("name")
            url = asset.get("browser_download_url")
            size = asset.get("size")
            if (isinstance(name, str) and candidate["assets"].get(name) == url
                    and isinstance(url, str) and asset.get("state") == "uploaded"
                    and type(size) is int and size > 0):
                actual[name] = url
        if actual != candidate["assets"]:
            continue
        selected, best = candidate, key
    return selected


def render(source, selected):
    # Both source pages are themselves valid fallback pages without JS/network.
    # Replace the verified fallback links by suffix, then the two visible tags.
    fallback = expected_release(FALLBACK_TAG)
    originals = [fallback["notes"], *fallback["assets"].values()]
    replacements = [selected["notes"], *selected["assets"].values()]
    for old in originals:
        if source.count(old) != 1:
            raise ValueError(f"Expected exactly one fallback link in the source page: {old}")
    # Separate the links from badge text before replacing the latter: otherwise
    # an updated tag with the same package version could corrupt asset names.
    for i, old in enumerate(originals):
        source = source.replace(old, f"@@RELEASE_URL_{i}@@")
    if source.count(FALLBACK_TAG) != 2:
        raise ValueError("Expected the fallback tag exactly twice: hero and release badge")
    source = source.replace(FALLBACK_TAG, selected["tag"])
    for i, new in enumerate(replacements):
        source = source.replace(f"@@RELEASE_URL_{i}@@", new)
    return source


def build(output, releases=None):
    selected = select_release(releases)
    output = Path(output)
    output.mkdir(parents=True, exist_ok=True)
    for relative in ("index.html", "zh/index.html"):
        target = output / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        source = (ROOT / relative).read_text(encoding="utf-8")
        target.write_text(render(source, selected), encoding="utf-8")
    for relative in ("style.css", "lang.js", "mark.webp"):
        shutil.copyfile(ROOT / relative, output / relative)
    (output / ".nojekyll").touch()
    print(f"Built rENDER Pages for {selected['tag']}")
    return selected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--release-json", type=Path)
    args = parser.parse_args()
    data = None
    if args.release_json:
        try:
            data = json.loads(args.release_json.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            print(f"Release metadata unavailable. Using verified {FALLBACK_TAG}.")
    build(args.output, data)


if __name__ == "__main__":
    main()
