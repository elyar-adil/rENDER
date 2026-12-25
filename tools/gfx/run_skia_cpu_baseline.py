"""Same-host, bidirectional fixture-block CPU benchmark driver.

Only the exact synthetic A/B fixture files are read or regenerated. Backend
process startup and file I/O are outside the subprograms' timed intervals.
"""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time

TEST = (
    "graphics::alpha_compute::tests::benchmark::skia_export::"
    "export_neutral_skia_fixtures_and_measure_actual_cpu"
)
FIXTURES = tuple(
    f"{case}-{size}-{alpha}"
    for case in ("sparse", "overlap")
    for size in ("640x360", "1280x720")
    for alpha in ("alpha", "opaque")
)

def require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)

def sha(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def runs(args, deadline: float, env=None) -> str:
    remaining = deadline - time.monotonic()
    require(remaining > 0, "cross-backend driver exceeded bounded time budget")
    result = subprocess.run(
        [str(arg) for arg in args], env=env, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        timeout=min(120, remaining), check=False,
    )
    print(result.stdout, end="" if result.stdout.endswith("\n") else "\n", flush=True)
    require(result.returncode == 0, f"backend exited {result.returncode}")
    return result.stdout

def marker_lines(output: str, marker: str) -> list[str]:
    return [line[line.index(marker):] for line in output.splitlines()
            if marker in line]

def check_series(output: str, marker: str, fixture: str, paths: set[str]) -> None:
    rows = marker_lines(output, marker)
    expected = {path: set(range(21)) for path in paths}
    observed = {path: set() for path in paths}
    require(len(rows) == len(paths) * 21, f"{fixture}: invalid sample count")
    for row in rows:
        fields = dict(field.split("=", 1) for field in row.split()[1:] if "=" in field)
        require(fields.get("fixture") == fixture, "unexpected fixture")
        path = fields["path"]
        require(path in expected, "unexpected measurement path")
        idx = int(fields["index"])
        require(idx in expected[path] and idx not in observed[path], "sample index")
        require(int(fields["ns"]) > 0, "nonpositive latency")
        observed[path].add(idx)
    require(observed == expected, "incomplete measurement series")

def verify_inputs(source: Path, generated: Path, fixture: str) -> None:
    names = {f"{fixture}-{state}.{extension}" for state in ("a", "b")
             for extension in ("scene", "rgba")}
    require({p.name for p in generated.iterdir()} == names, "unexpected generated fixtures")
    for name in sorted(names):
        require(sha(source / name) == sha(generated / name), f"changed fixture {name}")

def run_rust(binary: Path, source: Path, work: Path, fixture: str, deadline: float) -> None:
    with tempfile.TemporaryDirectory(prefix="rust-", dir=work) as generated:
        env = os.environ.copy()
        env.update(RENDER_GFX_SKIA_FIXTURE_DIR=generated,
                   RENDER_GFX_SKIA_FIXTURE_MODE="measure",
                   RENDER_GFX_SKIA_FIXTURE_FILTER=fixture)
        output = runs([binary, TEST, "--exact", "--ignored", "--nocapture"], deadline, env)
        require(f"RENDER_SKIA_MEASURE_PASS fixture={fixture}" in output, "Rust measure marker")
        require(f"RENDER_CPU_INPLACE_BENCH_PASS fixture={fixture}" in output, "exact in-place allocation/pixel marker")
        check_series(output, "RENDER_SKIA_CPU_SAMPLE ", fixture,
                     {"full", "retained_owned", "fast_full_prepared", "fast_full_lower",
                      "retained_inplace", "retained_inplace_lower"})
        require(len(marker_lines(output, "RENDER_SKIA_CPU_BASELINE ")) == 6, "Rust summaries")
        work_rows = marker_lines(output, "RENDER_CPU_DIRECT_WORK ")
        require(len(work_rows) == 8, "missing full/inplace actual work counters")
        in_place = [row for row in work_rows if "path=retained_inplace" in row]
        require(len(in_place) == 4 and all("dirty_pixels: 480," in row and
                "surface_allocations: 0" in row for row in in_place), "in-place work counters")
        verify_inputs(source, Path(generated), fixture)

def run_skia(binary: Path, source: Path, fixture: str, deadline: float) -> None:
    output = runs([binary, source, fixture], deadline)
    require(f"SKIA_NATIVE_CPU_BASELINE_PASS fixture={fixture}" in output, "Skia marker")
    check_series(output, "SKIA_CPU_SAMPLE ", fixture,
                 {"full", "retained_owned", "retained_inplace"})
    require(len(marker_lines(output, "SKIA_CPU_BASELINE ")) == 3, "Skia summaries")
    diff = marker_lines(output, "SKIA_PIXEL_DIFF ")
    require(len(diff) == 2, "missing independent native pixel reports")
    require(any("state=a " in line for line in diff), "missing A pixel report")
    require(any("state=b " in line for line in diff), "missing B pixel report")
    require(all(f"fixture={fixture} " in line for line in diff), "wrong fixture")
    if fixture.endswith("-opaque"):
        require(all("exact=true" in line and "max_abs_channel=0 " in line for line in diff),
                "opaque exact-equivalence gate failed")

def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rust-bin", type=Path, required=True)
    parser.add_argument("--skia-bin", type=Path, required=True)
    parser.add_argument("--fixture-dir", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    args = parser.parse_args()
    for p in (args.rust_bin, args.skia_bin, args.fixture_dir, args.work_dir):
        require(p.is_absolute() and p.exists(), f"invalid absolute input: {p}")
    names = {f"{f}-{s}.{e}" for f in FIXTURES for s in ("a", "b") for e in ("scene", "rgba")}
    require({p.name for p in args.fixture_dir.iterdir()} == names, "fixed fixture inventory")
    baseline_hashes = {n: sha(args.fixture_dir/n) for n in names}
    deadline = time.monotonic() + 230.0
    for fixture_index, fixture in enumerate(FIXTURES):
        for block in range(2):
            backends = ("rust", "skia") if (fixture_index + block) % 2 == 0 else ("skia", "rust")
            for backend in backends:
                print(f"SKIA_CROSS_BACKEND_BLOCK fixture={fixture} block={block} "
                      f"order={','.join(backends)} backend={backend}", flush=True)
                if backend == "rust":
                    run_rust(args.rust_bin, args.fixture_dir, args.work_dir, fixture, deadline)
                else:
                    run_skia(args.skia_bin, args.fixture_dir, fixture, deadline)
    require(baseline_hashes == {n: sha(args.fixture_dir/n) for n in names},
            "baseline fixture inputs modified")
    print("SKIA_CROSS_BACKEND_PASS 16 paired fixture blocks, 32 invocations, "
          "2016 render-core and 1008 native Skia raw samples")

if __name__ == "__main__":
    main()
