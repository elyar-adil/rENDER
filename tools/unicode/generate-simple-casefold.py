#!/usr/bin/env python3
"""Generate complete Unicode 17.0 simple/common folding and inverse classes.

Source: https://www.unicode.org/Public/17.0.0/ucd/CaseFolding.txt
Usage: python3 tools/unicode/generate-simple-casefold.py /path/CaseFolding.txt
Only C and S mappings are used by ECMAScript Canonicalize, not F or T.
"""
from collections import defaultdict
from hashlib import sha256
from pathlib import Path
import subprocess
import sys

SHA = "ff8d8fefbf123574205085d6714c36149eb946d717a0c585c27f0f4ef58c4183"


def main():
    source = Path(sys.argv[1]).read_bytes()
    assert sha256(source).hexdigest() == SHA
    mappings = {}
    for line in source.decode("utf-8").splitlines():
        info = line.partition("#")[0].strip()
        if not info:
            continue
        point, status, target, *_ = map(str.strip, info.split(";"))
        if status not in {"C", "S"}:
            continue
        assert len(target.split()) == 1
        mappings[int(point, 16)] = int(target, 16)
    groups = defaultdict(set)
    for point, target in mappings.items():
        assert mappings.get(target, target) == target
        groups[target].update((point, target))
    data = [
        "// Generated from Unicode 17.0 CaseFolding.txt by tools/unicode/generate-simple-casefold.py.",
        "// Copyright © 2025 Unicode, Inc. SPDX-License-Identifier: Unicode-3.0",
        "// See simple_casefold_data.LICENSE. Complete C/S mappings, not F or Turkic T.",
        "pub(super) const FOLDS: &[(u32, u32)] = &[",
    ]
    data.extend(f"    ({x:#x}, {y:#x})," for x, y in sorted(mappings.items()))
    data.extend(["];", "", "pub(super) const EQUIVALENTS: &[(u32, &[u32])] = &["])
    for canonical, group in sorted(groups.items()):
        data.append(f"    ({canonical:#x}, &[" + ", ".join(f"{x:#x}" for x in sorted(group)) + "]),")
    data.extend(["];", ""])
    target = Path(__file__).resolve().parents[2] / "crates/render-js/src/regex/simple_casefold_data.rs"
    target.write_text("\n".join(data), encoding="utf-8")
    subprocess.run(["rustfmt", "--edition", "2024", str(target)], check=True)
    print(len(mappings), "folds;", len(groups), "equivalence classes")


if __name__ == "__main__":
    main()
