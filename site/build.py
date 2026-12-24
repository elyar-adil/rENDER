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
# Verified against the maximum deployment target across all Mach-O files
# in each exact released archive. Never infer requirements for other tags.
MAC_MINIMUM_MACOS = {
    "v0.1.0-preview.2": {"darwin-arm64.zip": "26+"},
    "v0.1.0-preview.3": {"darwin-arm64.zip": "15.0+", "darwin-x64.zip": "14.0+"},
}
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
    """Select the newest real preview with uploaded checksum and at least one package."""
    selected = expected_release(FALLBACK_TAG)
    best = (version_key(FALLBACK_TAG), len(selected["assets"]))
    if not isinstance(releases, list):
        return selected
    for release in releases:
        if not published(release):
            continue
        tag = release.get("tag_name")
        key = version_key(tag)
        if key is None or key < best[0]:
            continue
        candidate = expected_release(tag)
        if release.get("html_url") != candidate["notes"]:
            continue
        entries = release.get("assets")
        if not isinstance(entries, list):
            continue
        actual = {}
        suspicious = False
        for asset in entries:
            if not isinstance(asset, dict):
                continue
            name = asset.get("name")
            url = asset.get("browser_download_url")
            size = asset.get("size")
            if not isinstance(name, str):
                continue
            wanted = candidate["assets"].get(name)
            if wanted is None:
                # Ignore unrelated extra assets, but not a known URL under a
                # different filename (which would be ambiguous metadata).
                if url in candidate["assets"].values():
                    suspicious = True
                continue
            if url != wanted:
                suspicious = True
                continue
            if asset.get("state") == "uploaded" and type(size) is int and size > 0:
                actual[name] = url
        # Never show an empty release or packages lacking the checksum asset.
        if suspicious or "SHA256SUMS.txt" not in actual or len(actual) < 2:
            continue
        # A newer partial preview is intentional, not an excuse to silently
        # download an older archive. Prefer complete metadata for equal tags.
        ranking = (key, len(actual))
        if ranking < best:
            continue
        selected = {**candidate, "assets": actual}
        best = ranking
    return selected


def render(source, selected):
    # The source pages remain direct, functional fallback pages without JS.
    fallback = expected_release(FALLBACK_TAG)
    expected = expected_release(selected["tag"])
    originals = [fallback["notes"], *fallback["assets"].values()]
    replacements = [selected["notes"], *expected["assets"].values()]
    available = set(selected["assets"].values()) | {selected["notes"]}
    for old in originals:
        if source.count(old) != 1:
            raise ValueError(f"Expected exactly one fallback link in the source page: {old}")
    chinese = '<html lang="zh-CN">' in source
    arm_url = next(url for name, url in expected["assets"].items() if name.endswith("-darwin-arm64.zip"))
    missing_arm = arm_url not in available
    incomplete = len(available) != len(replacements)
    # Replace unavailable buttons, never leave a fabricated or old direct link.
    for i, (old, new) in enumerate(zip(originals, replacements, strict=True)):
        if new in available:
            source = source.replace(old, f"@@RELEASE_URL_{i}@@")
            continue
        pattern = (r'<a href="' + re.escape(old) +
                   r'">(<span>[^<]+</span>)<span class="asset-format">[^<]+</span></a>')
        label = "该版本暂未提供" if chinese else "Not in this preview"
        updated, count = re.subn(pattern, lambda match:
            '<span class="asset-unavailable" aria-disabled="true">' + match[1] +
            f'<span class="asset-format">{label}</span></span>', source)
        if count != 1:
            raise ValueError(f"Missing expected platform link element: {old}")
        source = updated
    if source.count(FALLBACK_TAG) != 2:
        raise ValueError("Expected the fallback tag exactly twice: hero and release badge")
    source = source.replace(FALLBACK_TAG, selected["tag"])
    for i, new in enumerate(replacements):
        source = source.replace(f"@@RELEASE_URL_{i}@@", new)
    # Platform-specific floors are exact release evidence, not guesses.
    # A missing archive must never display a requirement or stale download.
    for suffix, minimum in MAC_MINIMUM_MACOS.get(selected["tag"], {}).items():
        asset_url = next(url for name, url in expected["assets"].items() if name.endswith("-" + suffix))
        if asset_url not in available:
            continue
        requirement = f"需要 macOS {minimum}" if chinese else f"Requires macOS {minimum}"
        pattern = r'(<a href="' + re.escape(asset_url) + r'"><span>[^<]+)(</span>)'
        source, count = re.subn(pattern, lambda match: match[1] +
                               f'<small class="asset-requirement">{requirement}</small>' +
                               match[2], source)
        if count != 1:
            raise ValueError(f"Missing released {suffix} link for its system requirement")
    if incomplete:
        old_badge = '<span class="release-tag">公开预览版</span>' if chinese else '<span class="release-tag">Public preview</span>'
        new_badge = ('<span class="release-tag">公开预览版 · 部分平台待提供</span>' if chinese else
                     '<span class="release-tag">Public preview · Partial availability</span>')
        if source.count(old_badge) != 1:
            raise ValueError("Missing public preview badge")
        source = source.replace(old_badge, new_badge)
        all_releases = f'<a href="{REPO}/releases">{"所有版本" if chinese else "All Releases"}</a>'
        if chinese:
            message = '本版本未发布的安装包已明确标注。可前往' + all_releases + '查看旧版。'
            if missing_arm:
                message += f' Apple 芯片用户也可选择 <a href="{fallback["notes"]}">{FALLBACK_TAG}（旧版图标）</a>。'
        else:
            message = 'Unavailable packages are marked above. See ' + all_releases + ' for older versions.'
            if missing_arm:
                message += f' Apple Silicon users can alternatively choose <a href="{fallback["notes"]}">{FALLBACK_TAG} (previous icon)</a>.'
        marker = '      <div class="download-actions">'
        if source.count(marker) != 1:
            raise ValueError("Missing download actions")
        source = source.replace(marker, f'      <p class="availability-note">{message}</p>\n' + marker)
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
