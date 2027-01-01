#!/usr/bin/env python3
"""Generate CLDR timezone ID aliases from the official BCP47 JSON release."""
import argparse
import json
import tarfile
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("bcp47_archive", type=Path)
p.add_argument("output", type=Path)
a = p.parse_args()
with tarfile.open(a.bcp47_archive) as f:
    data = json.load(f.extractfile("package/bcp47/timezone.json"))["keyword"]["u"]["tz"]
aliases = {}
for item in data.values():
    if not isinstance(item, dict):
        continue
    ids = item.get("_alias", "").split()
    if not ids:
        continue
    # CLDR lists its stable internal zone first, and the contemporary IANA
    # spelling separately. The former indexes CLDR display/metazone names.
    canonical = ids[0]
    for zone in ids + ([item["_iana"]] if "_iana" in item else []):
        if zone == canonical:
            continue
        previous = aliases.setdefault(zone, canonical)
        assert previous == canonical, (zone, previous, canonical)
a.output.write_text(
    "# Generated from Unicode CLDR BCP47 48.0.0; alias -> CLDR stable timezone key.\n"
    + "".join(f"{zone}\t{stable}\n" for zone, stable in sorted(aliases.items())),
    encoding="utf8",
)
print(len(aliases), "CLDR timezone aliases")
