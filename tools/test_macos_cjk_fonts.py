#!/usr/bin/env python3
"""Check the real release headless font path on the macOS system being packaged.

This intentionally uses no external pages or downloaded fonts. A CI runner
without a genuine SC weight pair is reported as an environmental limitation,
not a successful real-face verification.
"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


HTML = """<!doctype html><meta charset="utf-8">
<style>
html,body{margin:0;background:white}
body{font-family:-apple-system,BlinkMacSystemFont,"Helvetica Neue",sans-serif}
p{font-size:18px;line-height:1.6;margin:4px}
.regular{font-weight:400}.semibold{font-weight:600}
</style>
<p class="regular">Rendering 中文汉字，字体测试。</p>
<p class="semibold">Rendering 中文汉字，字体测试。</p>
"""
FACE = re.compile(
    r"font-backend CJK family=(?P<family>.*?) weight=(?P<weight>\d+) style=Normal "
)
MATCH = re.compile(
    r"font-backend selected codepoint=U\+(?P<codepoint>[0-9A-F]+) "
    r"requested_weight=(?P<requested>\d+) actual_weight=(?P<weight>\d+) "
    r"synthetic_weight=(?P<synthetic>true|false) index=(?P<index>\d+) "
    r"path=(?P<path>.+)"
)


def faces_in(log):
    families = {}
    for face in FACE.finditer(log):
        families.setdefault(face["family"], set()).add(int(face["weight"]))
    return families


def paired_families(families):
    return {
        family
        for family, weights in families.items()
        if any(300 <= weight <= 500 for weight in weights)
        and any(weight >= 600 for weight in weights)
    }


def validate(log):
    paired = paired_families(faces_in(log))
    matches = [
        match.groupdict()
        for match in MATCH.finditer(log)
        if match["codepoint"] == f"{ord('汉'):04X}"
    ]
    for match in matches:
        print("CJK glyph selection:", json.dumps(match, ensure_ascii=False))
    if not paired:
        print("CJK REAL-WEIGHT SKIP: this host has no discovered SC family with both weights")
        return False
    by_request = {
        request: [match for match in matches if match["requested"] == request]
        for request in ("400", "600")
    }
    assert by_request["400"] and by_request["600"], "missing selected Han glyph"
    # Compare real selected matches against the exact discovered metadata;
    # a logged font path alone does not prove the selected TTC member or weight.
    discovered = re.findall(
        r"font-backend CJK family=.*? weight=(\d+) style=.*? (/.+?) index=(\d+)", log
    )
    genuine = {(weight, path, index)
               for weight, path, index in discovered}
    for request, entries in by_request.items():
        for match in entries:
            assert match["synthetic"] == "false", f"unexpected synthesis: {match}"
            assert (match["weight"], match["path"], match["index"]) in genuine, (
                f"selected glyph escaped discovered SC metadata: {match}"
            )
            actual = int(match["weight"])
            assert (
                300 <= actual <= 500 if request == "400" else actual >= 600
            ), f"incorrect real weight: {match}"
    print("CJK REAL-WEIGHT PASS")
    return True


def run(binary, *, named=False):
    with tempfile.TemporaryDirectory(prefix="render-cjk-weight-") as temp:
        root = Path(temp)
        fixture = root / "cjk.html"
        source = HTML.replace(
            '"Helvetica Neue",sans-serif', '"Helvetica Neue","PingFang SC",sans-serif'
        ) if named else HTML
        fixture.write_text(source, encoding="utf-8")
        png = root / "cjk.png"
        health = root / "cjk.json"
        result = subprocess.run(
            [str(binary), "--url", fixture.as_uri(), "--width", "700",
             "--height", "160", "--out", str(png), "--health", str(health),
             "--fail-on-timeout"],
            env={**os.environ, "RENDER_DEBUG_FONTS": "1"},
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            timeout=120, check=True,
        )
        print(result.stdout)
        status = json.loads(health.read_text())
        assert status["ready_state"] == "complete" and not status["timed_out"]
        assert png.read_bytes().startswith(b"\x89PNG\r\n\x1a\n")
        if named:
            families = faces_in(result.stdout)
            if "PingFang SC" in families and "PingFang SC" not in paired_families(families):
                # If the author explicitly asks for an existing but
                # regular-only family, CSS permits synthesis. The separate
                # generic smoke still must pass when a real SC pair exists.
                print("CJK NAMED-WEIGHT SKIP: installed PingFang has no complete weight pair")
                return False
        return validate(result.stdout)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve()
    if run(binary):
        run(binary, named=True)
