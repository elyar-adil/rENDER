#!/usr/bin/env python3
"""Validate exact desktop CI artifacts before constructing preview assets."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import tomllib

TARGETS = {
    "darwin-arm64": ("zip",),
    "darwin-x64": ("zip",),
    "win32-x64": ("zip",),
    "linux-x64": ("deb", "tar.gz"),
}

def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()

def prepare(root, out, version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("invalid workspace version")
    root, out = Path(root), Path(out)
    if out.exists() and any(out.iterdir()):
        raise ValueError("release asset directory must be empty")
    sources = {}
    for target, suffixes in TARGETS.items():
        folder = root / f"rENDER-{target}"
        report = json.loads((folder / "smoke.json").read_text(encoding="utf-8"))
        for check in ("headless", "native"):
            observation = report.get(check)
            if not isinstance(observation, dict) or observation.get("width", 0) <= 0 or observation.get("height", 0) <= 0:
                raise ValueError(f"{target}: missing passed {check} smoke dimensions")
        wanted = {f"rENDER-{version}-{target}.{suffix}" for suffix in suffixes}
        checks = {}
        for line in (folder / "SHA256SUMS.txt").read_text(encoding="utf-8").splitlines():
            match = re.fullmatch(r"([a-f0-9]{64})  ([A-Za-z0-9.-]+)", line)
            if not match or match[2] in checks:
                raise ValueError(f"{target}: invalid checksum manifest")
            checks[match[2]] = match[1]
        if set(checks) != wanted:
            raise ValueError(f"{target}: wrong package filenames")
        for name in sorted(wanted):
            path = folder / name
            if not path.is_file() or path.is_symlink() or not path.stat().st_size or digest(path) != checks[name]:
                raise ValueError(f"{target}: package failed verification: {name}")
            sources[name] = (path, checks[name])
    out.mkdir(parents=True, exist_ok=True)
    for name, (path, sha) in sorted(sources.items()):
        shutil.copyfile(path, out / name)
        if digest(out / name) != sha:
            raise ValueError(f"copied asset checksum mismatch: {name}")
    (out / "SHA256SUMS.txt").write_text(
        "".join(f"{sha}  {name}\n" for name, (_, sha) in sorted(sources.items())),
        encoding="utf-8",
    )
    return sorted(sources)

def verify_remote_assets(folder, assets):
    """Require uploaded bytes and server SHA-256 to match every local asset."""
    folder = Path(folder)
    expected = {p.name: p for p in folder.iterdir() if p.is_file()}
    observed = {}
    for asset in assets:
        name = asset.get("name")
        if name in observed or name not in expected:
            raise ValueError("unexpected or duplicate remote release asset")
        path = expected[name]
        if (asset.get("state") != "uploaded" or asset.get("size") != path.stat().st_size
                or asset.get("digest") != f"sha256:{digest(path)}"):
            raise ValueError(f"remote asset verification failed: {name}")
        observed[name] = True
    if set(observed) != set(expected):
        raise ValueError("release does not have all verified assets")

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--remote-assets", type=Path)
    args = parser.parse_args()
    if args.remote_assets:
        verify_remote_assets(args.out, json.loads(args.remote_assets.read_text(encoding="utf-8")))
    elif args.artifacts:
        version = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
        print("Verified:", ", ".join(prepare(args.artifacts, args.out, version)))
    else:
        parser.error("need --artifacts or --remote-assets")

if __name__ == "__main__":
    main()
