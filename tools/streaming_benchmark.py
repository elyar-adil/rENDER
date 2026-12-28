"""Measure overlap on a controlled, split HTTP response with a local origin."""
import argparse
import json
import statistics
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Origin(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        state = self.server
        if self.path == "/":
            state.start = time.perf_counter()
            head = (b"<!doctype html><title>Before</title>"
                    b"<link rel=stylesheet href=/style>"
                    b"<script defer src=/script></script><body>")
            tail = b"<p id=tail>Ready</p>"
            self.headers_for("text/html", len(head) + len(tail))
            self.wfile.write(head)
            self.wfile.flush()
            time.sleep(state.delay)
            state.mark("tail")
            self.wfile.write(tail)
            return
        if self.path == "/style":
            mime, body = "text/css", b"p{font-size:32px;color:#348;background:#ead}"
        elif self.path == "/script":
            mime, body = "text/javascript", b"document.getElementById('tail').textContent='Done';"
        else:
            self.send_error(404)
            return
        state.mark(self.path[1:])
        time.sleep(state.delay * 0.75)
        self.headers_for(mime, len(body))
        self.wfile.write(body)

    def headers_for(self, mime, size):
        self.send_response(200)
        self.send_header("Content-Type", mime + "; charset=utf-8")
        self.send_header("Content-Length", str(size))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()


class Server(ThreadingHTTPServer):
    def mark(self, name):
        self.events.setdefault(name, []).append(round((time.perf_counter() - self.start) * 1000, 2))


def measure(exe, delay, directory, chrome=False):
    with Server(("127.0.0.1", 0), Origin) as server:
        server.delay = delay
        server.events = {}
        thread = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
        thread.start()
        try:
            dom = directory / "dom.html"
            image = directory / "frame.png"
            url = f"http://127.0.0.1:{server.server_port}/"
            if chrome:
                with tempfile.TemporaryDirectory(dir=directory, ignore_cleanup_errors=True) as profile:
                    run = subprocess.run(
                        [exe, "--headless=new", "--disable-background-networking",
                         "--no-first-run", "--no-default-browser-check", "--disable-extensions",
                         f"--user-data-dir={profile}", "--dump-dom", url],
                        check=True, timeout=30, capture_output=True,
                    )
                assert b">Done</p>" in run.stdout
                # Chrome dumps the DOM only. Compare request times, never process lifetime.
                return {k: v[0] for k, v in server.events.items()}, None
            run = subprocess.run(
                [exe, "--url", url, "--proxy", "direct", "--print-health", "--fail-on-timeout",
                 "--dump-dom", dom, "--out", image, "--width", "640", "--height", "400"],
                check=True, timeout=30, capture_output=True,
            )
            server.mark("exit")
            info = json.loads(run.stdout)
            assert info["stylesheets_loaded"] == info["scripts_executed"] == 1, info
            assert ">Done</p>" in dom.read_text("utf-8")
            assert all(len(server.events[key]) == 1 for key in ("style", "script", "tail"))
            return {k: v[0] for k, v in server.events.items()}, image.read_bytes()
        finally:
            server.shutdown()
            thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--chrome", type=Path, help="compare request timing on the same origin")
    parser.add_argument("--pairs", type=int, default=5)
    parser.add_argument("--delay-ms", type=int, default=200)
    args = parser.parse_args()
    if args.pairs < 1 or args.delay_ms < 0:
        parser.error("pairs must be positive and delay must be nonnegative")
    samples = {"baseline": [], "candidate": []}
    if args.chrome:
        samples["chrome"] = []
    with tempfile.TemporaryDirectory() as temp:
        reference = None
        for index in range(args.pairs):
            for name in (list(samples) if index % 2 == 0 else reversed(samples)):
                events, frame = measure(getattr(args, name).resolve(), args.delay_ms / 1000,
                                        Path(temp), chrome=name == "chrome")
                if frame is not None:
                    if reference is None:
                        reference = frame
                    assert frame == reference, "rendered PNG changed"
                assert {"style", "script", "tail"} <= events.keys()
                samples[name].append(events)
    medians = {name: {key: statistics.median(row[key] for row in rows)
                      for key in rows[0]} for name, rows in samples.items()}
    print(json.dumps({"median_ms": medians, "samples_ms": samples}, indent=2))


if __name__ == "__main__":
    main()
