#!/usr/bin/env python3
"""Discover every local rel=match pair in a pinned WPT area; no support filtering."""

import argparse
import posixpath
import subprocess
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit

REVISION = "c7fdee80f3f17b4e9813964916afdfd57ace863f"
HTML_SUFFIXES = {".html", ".htm", ".xhtml", ".xht"}


class ReferenceLinks(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.matches = []
        self.mismatches = 0

    def handle_starttag(self, tag, attrs):
        if tag != "link":
            return
        attrs = dict(attrs)
        relations = (attrs.get("rel") or "").lower().split()
        if "match" in relations:
            self.matches.append(attrs.get("href"))
        if "mismatch" in relations:
            self.mismatches += 1


def resolve_reference(root, test, href):
    if not href:
        raise ValueError(f"missing reference href in {test}")
    url = urlsplit(href)
    if url.scheme or url.netloc or url.query or url.fragment:
        raise ValueError(f"non-local or server-dependent reference: {test} -> {href}")
    relative = (
        unquote(url.path.lstrip("/"))
        if url.path.startswith("/")
        else posixpath.normpath(posixpath.join(posixpath.dirname(test), unquote(url.path)))
    )
    path = (root / relative).resolve(strict=True)
    if not path.is_relative_to(root) or not path.is_file():
        raise ValueError(f"reference outside pinned checkout: {test} -> {href}")
    return path.relative_to(root).as_posix()


def discover(root, area):
    root = root.resolve(strict=True)
    actual = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    marker = (root / ".render-revision").read_text().strip()
    if (actual, marker) != (REVISION, REVISION):
        raise ValueError(f"incorrect WPT revision: HEAD={actual}, marker={marker}")
    area = Path(area)
    if area.is_absolute() or ".." in area.parts:
        raise ValueError("area must be relative to the official checkout")
    # Enumerate the Git tree, not merely the sparse filesystem: a forgotten
    # directory or missing test can never silently shrink the selected suite.
    names = subprocess.check_output(
        ["git", "-C", str(root), "ls-tree", "-rz", "--name-only", "HEAD", "--", area.as_posix()]
    ).decode("utf-8").split("\0")
    tests = [name for name in names if Path(name).suffix.lower() in HTML_SUFFIXES]
    pairs = []
    mismatch_links = 0
    for name in sorted(tests):
        path = (root / name).resolve(strict=True)
        if not path.is_relative_to(root) or not path.is_file():
            raise ValueError(f"missing/invalid selected WPT file: {name}")
        links = ReferenceLinks()
        links.feed(path.read_text(encoding="utf-8"))
        mismatch_links += links.mismatches
        if len(links.matches) > 1:
            # The current pair runner does not implement WPT's alternative
            # references semantics. Do not mis-score this test as independent
            # required matches or silently choose one.
            raise ValueError(f"multiple match references need a wider runner: {name}")
        for href in links.matches:
            pairs.append((name, resolve_reference(root, name, href)))
    if not pairs or len(pairs) != len(set(pairs)):
        raise ValueError("selected WPT match manifest is empty or duplicate")
    return sorted(pairs), len(tests), mismatch_links


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--area", required=True)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    pairs, candidates, mismatch_links = discover(args.root, args.area)
    args.output.write_text(
        "".join(f"{test}\t{reference}\n" for test, reference in pairs), encoding="utf-8"
    )
    print(
        f"WPT_MANIFEST revision={REVISION} area={args.area} "
        f"html_files={candidates} match_pairs={len(pairs)} "
        f"mismatch_links_not_in_match_runner={mismatch_links}"
    )


if __name__ == "__main__":
    main()
