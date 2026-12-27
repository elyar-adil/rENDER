"""Run after build.sh with --binary PATH and optionally --chrome PATH.

Drive the local production bundles via DOM clicks. Each step waits for the
actual route and view. A full page load loses the original trace and fails.
"""

import argparse
import html
import json
import re
import subprocess
import tempfile
import threading
from pathlib import Path

from serve import Handler, P, ThreadingHTTPServer


DRIVER = b"""<pre id="route-trace"></pre><script>
(function () {
  const steps = [
    ['Home', '/', 'detail'],
    ['Detail 42', '/detail/42', 'route-back'],
    ['Home', '/', 'route-forward'],
    ['Detail 42', '/detail/42', null]
  ];
  const trace = [];
  const output = document.getElementById('route-trace');
  let attempts = 0;
  function advance() {
    const step = steps[trace.length];
    const view = document.getElementById('view');
    const loc = document.getElementById('location');
    if (view && loc && view.textContent === step[0] && loc.textContent === step[1]) {
      trace.push([location.pathname, loc.textContent, view.textContent]);
      output.textContent = JSON.stringify(trace);
      if (!step[2]) return;
      document.getElementById(step[2]).click();
    }
    if (++attempts < 150) setTimeout(advance, 25);
  }
  setTimeout(advance, 25);
})();
</script>"""


class HistoryHandler(Handler):
    def reply(self, status, content_type, body):
        if content_type == "text/html":
            body = body.replace(b"</body>", DRIVER + b"</body>")
        super().reply(status, content_type, body)


def run(binary, url, chrome, work):
    if chrome:
        args = ["--headless", "--no-first-run", "--disable-background-networking",
                f"--user-data-dir={work / 'profile'}", "--virtual-time-budget=5000",
                "--dump-dom", url]
    else:
        args = ["--url", url, "--out", str(work / "page.png"),
                "--dump-dom", str(work / "page.html"), "--print-health"]
    proc = subprocess.run([binary, *args], capture_output=True, timeout=45, check=True)
    if chrome:
        dom = proc.stdout.decode("utf-8")
    else:
        report = json.loads(proc.stdout)
        if (report["final_url"] != url + "detail/42" or report["navigations"]
                or report["scripts_threw"] or report["scripts_failed"]
                or report["timed_out"] or report["ready_state"] != "complete"):
            raise RuntimeError(f"{url} navigation failed: {report['final_url']} {proc.stderr[-500:]}")
        dom = (work / "page.html").read_text(encoding="utf-8")
    match = re.search(r'<pre id="route-trace">([^<]*)</pre>', dom)
    if not match or not match[1]:
        raise RuntimeError(f"{binary} produced no route trace for {url}")
    return json.loads(html.unescape(match[1]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--chrome", type=Path)
    args = parser.parse_args()
    for name in ["react", "vue"]:
        if not (P / "assets" / f"{name}-router.js").is_file():
            parser.error("Build the locked framework fixtures with build.sh first")
    with ThreadingHTTPServer(("127.0.0.1", 0), HistoryHandler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for framework in ["react", "vue"]:
                base = f"/{framework}/router/"
                url = f"http://127.0.0.1:{server.server_port}{base}"
                expected = [[base, "/", "Home"], [base + "detail/42", "/detail/42", "Detail 42"]] * 2
                for engine in [args.binary, args.chrome]:
                    if engine is None:
                        continue
                    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
                        trace = run(engine.resolve(), url, engine == args.chrome, Path(tmp))
                    if trace != expected:
                        raise RuntimeError(f"{engine} {framework} unexpected history: {trace}")
                    print(engine.name, framework, json.dumps(trace))
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
