#!/usr/bin/env python3
"""Generate plural rule and compact exponent data from Unicode CLDR 48.

Inputs are supplemental plurals.json, ordinals.json, pluralRanges.json and
the official cldr-numbers-full-48.0.0.tgz package, not browser observations.
Only numeric skeleton divisors are needed from compact formats, not strings.
"""
import argparse
import json
from pathlib import Path
import re
import tarfile

p = argparse.ArgumentParser()
p.add_argument("cldr", type=Path)
p.add_argument("output", type=Path)
a = p.parse_args()

def supplemental(file, key):
    return json.loads((a.cldr / file).read_text(encoding="utf8"))["supplemental"][key]

cardinal = supplemental("plurals.json", "plurals-type-cardinal")
ordinal = supplemental("ordinals.json", "plurals-type-ordinal")
ranges = supplemental("pluralRanges.json", "plurals")
categories = ("zero", "one", "two", "few", "many", "other")
rows = ["# Unicode CLDR 48 supplemental plural rules/ranges and compact notation exponents.",
        "# See unit_data.LICENSE and docs/intl-plural-rules.md."]
for kind, locales in (("cardinal", cardinal), ("ordinal", ordinal)):
    for locale, rules in sorted(locales.items()):
        for category in categories:
            field = "pluralRule-count-" + category
            if field in rules:
                condition = rules[field].split("@", 1)[0].strip()
                if condition:
                    for relation in re.split(r" (?:and|or) ", condition):
                        assert re.fullmatch(r"[nivwftce](?: % [0-9]+)? (?:!=|=) [0-9.,]+", relation), (locale, relation)
                row = ("P", locale, kind, category)
                rows.append("\t".join((*row, condition) if condition else row))
for locale, rules in sorted(ranges.items()):
    for key, result in sorted(rules.items()):
        match = re.fullmatch(r"pluralRange-start-(\w+)-end-(\w+)", key)
        assert match and result in categories
        rows.append("\t".join(("R", locale, *match.groups(), result)))

def skeleton_zero_count(pattern):
    # Parse apostrophe-quoted LDML literals, then count only the numeric
    # placeholder's zero digits. A literal "0" explicitly disables compact.
    if pattern == "0":
        return None
    quoted = False
    for index, char in enumerate(pattern):
        if char == "'":
            quoted = not quoted
        elif not quoted and char in "0#":
            return max(1, len(re.match(r"[0#.,]+", pattern[index:])[0].replace("#", "").replace(".", "").replace(",", "")))
    # Some CLDR plural categories spell the number outright (e.g. one
    # thousand). The standard "other" pattern normally has a skeleton.
    return 1

with tarfile.open(a.cldr / "cldr-numbers-full-48.0.0.tgz") as archive:
    members = {m.name.split("/")[2]: m for m in archive.getmembers()
               if m.name.endswith("/numbers.json")}
    wanted = set(cardinal) | set(ordinal) | {"und"}
    for locale in sorted(wanted):
        if locale not in members:
            # Missing number data inherits the actual CLDR root data.
            continue
        data = json.load(archive.extractfile(members[locale]))["main"][locale]["numbers"]
        numbering = data["defaultNumberingSystem"]
        for width in ("short", "long"):
            patterns = None
            for system in (numbering, "latn"):
                cand = data.get("decimalFormats-numberSystem-" + system, {}).get(width, {}).get("decimalFormat")
                if cand is not None:
                    patterns = cand
                    break
            if patterns is None:
                continue
            for key, pattern in sorted(patterns.items(), key=lambda kv: int(kv[0].split("-")[0])):
                match = re.fullmatch(r"(10{3,})-count-other", key)
                if not match:
                    continue
                magnitude = len(match[1]) - 1
                zeros = skeleton_zero_count(pattern)
                divisor = 0 if zeros is None else magnitude - zeros + 1
                assert 0 <= divisor <= magnitude, (locale, width, key, pattern)
                rows.append("\t".join(("C", locale, width, str(magnitude), str(divisor))))
a.output.write_text("\n".join(rows) + "\n", encoding="utf8")
print(f"{len(cardinal)} cardinal locales, {len(ordinal)} ordinal locales, {len(ranges)} plural-range locales, {len(rows)-2} data rows")
