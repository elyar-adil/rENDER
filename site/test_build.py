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

    def test_latest_partial_platforms(self):
        whole = fixture("v0.1.0-preview.9")
        for i in range(5):
            with self.subTest(asset=i):
                partial = deepcopy(whole)
                absent = partial["assets"].pop(i)["name"]
                picked = select_release([partial, fixture("v0.1.0-preview.2")])
                self.assertEqual(picked["tag"], "v0.1.0-preview.9")
                self.assertEqual(len(picked["assets"]), 5)
                self.assertNotIn(absent, picked["assets"])

    def test_checksum_required_and_at_least_one_package(self):
        whole = fixture("v0.1.0-preview.9")
        for entries in (whole["assets"][:-1], whole["assets"][-1:], []):
            wrong = dict(whole, assets=entries)
            self.assertEqual(select_release([wrong])["tag"], FALLBACK_TAG)

    def test_complete_preferred_for_same_tag_regardless_of_order(self):
        full = fixture("v0.1.0-preview.9")
        partial = deepcopy(full)
        partial["assets"].pop(0)
        for entries in ([partial, full], [full, partial]):
            picked = select_release(entries)
            self.assertEqual(len(picked["assets"]), 6)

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

    def test_unuploaded_or_empty_asset_is_not_linked(self):
        for field, value in (("state", "new"), ("size", 0), ("size", True), ("size", "100")):
            partial = fixture("v0.1.0-preview.9")
            bad = partial["assets"][0]["name"]
            partial["assets"][0][field] = value
            with self.subTest(field=field, value=value):
                picked = select_release([partial])
                self.assertEqual(picked["tag"], "v0.1.0-preview.9")
                self.assertNotIn(bad, picked["assets"])

    def test_reject_spoofed_asset_metadata(self):
        for field, value in (("browser_download_url", "https://evil.invalid/file"), ("name", "wrong.zip")):
            wrong = fixture("v0.1.0-preview.9")
            wrong["assets"][0][field] = value
            with self.subTest(field=field, value=value):
                self.assertEqual(select_release([wrong])["tag"], FALLBACK_TAG)

    def test_partial_build_then_add_same_tag_arm(self):
        full = fixture("v0.1.0-preview.2")
        partial = deepcopy(full)
        absent = partial["assets"].pop(0)["browser_download_url"]
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "_site"
            for entries, missing in (([partial], True), ([full], False)):
                selected = build(output, entries)
                self.assertEqual(selected["tag"], "v0.1.0-preview.2")
                for relative, unavailable in (("index.html", "Not in this preview"), ("zh/index.html", "该版本暂未提供")):
                    text = (output / relative).read_text(encoding="utf-8")
                    parser = Page()
                    parser.feed(text)
                    self.assertEqual({link for link in parser.links if "/releases/download/" in link},
                                     set(selected["assets"].values()))
                    self.assertEqual(absent not in parser.links, missing)
                    self.assertEqual(unavailable in text, missing)
                    self.assertEqual('class="asset-unavailable"' in text, missing)
                    self.assertEqual('class="availability-note"' in text, missing)
                    self.assertNotIn("/releases/download/" + FALLBACK_TAG + "/", text)
                    if missing:
                        self.assertIn(expected_release(FALLBACK_TAG)["notes"], parser.links)
                    else:
                        self.assertNotIn(expected_release(FALLBACK_TAG)["notes"], parser.links)

    def test_arm_requirement_only_on_verified_preview_archive(self):
        full = fixture("v0.1.0-preview.2")
        partial = deepcopy(full)
        partial["assets"].pop(0)
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "_site"
            for entries, required in (([full], True), ([partial], False),
                                      ([fixture(FALLBACK_TAG)], False),
                                      ([fixture("v0.1.0-preview.3")], False)):
                build(output, entries)
                for relative, label in (("index.html", "Requires macOS 26+"),
                                        ("zh/index.html", "需要 macOS 26+")):
                    self.assertEqual(label in (output / relative).read_text(encoding="utf-8"), required)

    def test_preview3_minimum_os_bound_to_exact_archives(self):
        full = fixture("v0.1.0-preview.3")
        for missing in (None, "darwin-arm64.zip", "darwin-x64.zip"):
            candidate = deepcopy(full)
            if missing is not None:
                candidate["assets"] = [a for a in candidate["assets"] if not a["name"].endswith(missing)]
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as temp:
                output = Path(temp) / "_site"
                selected = build(output, [candidate])
                for relative, prefix in (("index.html", "Requires macOS "), ("zh/index.html", "需要 macOS ")):
                    text = (output / relative).read_text(encoding="utf-8")
                    parser = Page()
                    parser.feed(text)
                    self.assertEqual({link for link in parser.links if "/releases/download/" in link},
                                     set(selected["assets"].values()))
                    for suffix, version in (("darwin-arm64.zip", "15.0+"), ("darwin-x64.zip", "14.0+")):
                        label = prefix + version
                        self.assertEqual(label in text, missing != suffix)
                        if missing != suffix:
                            url = next(u for n, u in selected["assets"].items() if n.endswith(suffix))
                            anchor = text.split(f'<a href="{url}">', 1)[1].split("</a>", 1)[0]
                            self.assertIn(label, anchor)
                    self.assertNotIn(prefix + "26+", text)
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp)
            build(output, [fixture("v0.1.0-preview.4")])
            for relative in ("index.html", "zh/index.html"):
                text = (output / relative).read_text(encoding="utf-8")
                self.assertNotIn('class="asset-requirement"', text)

    def test_build_both_languages_and_project_relative_assets(self):
        for tag in (FALLBACK_TAG, "v0.1.0-preview.2", "v0.1.0-preview.3", "v0.2.3-preview.4"):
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
