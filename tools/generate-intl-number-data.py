#!/usr/bin/env python3
"""Derive locale-specific number affixes and notation patterns from CLDR48.

Inputs are unmodified cldr-json release 48.0.0 numbers.json/currencies.json per
locale, cldr-core/supplemental/pluralRanges.json, and Unicode CLDR release-48 common/main/root.xml. See accompanying
unit_data.LICENSE. Generated text is consumed lazily one locale at a time.
Source: https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json
"""
import argparse, json, pathlib, re
import xml.etree.ElementTree as ET

LOCALES = "en en-GB es de zh zh-Hant sr sr-Latn ja ko fr ru ar hi id pt it en-IN pt-PT th".split()

def row(kind, *fields):
    fields = [str(x) for x in fields]
    if any("\t" in x or "\n" in x or "\r" in x for x in fields):
        raise ValueError(fields)
    return "\t".join([kind, *fields])

def load(root, kind, locale):
    return json.loads((root / f"{kind}-{locale}.json").read_text(encoding="utf-8"))["main"][locale]["numbers"]

def generate(root):
    out = ["# CLDR JSON 48.0.0 and root.xml release-48; see unit_data.LICENSE and tools/generate-intl-number-data.py.", "L\troot"]
    root_xml = ET.parse(root / "root.xml").getroot()
    for symbols in root_xml.findall("./numbers/symbols"):
        system = symbols.attrib["numberSystem"]
        if symbols.find("alias") is not None:
            continue
        fields = [symbols.findtext(k) for k in ("nan","infinity","exponential","percentSign","currencyDecimal","currencyGroup","approximatelySign")]
        if None in fields[:4]:
            continue
        out.append(row("S",system,*[x or "" for x in fields]))
    plural_ranges = json.loads((root / "pluralRanges.json").read_text(encoding="utf-8"))["supplemental"]["plurals"]
    for locale in LOCALES:
        out.append(row("L",locale))
        n=load(root,"numbers",locale)
        cs=load(root,"currencies",locale)["currencies"]
        parent_range = plural_ranges.get(locale, plural_ranges.get(locale.split("-")[0], {}))
        for key,category in sorted(parent_range.items()):
            m=re.fullmatch(r"pluralRange-start-([a-z]+)-end-([a-z]+)",key)
            if m:out.append(row("G",m[1],m[2],category))
        for key,value in sorted(n.items()):
            if key.startswith("miscPatterns-numberSystem-") and "range" in value:
                sys=key.removeprefix("miscPatterns-numberSystem-")
                out.append(row("R",sys,value["range"]))
            if key.startswith("symbols-numberSystem-"):
                sys=key.removeprefix("symbols-numberSystem-")
                fields=[value.get(k,"") for k in ("nan","infinity","exponential","percentSign","currencyDecimal","currencyGroup","approximatelySign")]
                if all(fields[:4]):out.append(row("S",sys,*fields))
            for kind in ["decimalFormats","percentFormats","currencyFormats","scientificFormats"]:
                if not key.startswith(kind+"-numberSystem-"):continue
                sys=key.removeprefix(kind+"-numberSystem-")
                if kind=="decimalFormats":
                    for width in ("short","long"):
                        for k,pattern in sorted(value.get(width,{}).get("decimalFormat",{}).items()):
                            m=re.fullmatch(r"(1[0]+)-count-([a-z]+)",k)
                            if m:out.append(row("Q",sys,width,len(m[1])-1,m[2],pattern))
                if kind=="percentFormats" and "standard" in value:
                    out.append(row("F",sys,"percent",value["standard"]))
                if kind=="scientificFormats" and "standard" in value:
                    out.append(row("F",sys,"scientific",value["standard"]))
                if kind=="currencyFormats":
                    for name in ("standard","standard-alphaNextToNumber","accounting","accounting-alphaNextToNumber"):
                        if name in value:out.append(row("F",sys,name,value[name]))
                    for k,pattern in sorted(value.items()):
                        if k.startswith("unitPattern-count-"):out.append(row("U",sys,k.removeprefix("unitPattern-count-"),pattern))
                    for k,pattern in sorted(value.get("short",{}).get("standard",{}).items()):
                        m=re.fullmatch(r"(1[0]+)-count-([a-z]+)(-alt-alphaNextToNumber)?",k)
                        if m:out.append(row("Q",sys,"currency-alpha" if m[3] else "currency",len(m[1])-1,m[2],pattern))
        for code,value in sorted(cs.items()):
            if not re.fullmatch(r"[A-Z]{3}",code):continue
            symbol=value.get("symbol",code)
            out.append(row("K",code,symbol,value.get("symbol-alt-narrow",symbol),value.get("displayName",code)))
            for k,name in sorted(value.items()):
                if k.startswith("displayName-count-"):out.append(row("M",code,k.removeprefix("displayName-count-"),name))
    return "\n".join(out)+"\n"

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source",type=pathlib.Path)
    parser.add_argument("output",type=pathlib.Path)
    args=parser.parse_args()
    args.output.write_text(generate(args.source),encoding="utf-8")
