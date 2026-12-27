"""Sample private bytes of a Windows browser process tree on a fixed local page.

Requires psutil. Edge runs headless with an isolated profile. rENDER uses
render-headless.exe. Sampling can miss short peaks. Only private bytes are
summed, since working sets double-count shared pages across processes.
"""

import argparse
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

import psutil


def page(rounds):
    return """<!doctype html><meta charset=utf-8><output id="result"></output>
<script>
function make(x) { return () => x.n + 1; }
let checksum = 0;
for (let i = 0; i < ROUNDS; i++) {
    const f = make({n: i});
    checksum += f();
}
document.getElementById("result").textContent = String(checksum);
</script>""".replace("ROUNDS", str(rounds))


def run(binary, edge, rounds):
    with tempfile.TemporaryDirectory(
        prefix="render-benchmark-", ignore_cleanup_errors=True
    ) as temp:
        root = Path(temp)
        fixture = root / "page.html"
        fixture.write_text(page(rounds), encoding="utf-8")
        profile = root / "profile"
        if edge:
            args = [
                "--headless",
                "--disable-background-networking",
                "--no-first-run",
                f"--user-data-dir={profile}",
                "--dump-dom",
                fixture.as_uri(),
            ]
        else:
            args = [
                "--url",
                fixture.as_uri(),
                "--dump-dom",
                str(root / "dom.html"),
                "--wait-ms",
                "45000",
                "--print-health",
            ]
        started = time.monotonic()
        samples = []
        with (
            (root / "out").open("wb") as stdout,
            (root / "err").open("wb") as stderr,
            subprocess.Popen(
                [binary, *args],
                stdout=stdout,
                stderr=stderr,
                env=dict(os.environ, RENDER_PROFILE_DIR=str(profile)),
            ) as process,
        ):
            browser = psutil.Process(process.pid)
            while process.poll() is None:
                if time.monotonic() - started > 90:
                    process.kill()
                    raise TimeoutError(binary)
                try:
                    tree = [browser, *browser.children(recursive=True)]
                except psutil.NoSuchProcess:
                    break
                private = 0
                for task in tree:
                    try:
                        private += task.memory_info().private
                    except psutil.NoSuchProcess:
                        continue
                samples.append((private, len(tree)))
                time.sleep(0.02)
            if process.wait() != 0:
                raise RuntimeError(f"{binary} exited with {process.returncode}")
        output = (root / "out").read_text(encoding="utf-8")
        if not edge:
            health = json.loads(output)
            if (
                health["timed_out"]
                or health["scripts_threw"]
                or health["scripts_failed"]
            ):
                raise RuntimeError("Incomplete script execution")
            output = (root / "dom.html").read_text(encoding="utf-8")
        checksum = rounds * (rounds + 1) // 2
        if f">{checksum}</output>" not in output:
            raise RuntimeError("Incorrect checksum")
        peak, count = max(samples)
        return {
            "peak_private_mib": round(peak / 1048576, 2),
            "processes_at_peak": count,
            "samples": len(samples),
            "checksum": checksum,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--baseline")
    parser.add_argument("--edge")
    parser.add_argument("--rounds", type=int, default=100000)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("Uses the Windows private-bytes counter")
    if args.runs <= 0 or args.rounds <= 0:
        parser.error("Runs and rounds must be positive")
    for i in range(args.runs):
        engines = [
            ("baseline", args.baseline),
            ("candidate", args.candidate),
            ("edge", args.edge),
        ]
        for name, binary in reversed(engines) if i % 2 else engines:
            if binary:
                print(
                    json.dumps(
                        dict(
                            name=name,
                            run=i + 1,
                            **run(binary, name == "edge", args.rounds),
                        )
                    ),
                    flush=True,
                )


if __name__ == "__main__":
    main()
