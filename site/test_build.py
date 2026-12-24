"""Fixtures, not unpublished release claims; test both static locales."""
from copy import deepcopy
from html.parser import HTMLParser
from pathlib import Path
import tempfile
import unittest
from urllib.parse import urlparse

from build import FALLBACK_TAG, build, expected_release, select_release


def fixture(tag):
    valid = expected_release(tag)
    return {
        "tag_name": tag,
        "draft": False,
        "prerelease": True,
        "published_at": "2026-12-24T00:00:00Z",
        "html_url": valid["notes"],
        "assets": [
            {"name": name, "browser_download_url": url, "state": "uploaded", "size": 100}
            for name, url in valid["assets"].items()
        ],
    }


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []
        self.ids = set()
        self.lang = ""

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "html":
            self.lang = attrs["lang"]
        if "id" in attrs:
            self.ids.add(attrs["id"])
        self.links.extend(attrs[key] for key in ("href", "src") if key in attrs)


class BuildTests(unittest.TestCase):
    def test_missing_api(self):
        for value in (None, [], {}, {"message": "API limit"}, "bad", [None, {}]):
            with self.subTest(value=value):
                self.assertEqual(select_release(value)["tag"], FALLBACK_TAG)

    def test_newest_complete_preview(self):
        self.assertEqual(select_release([
            fixture(FALLBACK_TAG), fixture("v0.1.0-preview.9"), fixture("v0.1.0-preview.10"),
            fixture("v0.2.0-preview.1"), fixture("v0.1.0-preview.99"),
        ])["tag"], "v0.2.0-preview.1")

    def test_same_version_package_names(self):
        picked = select_release([fixture("v0.1.0-preview.2")])
        self.assertEqual(picked["tag"], "v0.1.0-preview.2")
        self.assertIn("rENDER-0.1.0-darwin-arm64.zip", picked["assets"])

    def test_no_downgrade(self):
        self.assertEqual(select_release([fixture("v0.0.9-preview.9")])["tag"], FALLBACK_TAG)

    def test_ignore_missing_each_of_six_assets(self):
        whole = fixture("v0.1.0-preview.9")
        for i in range(6):
            with self.subTest(asset=i):
                wrong = deepcopy(whole)
                wrong["assets"].pop(i)
                self.assertEqual(select_release([wrong, fixture("v0.1.0-preview.2")])["tag"], "v0.1.0-preview.2")

    def test_ignore_non_public_or_not_preview(self):
        for field, value in (
            ("draft", True), ("draft", None), ("prerelease", False),
            ("published_at", None), ("published_at", ""), ("published_at", "invalid"),
            ("tag_name", "main"), ("tag_name", "v0.1.0"), ("tag_name", "bad/../../"),
            ("html_url", "https://evil.invalid/"),
        ):
            wrong = fixture("v0.1.0-preview.9")
            wrong[field] = value
            with self.subTest(field=field, value=value):
                self.assertEqual(select_release([wrong])["tag"], FALLBACK_TAG)

    def test_reject_bad_asset_metadata(self):
        for field, value in (
            ("state", "new"), ("size", 0), ("size", True), ("size", "100"),
            ("browser_download_url", "https://evil.invalid/file"),
            ("name", "wrong.zip"),
        ):
            wrong = fixture("v0.1.0-preview.9")
            wrong["assets"][0][field] = value
            with self.subTest(field=field, value=value):
                self.assertEqual(select_release([wrong])["tag"], FALLBACK_TAG)

    def test_build_both_languages_and_project_relative_assets(self):
        for tag in (FALLBACK_TAG, "v0.1.0-preview.2", "v0.2.3-preview.4"):
            with self.subTest(tag=tag), tempfile.TemporaryDirectory() as temp:
                output = Path(temp) / "_site"
                selected = build(output, [fixture(tag)])
                for relative, lang in (("index.html", "en"), ("zh/index.html", "zh-CN")):
                    path = output / relative
                    text = path.read_text(encoding="utf-8")
                    parser = Page()
                    parser.feed(text)
                    self.assertEqual(parser.lang, lang)
                    self.assertIn(f"<strong>{tag}</strong>", text)
                    self.assertIn(selected["notes"], parser.links)
                    downloads = {link for link in parser.links if "/releases/download/" in link}
                    self.assertEqual(downloads, set(selected["assets"].values()))
                    self.assertIn(tag, text.split('class="caption">')[1].split("</p>")[0])
                    for link in parser.links:
                        u = urlparse(link)
                        if u.scheme:
                            self.assertEqual(u.netloc, "github.com")
                        elif link.startswith("#"):
                            self.assertIn(u.fragment, parser.ids)
                        else:
                            local = (path.parent / u.path).resolve()
                            self.assertTrue(local.is_relative_to(output.resolve()))
                            self.assertTrue((local / "index.html" if local.is_dir() else local).is_file(), link)
                    if tag != FALLBACK_TAG:
                        self.assertNotIn(FALLBACK_TAG, text)
                self.assertEqual({str(p.relative_to(output)) for p in output.rglob("*") if p.is_file()},
                                 {".nojekyll", "index.html", "zh/index.html", "style.css", "lang.js", "mark.webp"})


if __name__ == "__main__":
    unittest.main()
