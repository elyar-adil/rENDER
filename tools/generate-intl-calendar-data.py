#!/usr/bin/env python3
"""Generate lazy calendar-specific overlays from complete CLDR 48 releases."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import tarfile
import zlib

PACKAGES = (
    "buddhist", "chinese", "coptic", "dangi", "ethiopic", "hebrew", "indian",
    "islamic", "japanese", "persian", "roc",
)
# CLDR names differ from BCP47 identifiers for these calendar types.
CALENDARS = {
    "buddhist": "buddhist",
    "chinese": "chinese",
    "coptic": "coptic",
    "dangi": "dangi",
    "ethiopic": "ethiopic",
    "ethiopic-amete-alem": "ethioaa",
    "hebrew": "hebrew",
    "indian": "indian",
    "islamic-civil": "islamic-civil",
    "islamic-tbla": "islamic-tbla",
    "islamic-umalqura": "islamic-umalqura",
    "japanese": "japanese",
    "persian": "persian",
    "roc": "roc",
    "gregorian": "gregory",
}
WIDTHS = ("full", "long", "medium", "short")

def emit(*fields):
    assert all(not any(c in str(f) for c in "\t\n\r") for f in fields), fields
    return "\t".join(map(str, fields)) + "\n"

def text(value):
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        return value.get("_value", "")
    return ""

def nested_names(rows, code, group, value):
    for context, widths in value.items():
        if context.startswith("_") or not isinstance(widths, dict):
            continue
        for width, values in widths.items():
            if width.startswith("_") or not isinstance(values, dict):
                continue
            for key, value in values.items():
                if not key.startswith("_") and isinstance(value, str):
                    rows.append(emit(code, *group, context, width, key, value))

def overlay(data, era_codes):
    rows = []
    for kind in ("months", "days", "dayPeriods"):
        nested_names(rows, "N", [kind], data.get(kind, {}))
    for width, values in data.get("eras", {}).items():
        for key, value in values.items():
            if isinstance(value, str):
                rows.append(emit("E", width, key, value))
                # Map genuine supplemental CLDR era names as well as numeric
                # keys. Alias strings are official data, not inferred names.
                for alias in era_codes.get(key, ()):
                    rows.append(emit("E", width, alias, value))
    nested_names(rows, "P", [], data.get("monthPatterns", {}))
    # Cyclic years are a distinct field in Chinese and Dangi calendars.
    nested_names(rows, "C", [], data.get("cyclicNameSets", {}).get("years", {}))
    for kind, group in (("date", data["dateFormats"]), ("time", data["timeFormats"])):
        for width in WIDTHS:
            if width in group:
                rows.append(emit("F", kind, width, text(group.get(width + "-alt-ascii", group[width]))))
    for width in WIDTHS:
        if width in data["dateTimeFormats"]:
            rows.append(emit("F", "join", width, text(data["dateTimeFormats"][width])))
    for width, value in data.get("dateTimeFormats-atTime", {}).get("standard", {}).items():
        rows.append(emit("F", "atTime", width, text(value)))
    available = data["dateTimeFormats"]["availableFormats"]
    for skeleton, pattern in available.items():
        if skeleton.endswith("-alt-ascii"):
            continue
        value = text(available.get(skeleton + "-alt-ascii", pattern))
        if value:
            rows.append(emit("A", skeleton, value))
    for field, pattern in data["dateTimeFormats"].get("appendItems", {}).items():
        value = text(pattern)
        if value:
            rows.append(emit("J", field, value))
    for skeleton, patterns in data["dateTimeFormats"]["intervalFormats"].items():
        if isinstance(patterns, str):
            rows.append(emit("I", skeleton, "fallback", patterns))
        else:
            for difference, pattern in patterns.items():
                value = text(pattern)
                if value:
                    rows.append(emit("I", skeleton, difference, value))
    return "".join(rows).encode("utf8")

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("cldr", type=Path)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    core = args.cldr / "cldr-core-48.0.0.tgz"
    with tarfile.open(core) as archive:
        def supplemental(name):
            return json.load(archive.extractfile(f"package/supplemental/{name}.json"))["supplemental"]
        prefs = supplemental("calendarPreferenceData")["calendarPreferenceData"]
        eras = supplemental("calendarData")["calendarData"]
    era_codes = {}
    for cal, data in eras.items():
        era_codes[cal] = {
            key: tuple(filter(None, [value.get("_code"), *value.get("_aliases", "").split()]))
            for key, value in data.get("eras", {}).items()
        }

    data = {}
    locale_sets = {}
    for package in PACKAGES:
        with tarfile.open(args.cldr / f"cldr-cal-{package}-full-48.0.0.tgz", "r|gz") as archive:
            for member in archive:
                match = re.fullmatch(r"package/main/([^/]+)/ca-([^/]+)\.json", member.name)
                if not match:
                    continue
                locale, cal = match.groups()
                if cal not in CALENDARS:
                    continue
                calendar = CALENDARS[cal]
                obj = json.load(archive.extractfile(member))
                assert obj["main"][locale]["identity"].get("language")
                obj = obj["main"][locale]["dates"]["calendars"][cal]
                key = f"{calendar}:{locale}"
                assert key not in data, key
                data[key] = overlay(obj, era_codes.get(cal, {}))
                locale_sets.setdefault(calendar, set()).add(locale)
    # The official full releases must have identical locale coverage, including
    # the Gregorian locales. A malformed/truncated archive must not silently
    # create fallback behavior or omit a calendar.
    with tarfile.open(args.cldr / "cldr-dates-full-48.0.0.tgz", "r|gz") as archive:
        gregorian = {
            m.name.split("/")[2]
            for m in archive if m.name.endswith("/ca-gregorian.json")
        }
    assert len(gregorian) == 766
    assert set(locale_sets) == set(CALENDARS.values()) - {"gregory"}
    assert all(locale_set == gregorian for locale_set in locale_sets.values())

    blob = bytearray()
    seen = {}
    entries = []
    for key, raw in sorted(data.items()):
        # Keep unique slices only, checking exact bytes (not only a hash).
        location = seen.get(raw)
        if location is None:
            start = len(blob)
            blob.extend(zlib.compress(raw, 9))
            location = (start, len(blob), len(raw))
            seen[raw] = location
        entries.append((key, *location))
    helper = importlib.util.spec_from_file_location("intl_date_chunks", Path(__file__).with_name("intl-date-chunks.py"))
    chunks = importlib.util.module_from_spec(helper)
    helper.loader.exec_module(chunks)
    compressed_records = (blob[start:end] for start, end, _ in sorted(set(seen.values())))
    offset, digest, chunk_count = chunks.write_chunks(args.directory, "date_calendar_data", compressed_records)
    assert offset == len(blob)
    assert digest == hashlib.sha256(blob).hexdigest()
    index_dir = args.directory / "date_calendar_data_index"
    index_dir.mkdir(exist_ok=True)
    for old in index_dir.glob("*.rs"):
        old.unlink()
    grouped = {}
    for key, start, end, size in entries:
        calendar, locale = key.split(":", 1)
        grouped.setdefault(calendar, []).append((locale, start, end, size))
    for calendar, records in sorted(grouped.items()):
        (index_dir / f"{calendar}.rs").write_text(
            "// Generated from Unicode CLDR 48. Do not edit.\n&[\n"
            + "".join(
                f'    ("{locale}", {start:_}, {end:_}, {size:_}),\n'
                for locale, start, end, size in records
            )
            + "]\n", encoding="utf8",
        )
    (args.directory / "date_calendar_data_index.rs").write_text(
        "// Generated exclusively from Unicode CLDR 48 full calendar packages. Do not edit.\n"
        "pub(super) type LocaleRecord = (&'static str, usize, usize, usize);\n"
        "pub(super) const CALENDARS: &[(&str, &[LocaleRecord])] = &[\n"
        + "".join(
            f'    ("{calendar}", include!("date_calendar_data_index/{calendar}.rs")),\n'
            for calendar in sorted(grouped)
        )
        + "];\n"
        "pub(super) const DEFAULT_CALENDARS: &[(&str, &str)] = &[\n"
        + "".join(
            f'    ("{region}", "{next(CALENDARS[c] for c in calendars if c in CALENDARS)}"),\n'
            for region, calendars in sorted(prefs.items())
        )
        + "];\n", encoding="utf8"
    )
    print(f"{len(entries)} calendar/locale pairs, {len(seen)} unique compressed slices, "
          f"{len(blob)} bytes, {chunk_count} chunks, sha256={digest}")
    print("Calendar defaults: territory preferences from calendarPreferenceData.json, first supported real calendar.")

if __name__ == "__main__":
    main()
