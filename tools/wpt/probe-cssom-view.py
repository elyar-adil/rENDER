#!/usr/bin/env python3
"""Drive selected pinned CSSOM View tests through the real browser.

The official harness and assertions stay unchanged. Register only a completion
callback before the test scripts and read the results from the browser's actual
serialized DOM. A missing test, missing callback, timeout, harness failure or
lost baseline pass is an error, not a successful page load.
"""
import argparse
import http.server
import threading
import subprocess
import html.parser
import json
import pathlib
import re

PIN = "c7fdee80f3f17b4e9813964916afdfd57ace863f"
EXPECTED = {
    "pt-to-px-width.html": {"10pt converted to offset/client/scroll width"},
    "cssom-getBoundingClientRect-002.html": {
        "getBoundingClientRect on a newly-created Element not yet inserted into the DOM should return an all-zeroes DOMRect"
    },
    "subpixel-sizes-and-offsets.tentative.html": {
        *(f"clientWidth, offsetWidth and scrollWidth round {value} to {rounded}" for value, rounded in (("5.1", 5), ("5.5", 6), ("5.9", 6))),
        *(f"clientHeight, offsetHeight and scrollHeight round {value} to {rounded}" for value, rounded in (("5.1", 5), ("5.5", 6), ("5.9", 6))),
        *(f"clientLeft and clientTop round {value}" for value in ("5.1", "5.5", "5.9")),
    },
    "scrollWidthHeight-negative-margin-001.html": {
        *(f"scrollWidth/Height with negative margins: overflow: {mode};" for mode in ("hidden", "auto", "clip")),
    },
    "scrollWidthHeight-child-border-within-padding.tentative.html": set(),
}
KNOWN_FAILURES = {
    "subpixel-sizes-and-offsets.tentative.html": {
        *(f"offsetLeft and offsetTop round {value} to {rounded}" for value, rounded in (("5.1", 5), ("5.5", 6), ("5.9", 6))),
        *(f"clientLeft and clientTop don't round {value}" for value in ("44.9", "44.5", "44.1")),
    },
    "scrollWidthHeight-negative-margin-001.html": {
        "scrollWidth/Height with negative margins: overflow: visible;",
    },
    "scrollWidthHeight-child-border-within-padding.tentative.html": {
        *(f"Container with overflow:{mode} — child border crossing content edge extends scrollable area by inline/block padding" for mode in ("x-only", "y-only", "both", "clip-y", "clip-x")),
    },
}

RESULT_SINK = """<script>
add_completion_callback(function(tests,status) {
  var results=[];
  for(var i=0;i<tests.length;i++) {
    results.push({name:tests[i].name,status:tests[i].status,message:tests[i].message});
  }
  document.documentElement.setAttribute('data-render-wpt-results',JSON.stringify({status:status.status,tests:results}));
});
</script>"""

HARNESS_TAG = re.compile(
    r'<script\s+src\s*=\s*["\']?/resources/testharness\.js["\']?\s*>\s*</script>'
)


class ResultsParser(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.result = None

    def handle_starttag(self, tag, attrs):
        if tag == "html":
            encoded = dict(attrs).get("data-render-wpt-results")
            if encoded is not None:
                self.result = json.loads(encoded)


def verify_pin(root):
    revision = subprocess.check_output(
        ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
    ).strip()
    if revision != PIN:
        raise ValueError(f"WPT checkout must be exact {PIN}, got {revision}")
    paths = [
        *(f"css/cssom-view/{case}" for case in EXPECTED),
        "resources/testharness.js",
        "resources/testharnessreport.js",
    ]
    for path in paths:
        expected = subprocess.check_output(
            ["git", "-C", str(root), "show", f"{PIN}:{path}"]
        )
        if (root / path).read_bytes() != expected:
            raise ValueError(f"pinned fixture modified: {path}")


def start_server(root):
    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=root, **kwargs)

        def do_GET(self):
            name = self.path.split("?", 1)[0]
            if name not in {f"/css/cssom-view/{case}" for case in EXPECTED}:
                return super().do_GET()
            data = (root / name.lstrip("/")).read_text(encoding="utf-8")
            marker = HARNESS_TAG.search(data)
            if marker is None:
                self.send_error(400, "Missing pinned harness tag")
                return
            # The actual official harness and assertions remain untouched.
            data = (data[:marker.end()] + RESULT_SINK + data[marker.end():]).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def run_case(binary, output, port, case):
    url = f"http://127.0.0.1:{port}/css/cssom-view/{case}"
    dom = output / (case + ".dom.html")
    png = output / (case + ".png")
    log = output / (case + ".log")
    try:
        for path in (dom, png, log):
            path.unlink(missing_ok=True)
        run = subprocess.run(
            [
                str(binary), "--url", url, "--out", str(png),
                "--dump-dom", str(dom), "--width", "800", "--height", "600",
                "--wait-ms", "20000", "--proxy", "direct", "--print-health",
            ],
            capture_output=True, text=True, timeout=60,
        )
        log.write_text(run.stdout + "\n" + run.stderr, encoding="utf-8")
        parser = ResultsParser()
        if dom.is_file():
            parser.feed(dom.read_text(encoding="utf-8"))
        health = json.loads(run.stdout.strip().splitlines()[-1])
        if (
            health.get("ready_state") != "complete"
            or health.get("timed_out") is not False
            or health.get("scripts_failed") != 0
            or health.get("scripts_threw") != 0
        ):
            return {"exit": 1, "results": parser.result, "health": health}
        return {"exit": run.returncode, "results": parser.result, "health": health}
    except (OSError, subprocess.TimeoutExpired, ValueError, IndexError) as error:
        with log.open("a", encoding="utf-8") as errors:
            errors.write(f"\n{error}\n")
        return {"error": str(error), "exit": 1, "results": None}


def assess(reports, diagnostic):
    errors = []
    if set(reports) != set(EXPECTED):
        errors.append("official file population missing or unexpected")
    passes = failures = 0
    for case, report in reports.items():
        if case not in EXPECTED:
            continue
        result = report["results"]
        if report["exit"] or not result or result["status"] != 0:
            errors.append(f"{case}: missing or failed official harness completion")
            continue
        tests = result["tests"]
        actual = {test["name"]: test["status"] for test in tests}
        names = EXPECTED[case] | KNOWN_FAILURES.get(case, set())
        if len(tests) != len(actual) or set(actual) != names:
            errors.append(f"{case}: official test population changed/missing/duplicated")
            continue
        for name, status in actual.items():
            if status == 0:
                passes += 1
            elif status == 1:
                failures += 1
            else:
                errors.append(f"{case}: {name} has non-result status {status}")
            if not diagnostic and name in EXPECTED[case] and status != 0:
                errors.append(f"{case}: lost required pass: {name}")
    total = sum(len(names | KNOWN_FAILURES.get(case, set())) for case, names in EXPECTED.items())
    print(f"Selected CSSOM View: {passes} passed, {failures} failed of {total} official subtests; not the full suite.")
    for error in errors:
        print("ERROR:", error)
    return 1 if errors else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=pathlib.Path)
    parser.add_argument("--suite", required=True, type=pathlib.Path)
    parser.add_argument("--out", required=True, type=pathlib.Path)
    parser.add_argument(
        "--diagnostic", action="store_true",
        help="Report all statuses for a pre-fix comparison; do not enforce promoted passes.",
    )
    args = parser.parse_args()
    root = args.suite.resolve()
    try:
        verify_pin(root)
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        parser.error(str(error))
    args.out.mkdir(parents=True, exist_ok=True)
    server, thread = start_server(root)
    reports = {}
    try:
        for case in EXPECTED:
            reports[case] = run_case(args.binary.resolve(), args.out, server.server_port, case)
            print(case, json.dumps({key: value for key, value in reports[case].items() if key != 'health'}), flush=True)
    finally:
        server.shutdown()
        thread.join()
        server.server_close()
    (args.out / "results.json").write_text(json.dumps(reports, indent=2), encoding="utf-8")
    return assess(reports, args.diagnostic)


if __name__ == "__main__":
    raise SystemExit(main())
