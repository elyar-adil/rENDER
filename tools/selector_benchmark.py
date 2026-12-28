"""Compare DOM queries on identical local HTML in rENDER and headless Chrome.

Build render-headless in release mode. Pass --chrome and optionally --baseline
to compare with other executables. Times cover the JS loop and DOM calls only.
"""

import argparse
import json
import re
import statistics
import subprocess
import tempfile
from pathlib import Path


FIRST_MULTIPLIER = 50


def page(rows, repeats):
    return (
        '<!doctype html><meta charset="utf-8"><ul id="feed" hidden>'
        + '<li class="card">item</li>' * rows
        + """</ul><output id="result"></output><script>
const feed = document.getElementById('feed');
const results = [];
function measure(query, count) {
    let hits = 0;
    for (let i = 0; i < 3; i++) query();
    const start = performance.now();
    for (let i = 0; i < count; i++) hits += query();
    results.push([hits, performance.now() - start]);
}
const first = feed.firstElementChild;
measure(function () { return feed.querySelector('.card') === first ? 1 : 0; }, FIRST_COUNT);
measure(function () { return feed.querySelectorAll('li:first-child,li:last-child').length; }, REPEATS);
measure(function () { return feed.querySelectorAll('li + li').length; }, REPEATS);
measure(function () { return feed.querySelectorAll('li:has(+ li)').length; }, REPEATS);
const checks = [
    feed.querySelector(':scope > li') === first,
    feed.querySelectorAll(':scope > .card').length === ROWS,
    first.matches(':scope'),
    first.closest('ul:scope') === null,
    first.closest('ul') === feed,
    document.createElement('span').matches(':only-child'),
    feed.querySelectorAll('li:has(+ li + li)').length === ROWS - 2
];
document.getElementById('result').textContent = JSON.stringify([results,checks]);
</script>""".replace("FIRST_COUNT", str(repeats * FIRST_MULTIPLIER))
        .replace("REPEATS", str(repeats)).replace("ROWS", str(rows))
    )


def run(name, binary, root, rows, repeats):
    source = (root / "feed.html").as_uri()
    if name == "chrome":
        args = ["--headless", "--disable-background-networking", "--no-first-run",
                f"--user-data-dir={root / 'profile'}", "--dump-dom", source]
    else:
        args = ["--url", source, "--out", str(root / "screen.png"),
                "--dump-dom", str(root / "dom.html"), "--print-health"]
    proc = subprocess.run([binary, *args], capture_output=True, timeout=60, check=True)
    if name == "chrome":
        dom = proc.stdout.decode("utf-8")
    else:
        health = json.loads(proc.stdout)
        # scripts_executed counts external loads in older builds. Require the
        # inline script's actual DOM output below in addition to health checks.
        if (health["scripts_threw"] or health["scripts_failed"] or health["timed_out"]
                or health["scripts_queued"] != 1 or health["ready_state"] != "complete"):
            raise RuntimeError(f"{name} failed to run the fixture: {proc.stderr[-500:]}")
        dom = (root / "dom.html").read_text(encoding="utf-8")
    match = re.search(r'<output id="result">([^<]+)</output>', dom)
    if not match:
        raise RuntimeError(f"{name} failed to produce results")
    samples, checks = json.loads(match[1])
    counts = [repeats * FIRST_MULTIPLIER, repeats, repeats, repeats]
    adjacent = repeats * (rows - 1)
    if [hits for hits, _ in samples] != [counts[0], counts[1] * 2, adjacent, adjacent]:
        raise ValueError(f"{name} returned incorrect query results: {samples}")
    if any(ms <= 0 for _, ms in samples):
        raise ValueError("increase --repeats to resolve sub-timer samples")
    if name != "baseline" and checks != [True] * 7:
        raise ValueError(f"{name} failed selector checks: {checks}")
    return checks, [ms * 1000 / count for (_, ms), count in zip(samples, counts)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--chrome", type=Path)
    parser.add_argument("--rows", type=int, default=1000)
    parser.add_argument("--repeats", type=int, default=50)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if args.rows < 2 or min(args.repeats, args.rounds) < 1:
        parser.error("require at least two rows, one repeat and one round")
    engines = [(key, path.resolve()) for key, path in
               (("baseline", args.baseline), ("candidate", args.binary), ("chrome", args.chrome))
               if path]
    results = {key: {"samples_us": []} for key, _ in engines}
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as temp:
        root = Path(temp)
        (root / "feed.html").write_text(page(args.rows, args.repeats), encoding="utf-8")
        for index in range(args.rounds):
            for key, path in engines[::1 if index % 2 == 0 else -1]:
                checks, samples = run(key, path, root, args.rows, args.repeats)
                results[key]["checks"] = checks
                results[key]["samples_us"].append(samples)
    for result in results.values():
        keys = ("first_match", "list_edges", "adjacent", "has_adjacent")
        result["median_us"] = dict(zip(keys, map(statistics.median, zip(*result["samples_us"]))))
    print(json.dumps({"rows": args.rows, "first_repeats": args.repeats * FIRST_MULTIPLIER,
                      "edge_repeats": args.repeats, "results": results}, indent=2))


if __name__ == "__main__":
    main()
