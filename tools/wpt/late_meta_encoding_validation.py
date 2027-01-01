"""Real HTTP encoding differential; all fixtures here are independent synthetic data."""
import argparse
import hashlib
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import subprocess
import urllib.request

import browser_reftest


class ProbeParser(HTMLParser):
    def __init__(self):
        super().__init__()
        self.target_depth = 0
        self.target_count = 0
        self.text = []
        self.probe = None

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "html":
            self.probe = json.loads(attrs.get("data-probe", "null"))
        if self.target_depth:
            self.target_depth += 1
        elif attrs.get("id") == "target":
            self.target_depth = 1
            self.target_count += 1

    def handle_endtag(self, tag):
        if self.target_depth:
            self.target_depth -= 1

    def handle_data(self, data):
        if self.target_depth:
            self.text.append(data)


def inspect(data):
    parser = ProbeParser()
    parser.feed(data.decode("utf-8"))
    text = "".join(parser.text)
    assert parser.target_count == 1 and isinstance(parser.probe, list), (
        "missing unique DOM target or actual script completion", parser.target_count, parser.probe
    )
    assert len(parser.probe) == 2 and parser.probe[0] == text
    assert isinstance(parser.probe[1], (float, int)) and parser.probe[1] > 0
    return {"text": text, "probe": parser.probe}


def main():
    args = argparse.ArgumentParser()
    args.add_argument("--baseline", required=True, type=Path)
    args.add_argument("--candidate", required=True, type=Path)
    args.add_argument("--chrome", required=True, type=Path)
    args.add_argument("--output", required=True, type=Path)
    args = args.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    source = out / "synthetic-http"
    source.mkdir(exist_ok=True)
    head = b"<!doctype html><html><head>"
    pad = b"<!--" + b"x" * 1400 + b"-->"
    meta = b"<meta charset=utf-8>"
    style = (b"<style>#target{display:inline-block;font:14px/20px Arial,sans-serif;"
             b"white-space:nowrap}</style></head><body><span id=target>")
    end = (b'</span><script>document.documentElement.setAttribute("data-probe",'
           b'JSON.stringify([document.getElementById("target").textContent,'
           b'document.getElementById("target").getBoundingClientRect().width]));'
           b'</script></body></html>')
    han = "春夏秋冬天地山河"
    latin = "price € café"
    utf = han.encode("utf-8")
    cp = latin.encode("cp1252")
    cases = {
        "explicit-utf8": (head+style+utf+end, "text/html; charset=utf-8", han),
        "early-meta": (head+meta+style+utf+end, "text/html", han),
        "late-meta": (head+pad+meta+style+utf+end, "text/html", han),
        "late-meta-explicit-utf8": (head+pad+meta+style+utf+end, "text/html; charset=utf-8", han),
        "transport-wins-conflict": (head+pad+meta+style+cp+end, "text/html; charset=windows-1252", latin),
        "bom-wins-conflict": (b"\xef\xbb\xbf"+head+style+utf+end, "text/html; charset=windows-1252", han),
        "fallback-cp1252": (head+style+cp+end, "text/html", latin),
        "late-comment-fake": (head+pad+b"<!--"+meta+b"-->"+style+cp+end, "text/html", latin),
    }
    env = {k: v for k, v in os.environ.items()
           if k.lower() not in {"http_proxy", "https_proxy", "all_proxy", "no_proxy"}}
    for name, (body, mime, _) in cases.items():
        (source / f"{name}.html").write_bytes(body)
        (source / f"{name}.html.headers").write_text(f"Content-Type: {mime}\n")
    results = {}
    errors = []
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with browser_reftest.server(source) as host:
        for name, (body, mime, expected) in cases.items():
            url = host.origin + f"/{name}.html"
            with opener.open(url, timeout=10) as response:
                assert response.read() == body and response.headers["Content-Type"] == mime
            row = {"mime": mime, "sha256": hashlib.sha256(body).hexdigest(),
                   "meta_offset": body.find(meta), "bom": body.startswith(b"\xef\xbb\xbf"),
                   "expected": expected}
            results[name] = row
            for kind, executable in (("chrome", args.chrome), ("baseline", args.baseline),
                                     ("candidate", args.candidate)):
                dom = out / f"{name}-{kind}.html"
                if kind == "chrome":
                    command = [str(executable.resolve()), "--headless", "--no-sandbox",
                               "--disable-gpu", "--window-size=600,200", "--dump-dom", url]
                else:
                    command = [str(executable.resolve()), "--url", url, "--proxy", host.origin,
                               "--width", "600", "--height", "200", "--wait-ms", "2000",
                               "--dump-dom", str(dom), "--health",
                               str(out / f"{name}-{kind}-health.json"), "--fail-on-timeout"]
                try:
                    run = subprocess.run(command, capture_output=True, env=env, timeout=30)
                    (out / f"{name}-{kind}-stderr.log").write_bytes(run.stderr)
                    if kind == "chrome":
                        dom.write_bytes(run.stdout)
                    else:
                        (out / f"{name}-{kind}-stdout.log").write_bytes(run.stdout)
                    assert run.returncode == 0, (command, run.returncode)
                    row[kind] = inspect(dom.read_bytes())
                except (AssertionError, OSError, ValueError, subprocess.TimeoutExpired) as error:
                    errors.append(f"{name}/{kind}: {error}")
            print(name, json.dumps(row, ensure_ascii=False), flush=True)
    for name, row in results.items():
        for kind in ("chrome", "baseline", "candidate"):
            if kind not in row:
                continue
            expected = row["expected"]
            if kind == "baseline" and name == "late-meta":
                if row[kind]["text"] != expected:
                    # Expected old behavior is recorded explicitly, not classified as a pass.
                    # WHATWG windows-1252 maps five unassigned CP1252 byte
                    # positions to their matching C1 control, unlike Python.
                    old = "".join(bytes([b]).decode("cp1252") if b not in
                                  {0x81, 0x8D, 0x8F, 0x90, 0x9D} else chr(b)
                                  for b in utf)
                    if row[kind]["text"] != old:
                        errors.append(f"{name}/{kind}: unexpected pre-fix decoding")
                else:
                    errors.append("baseline no longer reproduces the late-meta defect")
            elif row[kind]["text"] != expected:
                errors.append(f"{name}/{kind}: wrong decoded text")
    # No fuzzy geometry threshold. Verify the changed page against the otherwise
    # byte-identical explicit-UTF-8 control in each engine, and report all widths.
    for kind in ("chrome", "candidate"):
        a = results["late-meta"].get(kind)
        b = results["late-meta-explicit-utf8"].get(kind)
        if a is not None and b is not None and a["probe"] != b["probe"]:
            errors.append(f"{kind}: late-meta/explicit-UTF8 geometry differs")
    totals = {kind: sum(row.get(kind, {}).get("text") == row["expected"] for row in results.values())
              for kind in ("chrome", "baseline", "candidate")}
    report = {"exact_decoded_text": totals, "total": len(cases), "cases": results, "errors": errors}
    (out / "comparisons.json").write_text(json.dumps(report, ensure_ascii=False, indent=2))
    print(json.dumps({"exact_decoded_text": totals, "total": len(cases), "errors": errors}))
    if errors or totals != {"chrome": 8, "baseline": 7, "candidate": 8}:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
