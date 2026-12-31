#!/usr/bin/env python3
"""Derive compact runtime data from unmodified Unicode CLDR JSON 48.0.0.

Input directory contains upstream cldr-units-full/main/{locale}/units.json,
cldr-numbers-full/main/{locale}/numbers.json, cldr-core/supplemental/{plurals,
numberingSystems}.json, common/main/root.xml from Unicode CLDR release-48, and
cldr-numbers-full/main/en/currencies.json plus currencyData.json, renamed
units-{locale}.json etc. Source:
https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json
Root symbols: https://github.com/unicode-org/cldr/tree/release-48/common/main/root.xml
The accompanying Unicode data license applies to generated TSV.
"""
import argparse, json, pathlib, re
import xml.etree.ElementTree as ET
LOCALES = "en en-GB es de zh zh-Hant sr sr-Latn ja ko fr ru ar hi id pt it en-IN pt-PT th".split()
UNITS = "acre bit byte celsius centimeter day degree fahrenheit fluid-ounce foot gallon gigabit gigabyte gram hectare hour inch kilobit kilobyte kilogram kilometer liter megabit megabyte meter microsecond mile mile-scandinavian milliliter millimeter millisecond minute month nanosecond ounce percent petabyte pound second stone terabit terabyte week yard year".split()
def load(root, name):
    return json.loads((root / (name + ".json")).read_text(encoding="utf-8"))
def sanctioned(unit):
    if unit in UNITS: return True
    return "-per-" in unit and all(x in UNITS for x in unit.split("-per-")) and unit.count("-per-")==1
def row(kind, *fields):
    fields = [str(x) for x in fields]
    if any("\t" in x or "\n" in x or "\r" in x for x in fields):
        raise ValueError(fields)
    return "\t".join([kind, *fields])
def generate(root):
    out = ["# Derived from Unicode CLDR JSON 48.0.0 and CLDR release-48 root.xml; see unit_data.LICENSE and tools/generate-intl-unit-data.py."]
    numbering = load(root, "numberingSystems")["supplemental"]["numberingSystems"]
    for name, obj in sorted(numbering.items()):
        if obj["_type"] == "numeric":
            digits = obj["_digits"]
            assert len(digits) == 10
            out.append(row("D", name, digits))
    currencies = load(root, "currencies-en")["main"]["en"]["numbers"]["currencies"]
    currency_data = load(root, "currencyData")["supplemental"]["currencyData"]["fractions"]
    for code, data in sorted(currencies.items()):
        if re.fullmatch(r"[A-Z]{3}", code):
            digits = currency_data.get(code, currency_data["DEFAULT"])["_digits"]
            out.append(row("K", code, digits, data.get("symbol", code)))
    # Number systems with dedicated root symbol tables inherit those
    # symbols when the locale does not provide a specific override. Other
    # numeric systems alias the current locale's Latin table in CLDR.
    root_xml = ET.parse(root / "root.xml").getroot()
    for symbols in root_xml.findall("./numbers/symbols"):
        system = symbols.attrib["numberSystem"]
        if system not in numbering or numbering[system]["_type"] != "numeric" or symbols.find("alias") is not None:
            continue
        fields = [symbols.findtext(k) for k in ("decimal","group","minusSign","plusSign","timeSeparator")]
        if None in fields:
            continue
        out.append(row("S", "root", system, *fields, 3, 3))
    plurals = load(root, "plurals")["supplemental"]["plurals-type-cardinal"]
    widths = "long short narrow".split()
    for locale in LOCALES:
        units = load(root, "units-" + locale)["main"][locale]["units"]
        numbers = load(root, "numbers-" + locale)["main"][locale]["numbers"]
        default = numbers["defaultNumberingSystem"]
        minimum_grouping = numbers.get("minimumGroupingDigits", "1")
        pattern = units["durationUnit-type-hms"]["durationUnitPattern"]
        # CLDR's digital pattern gives the separators and hour padding.
        match = re.fullmatch(r"(h+)(.+?)(m+)(.+?)(s+)", pattern)
        if not match: raise ValueError((locale,pattern))
        out.append(row("L", locale, default, minimum_grouping, match[2], match[4], int(len(match[1]) > 1)))
        for key, value in sorted(numbers.items()):
            if not key.startswith("symbols-numberSystem-"): continue
            system = key.removeprefix("symbols-numberSystem-")
            if system not in numbering or numbering[system]["_type"] != "numeric": continue
            fmt = numbers.get("decimalFormats-numberSystem-" + system, {})
            integer = fmt.get("standard", "#,##0.###").split(".")[0]
            groups = integer.split(",")
            primary = len(groups[-1]) if len(groups)>1 else 3
            secondary = len(groups[-2]) if len(groups)>2 else primary
            out.append(row("S", locale, system, value["decimal"], value["group"], value["minusSign"], value["plusSign"], value.get("timeSeparator", ":"), primary, secondary))
        rules = plurals.get(locale, plurals.get(locale.split("-")[0], {}))
        for key, text in sorted(rules.items()):
            category = key.split("-")[-1]
            clause = text.split("@")[0].strip()
            if clause: out.append(row("P", locale, category, clause))
        for width in widths:
            table = units[width]
            out.append(row("C", locale, width, table["per"]["compoundUnitPattern"]))
            seen = set()
            for key, obj in sorted(table.items()):
                if "-" not in key or not isinstance(obj, dict): continue
                unit = key.split("-", 1)[1]
                if not sanctioned(unit): continue
                if unit in seen: raise ValueError((locale,width,unit))
                seen.add(unit)
                for cat, pattern in sorted(obj.items()):
                    if cat.startswith("unitPattern-count-"):
                        out.append(row("U", locale, width, unit, cat.removeprefix("unitPattern-count-"), pattern))
                    elif cat == "perUnitPattern":
                        out.append(row("R", locale, width, unit, pattern))
                    elif cat == "displayName":
                        out.append(row("N", locale, width, unit, pattern))
            if not set(UNITS).issubset(seen): raise ValueError((locale,width,set(UNITS)-seen))
    return "\n".join(out) + "\n"
if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument("output", type=pathlib.Path)
    args = parser.parse_args()
    args.output.write_text(generate(args.source), encoding="utf-8")
