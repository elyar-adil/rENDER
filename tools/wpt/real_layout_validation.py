"""Independent neutral Chrome/native comparisons for three generalized layout corrections."""
import argparse
import json
import os
from pathlib import Path
import subprocess
from html.parser import HTMLParser
import browser_reftest


class Probe(HTMLParser):
    def __init__(self, document):
        super().__init__()
        self.result = None
        self.feed(document.decode("utf-8"))
        if self.result is None:
            raise ValueError("data-probe absent")

    def handle_starttag(self, tag, attrs):
        if tag == "html":
            data = dict(attrs).get("data-probe")
            if data is not None:
                self.result = json.loads(data)


def main():
    parser = argparse.ArgumentParser()
    for field in ("baseline", "candidate", "chrome", "output"):
        parser.add_argument("--" + field, type=Path, required=True)
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)
    cases = {
        "abspos-maxwidth": (8, lambda row: row[:4], set(range(8))),
        "replaced-intrinsic": (6, lambda row: row, set(range(6))),
        # The intrinsic width of the float and its clip is the scope of the
        # correction. The fractional inline image box remains independently
        # reported rather than being declared exact at a blanket tolerance.
        "replaced-intrinsic-cases": (15, lambda row: row, set(range(15)) - {11}),
        # Last max-height-dominant transfer is an acknowledged separate gap.
        "image-ratio-width-constraints": (9, lambda row: row, set(range(8))),
    }
    env = {k: v for k, v in os.environ.items()
           if k.lower() not in {"http_proxy", "https_proxy", "all_proxy", "no_proxy"}}
    report, errors = {}, []
    fixture_dir = Path(__file__).resolve().parent / "real_layout_neutral"
    with browser_reftest.server(fixture_dir) as host:
        for name, (length, project, required) in cases.items():
            rows = {}
            url = host.origin + f"/{name}.html"
            for kind in ("chrome", "baseline", "candidate"):
                executable = getattr(args, kind).resolve()
                dst = out / f"{name}-{kind}.html"
                if kind == "chrome":
                    cmd = [str(executable), "--headless", "--no-sandbox", "--disable-gpu",
                           "--window-size=1180,690", "--force-device-scale-factor=2",
                           "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
                           "--virtual-time-budget=1000", "--dump-dom", url]
                else:
                    cmd = [str(executable), "--url", url, "--proxy", host.origin,
                           "--width", "1180", "--height", "690", "--dpr", "2",
                           "--wait-ms", "2000", "--dump-dom", str(dst),
                           "--health", str(out / f"{name}-{kind}-health.json"), "--fail-on-timeout"]
                proc = subprocess.run(cmd, capture_output=True, env=env, timeout=45)
                (out / f"{name}-{kind}-stderr.log").write_bytes(proc.stderr)
                (out / f"{name}-{kind}-stdout.log").write_bytes(proc.stdout)
                assert proc.returncode == 0, (name, kind, proc.returncode)
                if kind == "chrome":
                    dst.write_bytes(proc.stdout)
                rows[kind] = Probe(dst.read_bytes()).result
                assert len(rows[kind]) == length, (name, kind, rows[kind])
            result = {"raw": rows, "required_geometry_rows": sorted(required),
                      "old_exact_geometry_rows": 0, "new_exact_geometry_rows": 0,
                      "remaining_geometry_mismatches": [], "remaining_full_row_mismatches": []}
            for index, (chrome, baseline, candidate) in enumerate(zip(
                    rows["chrome"], rows["baseline"], rows["candidate"], strict=True)):
                target, before, after = map(project, (chrome, baseline, candidate))
                result["old_exact_geometry_rows"] += before == target
                result["new_exact_geometry_rows"] += after == target
                if after != target:
                    result["remaining_geometry_mismatches"].append(index)
                if candidate != chrome:
                    result["remaining_full_row_mismatches"].append(index)
                if index in required and after != target:
                    errors.append(f"{name}/{index}: Chrome {target}, candidate {after}")
                if before == target and after != target:
                    errors.append(f"{name}/{index}: exact baseline geometry regressed")
            report[name] = result
            print(name, json.dumps(result))
    (out / "comparison.json").write_text(json.dumps(
        {"scopes": report, "errors": errors}, indent=2) + "\n")
    if errors:
        raise SystemExit("\n".join(errors))


if __name__ == "__main__":
    main()
