#!/usr/bin/env python3
"""Verify both production pages in real Chromium under the /rENDER/ project path."""
import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import shutil
import subprocess
import tempfile
from threading import Thread

# Served only by the local test server, never uploaded to GitHub Pages.
HARNESS = br'''<!doctype html><html data-status="pending"><meta charset="utf-8">
<title>rENDER responsive smoke</title><pre id="result">pending</pre>
<script>
const result = document.querySelector('#result');
const records = [];
const prefix = '/rENDER/';
function check(condition, details) { if (!condition) throw Error(details); }
function loadFrame(frame, url) {
  return new Promise((resolve, reject) => {
    frame.onload = resolve;
    frame.onerror = reject;
    frame.src = url;
  });
}
async function test(locale, width) {
  const frame = document.createElement('iframe');
  frame.style.cssText = `width:${width}px;height:900px;border:0;display:block`;
  const loaded = loadFrame(frame, prefix + (locale === 'en' ? '?lang=en' : 'zh/?lang=zh'));
  document.body.appendChild(frame);
  await loaded;
  const win = frame.contentWindow, doc = frame.contentDocument;
  const label = `${locale} ${width}px`;
  check(win.innerWidth === width, label + ': unexpected viewport');
  check(doc.documentElement.lang === locale, label + ': wrong language');
  check(doc.documentElement.scrollWidth <= doc.documentElement.clientWidth,
        label + ': overflow ' + doc.documentElement.scrollWidth + ' > ' + doc.documentElement.clientWidth);
  check(doc.querySelector('h1')?.getBoundingClientRect().height > 0, label + ': missing heading');
  check(win.getComputedStyle(doc.querySelector('.hero')).display === 'grid', label + ': CSS missing');
  check([...doc.images].every(img => img.complete && img.naturalWidth > 0), label + ': image missing');
  const tag = doc.querySelector('.release-bar strong').textContent.trim();
  const assets = [...doc.querySelectorAll('a[href*="/releases/download/"]')];
  const unavailable = [...doc.querySelectorAll('.asset-unavailable')];
  check(assets.length >= 2 && assets.length <= 6 && assets.every(a => a.href.startsWith('https://github.com/elyar-adil/rENDER/releases/download/' + tag + '/')), label + ': invalid preview links');
  check(assets.some(a => a.href.endsWith('/SHA256SUMS.txt')), label + ': missing checksum link');
  check(assets.length + unavailable.length === 6 && unavailable.every(a => a.getAttribute('aria-disabled') === 'true' && !a.querySelector('a')), label + ': unavailable assets must not link');
  check((unavailable.length === 0) === !doc.querySelector('.availability-note'), label + ': partial availability note mismatch');
  doc.querySelector('.buttons .primary').click();
  check(win.location.hash === '#download', label + ': download CTA failed');
  const switched = new Promise((resolve, reject) => { frame.onload = resolve; frame.onerror = reject; });
  doc.querySelector('.language').click();
  await switched;
  check(frame.contentDocument.documentElement.lang === (locale === 'en' ? 'zh-CN' : 'en'), label + ': manual language switch failed');
  const opposite = frame.contentDocument.documentElement.lang;
  await loadFrame(frame, prefix);
  check(frame.contentDocument.documentElement.lang === opposite, label + ': language choice did not persist');
  records.push('PASS ' + label + ': layout, image, preview links, CTA, language switch and persistence');
  result.textContent = records.join('\n');
  frame.remove();
}
(async () => {
  try {
    for (const locale of ['en', 'zh-CN']) for (const width of [320, 390, 768, 1440]) await test(locale, width);
    document.documentElement.dataset.status = 'passed';
  } catch (error) {
    document.documentElement.dataset.status = 'failed';
    result.textContent += '\nFAIL ' + error.message;
  }
})();
</script></html>'''


class Handler(SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/__render_responsive_test__":
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(HARNESS)))
            self.end_headers()
            self.wfile.write(HARNESS)
        elif self.path.startswith("/rENDER/"):
            self.path = self.path[len("/rENDER"):]
            super().do_GET()
        else:
            self.send_error(404)

    def log_message(self, fmt, *args):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--site", type=Path, required=True)
    parser.add_argument("--browser", default=shutil.which("google-chrome") or shutil.which("chromium"))
    args = parser.parse_args()
    if not args.browser or not (args.site / "index.html").is_file():
        parser.error("Chromium executable and built site required")
    server = ThreadingHTTPServer(("127.0.0.1", 0), partial(Handler, directory=str(args.site.resolve())))
    Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="render-pages-chrome-") as profile:
            proc = subprocess.run([
                args.browser, "--headless", "--disable-gpu", "--disable-dev-shm-usage",
                "--no-sandbox", "--no-first-run", "--disable-background-networking",
                f"--user-data-dir={profile}", "--window-size=1600,1000", "--dump-dom",
                "--virtual-time-budget=15000",
                f"http://127.0.0.1:{server.server_port}/__render_responsive_test__",
            ], text=True, capture_output=True, timeout=60, check=False)
        if proc.returncode or 'data-status="passed"' not in proc.stdout:
            raise SystemExit(f"Responsive test failed:\n{proc.stdout}\n{proc.stderr[-4000:]}")
        print(proc.stdout.split('<pre id="result">', 1)[1].split('</pre>', 1)[0])
    finally:
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main()
