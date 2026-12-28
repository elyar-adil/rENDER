"""Hosted native held-HTTP exact-source ABBA, fail closed on first invalid arm."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import time

LIMIT = 512 * 1024  # KiB: bounded native process resource ceiling.
ORDER = "ABBABAAB"
PATTERN = re.compile(
    r"CONTROLLED_EAGER_WALL early=(true|false) critical_release_ms=([\d.]+)"
    r" image_arrival_ms=(-?[\d.]+) image_release_ms=(-?[\d.]+)"
    r" delivered_frame_ms=([\d.]+) rgba_words=(\d+)"
)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def ticks(cpus):
    values = {}
    for line in Path("/proc/stat").read_text().splitlines():
        fields = line.split()
        if fields and fields[0].startswith("cpu") and fields[0][3:].isdigit():
            cpu = int(fields[0][3:])
            if cpu in cpus:
                values[cpu] = [int(x) for x in fields[1:9]]
    require(set(values) == cpus and all(len(x) == 8 for x in values.values()), "CPU counters unavailable")
    return values


def difference(before, after):
    cores = {}
    for cpu in sorted(before):
        delta = [y - x for x, y in zip(before[cpu], after[cpu])]
        total = sum(delta)
        require(total > 0 and min(delta) >= 0, "invalid CPU counters")
        cores[cpu] = {
            "ticks": delta, "total": total,
            "busy": (total - delta[3]) / total,
            "steal": delta[7] / total,
        }
    return cores


def quiet_guard(cpus, path):
    before = ticks(cpus)
    time.sleep(1.0)
    cores = difference(before, ticks(cpus))
    total = sum(row["total"] for row in cores.values())
    busy = sum(row["total"] - row["ticks"][3] for row in cores.values()) / total
    steal = sum(row["ticks"][7] for row in cores.values()) / total
    report = dict(cpus=cores, aggregate_busy=busy, aggregate_steal=steal, load=os.getloadavg())
    path.write_text(json.dumps(report, indent=2))
    require(busy <= .20 and max(row["busy"] for row in cores.values()) <= .40
            and steal <= .01 and max(row["steal"] for row in cores.values()) <= .01,
            "assigned host not quiet; stop (no retry)")


def run_wait4(command, env, output, cpus):
    before = ticks(cpus)
    with (output / "stdout").open("wb") as stdout, (output / "stderr").open("wb") as stderr:
        start = time.monotonic()
        proc = subprocess.Popen(command, env=env, stdout=stdout, stderr=stderr)
        deadline, timeout = start + 30.0, False
        while True:
            pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
            if pid == proc.pid:
                break
            if time.monotonic() >= deadline:
                timeout = True
                proc.kill()
                _, status, usage = os.wait4(proc.pid, 0)
                break
            time.sleep(.005)
        elapsed = time.monotonic() - start
        proc.returncode = os.waitstatus_to_exitcode(status)
    cores = difference(before, ticks(cpus))
    hz = os.sysconf("SC_CLK_TCK")
    busy_seconds = sum(sum(row["ticks"][:3]) + row["ticks"][5] + row["ticks"][6]
                       for row in cores.values()) / hz
    own_cpu = usage.ru_utime + usage.ru_stime
    other_cpu_fraction = max(0.0, busy_seconds - own_cpu) / (elapsed * len(cpus))
    total = sum(row["total"] for row in cores.values())
    steal = sum(row["ticks"][7] for row in cores.values()) / total
    report = dict(returncode=proc.returncode, timeout=timeout, wall_ms=elapsed * 1000,
                  cpu_ms=own_cpu * 1000, peak_rss_kib=usage.ru_maxrss,
                  aggregate_steal=steal, other_cpu_fraction=other_cpu_fraction, cores=cores)
    (output / "usage.json").write_text(json.dumps(report, indent=2))
    require(not timeout and proc.returncode == 0 and 0 < usage.ru_maxrss <= LIMIT, "native process failed or crossed resource bound")
    require(steal <= .01 and max(row["steal"] for row in cores.values()) <= .01
            and other_cpu_fraction <= .10, "measured arm host interference; stop (no retry)")
    return report


def arm_run(binary, arm, index, root, cpus):
    out = root / f"{index:02}-{arm}"
    out.mkdir()
    quiet_guard(cpus, out / "quiet.json")
    env = dict(os.environ)
    for key in list(env):
        if key.lower() in {"http_proxy", "https_proxy", "all_proxy", "no_proxy"} or key.startswith("RENDER_"):
            env.pop(key, None)
    env["RENDER_EAGER_WALL_OUTPUT"] = str(out.resolve())
    usage = run_wait4([str(binary), "--exact", "app_tests::diagnostic_eager_fixed_http_overlap_wall_and_frame",
                       "--nocapture", "--test-threads=1"], env, out, cpus)
    matches = PATTERN.findall((out / "stderr").read_text())
    require(len(matches) == 1, "missing or duplicate diagnostic result")
    early, critical, arrival, release, frame, words = matches[0]
    critical, arrival, release, frame = map(float, (critical, arrival, release, frame))
    require(980 <= critical <= 1100 and 340 <= release - arrival <= 450, "noncomparable held response interval")
    require((arm == "A" and early == "false" and arrival >= critical)
            or (arm == "B" and early == "true" and release < critical),
            "actual critical transfer dependency not as predicted")
    health = json.loads((out / "health.json").read_text())
    require(health["ready"] == "complete" and health["title"] == "Ran"
            and health["stylesheets"] == health["images"] == 1
            and all(health[k] == 0 for k in ("style_errors", "image_errors", "script_load_errors", "script_runtime_errors")),
            "native health mismatch")
    require((out / "frame.raw").stat().st_size == int(words) * 4
            and int(words) == health["surface"][0] * health["surface"][1], "partial framebuffer")
    return dict(arm=arm, index=index, critical_release_ms=critical, image_arrival_ms=arrival,
                image_release_ms=release, delivered_frame_ms=frame, health=health,
                raw_sha256=digest(out / "frame.raw"), png_sha256=digest(out / "frame.png"), usage=usage)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--old", type=Path, required=True)
    parser.add_argument("--new", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    binaries = {"A": args.old.resolve(), "B": args.new.resolve()}
    hashes = {arm: digest(path) for arm, path in binaries.items()}
    require(hashes["A"] != hashes["B"], "same executable in both arms")
    cpus = set(os.sched_getaffinity(0))
    require(len(cpus) >= 2, "insufficient assigned CPUs")
    summary = {"binaries": hashes, "order": ORDER, "rows": [], "complete": False}
    save = lambda: (args.out / "summary.json").write_text(json.dumps(summary, indent=2))
    save()
    try:
        for index, arm in enumerate(ORDER, 1):
            row = arm_run(binaries[arm], arm, index, args.out, cpus)
            if summary["rows"]:
                first = summary["rows"][0]
                require(all(row[k] == first[k] for k in ("health", "raw_sha256", "png_sha256")),
                        "full framebuffer PNG/raw or health/geometry mismatch")
            summary["rows"].append(row)
            save()
        metrics = {}
        for arm in binaries:
            rows = [row for row in summary["rows"] if row["arm"] == arm]
            metrics[arm] = {
                "image_release_ms": statistics.median(row["image_release_ms"] for row in rows),
                "delivered_frame_ms": statistics.median(row["delivered_frame_ms"] for row in rows),
                "wall_ms": statistics.median(row["usage"]["wall_ms"] for row in rows),
                "cpu_ms": statistics.median(row["usage"]["cpu_ms"] for row in rows),
                "peak_rss_kib": max(row["usage"]["peak_rss_kib"] for row in rows),
            }
        a, b = metrics["A"], metrics["B"]
        summary["metrics"] = metrics
        summary["complete"] = True
        summary["gain"] = (b["delivered_frame_ms"] < a["delivered_frame_ms"]
                           and b["wall_ms"] <= a["wall_ms"] * 1.05
                           and b["cpu_ms"] <= a["cpu_ms"] * 1.05 + 10
                           and b["peak_rss_kib"] <= max(a["peak_rss_kib"] * 1.05, a["peak_rss_kib"] + 3072))
        save()
        print(json.dumps({"metrics": metrics, "gain": summary["gain"], "rows": len(summary["rows"])}))
        require(summary["gain"], "matched critical path did not improve without wall/CPU/RSS regression")
    except BaseException as error:
        summary["failure"] = str(error)
        save()
        raise


if __name__ == "__main__":
    main()
