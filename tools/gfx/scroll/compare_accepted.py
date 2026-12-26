"""Compare same-run old/new neutral scroll diagnostics; do not assert known baseline bugs are fixed."""
import json
import sys
from pathlib import Path
from urllib.parse import urlsplit


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def normalize_health(health):
    result = dict(health)
    for name in ("url", "final_url"):
        url = urlsplit(result[name])
        require(url.scheme == "http" and url.hostname == "127.0.0.1", "neutral loopback URL")
        result[name] = (url.path, url.query, url.fragment)
    return result


def read(path):
    cases = {}
    counts = {"cold": 0, "health": 0, "compare": 0, "script": 0}
    timings = {}
    for line in Path(path).read_text().splitlines():
        if line.startswith("SCROLL_BASELINE_COLD "):
            row = dict(part.split("=", 1) for part in line.split()[1:])
            key = ("cold", row["fixture"], row["dpr"], row["sample"])
            cases[key] = (row["rgba_sha256"], row["images_loaded"])
            counts["cold"] += 1
        elif line.startswith("SCROLL_BASELINE_HEALTH "):
            row = json.loads(line.split(" ", 1)[1])
            cases[("health", row["fixture"], str(row["dpr"]))] = normalize_health(row["health"])
            counts["health"] += 1
        elif line.startswith("SCROLL_BASELINE_COMPARE "):
            row = json.loads(line.split(" ", 1)[1])
            key = ("compare", row["fixture"], str(row["dpr"]))
            result = row["result"]
            if result["retained"]:
                timings[key] = [(x["compositor_us"], x["full_us"]) for x in result["rows"]]
                result["rows"] = [
                    {k: v for k, v in x.items() if k not in ("compositor_us", "full_us")}
                    for x in result["rows"]
                ]
            cases[key] = result
            counts["compare"] += 1
        elif line.startswith("SCROLL_BASELINE_SCRIPT "):
            row = json.loads(line.split(" ", 1)[1])
            cases[("script", row["fixture"], str(row["dpr"]))] = (
                row["rgba_sha256"], normalize_health(row["health"]), row["observation"]
            )
            counts["script"] += 1
    require(counts == {"cold": 27, "health": 9, "compare": 9, "script": 12}, counts)
    require(len(cases) == sum(counts.values()), "duplicate case")
    return cases, timings


def main():
    require(len(sys.argv) == 3, "old and candidate logs")
    old, old_timings = read(sys.argv[1])
    new, new_timings = read(sys.argv[2])
    require(old.keys() == new.keys(), "case identity mismatch")
    for key, expected in old.items():
        require(new[key] == expected, f"raw RGBA/geometry/health changed: {key}")
    print("SCROLL_ACCEPTED_RAW_PARITY 27 cold, 9 health, 9 comparator, 12 script; 57 exact observations")
    for key, samples in old_timings.items():
        print(f"SCROLL_ACCEPTED_RETAINED_TIMING fixture={key[1]} dpr={key[2]} old={samples} candidate={new_timings[key]}")


if __name__ == "__main__":
    main()
