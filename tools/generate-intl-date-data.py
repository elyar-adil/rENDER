#!/usr/bin/env python3
"""Generate locale-indexed Gregorian date and time-zone names from CLDR 48.

Uses the official cldr-dates-full, cldr-core and cldr-numbers-full release packages. The runtime
can parse individual locale slices without materializing every locale.
"""
import argparse
import json
from pathlib import Path
import re
import tarfile
import zlib
import importlib.util

p=argparse.ArgumentParser()
p.add_argument("cldr",type=Path)
p.add_argument("directory",type=Path)
a=p.parse_args()
# Read compressed tar entries sequentially once. Repeated random extraction
# from gzip rewinds the stream and is unnecessarily slow.
members={}
with tarfile.open(a.cldr/"cldr-dates-full-48.0.0.tgz", "r|gz") as dates:
    for m in dates:
        if m.name.endswith(("/ca-gregorian.json", "/timeZoneNames.json", "/dateFields.json")):
            members[m.name]=dates.extractfile(m).read()
core=tarfile.open(a.cldr/"cldr-core-48.0.0.tgz")
def load_locale(locale,file):
    return json.loads(members[f"package/main/{locale}/{file}"])["main"][locale]["dates"]
def supp(file):
    return json.load(core.extractfile(f"package/supplemental/{file}"))["supplemental"]
locales=sorted({n.split("/")[2] for n in members if n.endswith("/ca-gregorian.json")})
periods=supp("dayPeriods.json")["dayPeriodRuleSet"]
meta=supp("metaZones.json")["metaZones"]
time_data=supp("timeData.json")["timeData"]
rows=[]
index=[]
unique_slices={}
offset=0
def emit(*fields):
    assert all("\t" not in str(f) and "\n" not in str(f) and "\r" not in str(f) for f in fields),fields
    return "\t".join(map(str,fields))+"\n"
def text(v):
    if isinstance(v,str):return v
    if isinstance(v,dict):return v.get("_value","")
    return ""
def names(name, obj):
    result=[]
    for context,widths in obj.items():
        if context.startswith("_"):continue
        for width,values in widths.items():
            if width.startswith("_"):continue
            for key,value in values.items():
                if isinstance(value,str) and not key.startswith("_"):
                    result.append(emit("N",name,context,width,key,value))
    return result
def tz_names(prefix, obj, code, result):
    for width in ("long","short"):
        for kind,value in obj.get(width,{}).items():
            if isinstance(value,str):result.append(emit(code,prefix,width,kind,value))
    if isinstance(obj.get("exemplarCity"),str):result.append(emit("Z",prefix,"city","name",obj["exemplarCity"]))
    for key,value in obj.items():
        if key not in ("short","long") and isinstance(value,dict):
            tz_names(prefix+"/"+key if prefix else key,value,code,result)
def choose_dayperiod(locale):
    while locale:
        if locale in periods:return periods[locale]
        locale=locale.rsplit("-",1)[0] if "-" in locale else ""
    return {}
for locale in locales:
    rows_local=[]
    greg=load_locale(locale,"ca-gregorian.json")["calendars"]["gregorian"]
    for kind in ("months","days","dayPeriods"):
        rows_local.extend(names(kind,greg[kind]))
    for width,values in greg["eras"].items():
        for key,value in values.items():
            if isinstance(value,str):rows_local.append(emit("E",width,key,value))
    for kind,group in (("date",greg["dateFormats"]),("time",greg["timeFormats"])):
        for width,value in group.items():
            if width in ("full","long","medium","short"):
                rows_local.append(emit("F",kind,width,text(group.get(width+"-alt-ascii",value))))
    for width,value in greg["dateTimeFormats"].items():
        if width in ("full","long","medium","short"):
            rows_local.append(emit("F","join",width,text(value)))
    for width,value in greg.get("dateTimeFormats-atTime",{}).get("standard",{}).items():
        rows_local.append(emit("F","atTime",width,text(value)))
    for skeleton,pattern in greg["dateTimeFormats"]["availableFormats"].items():
        # Retain genuine available-format skeletons; alternate plural and
        # ASCII entries are selected by the renderer only when applicable.
        if skeleton.endswith("-alt-ascii"):continue
        pattern=text(greg["dateTimeFormats"]["availableFormats"].get(skeleton+"-alt-ascii",pattern))
        if pattern:rows_local.append(emit("A",skeleton,pattern))
    for field,pattern in greg["dateTimeFormats"].get("appendItems",{}).items():
        rows_local.append(emit("J",field,pattern))
    for skeleton,patterns in greg["dateTimeFormats"]["intervalFormats"].items():
        if isinstance(patterns,str):rows_local.append(emit("I",skeleton,"fallback",patterns))
        else:
            for difference,pattern in patterns.items():
                value=text(pattern)
                if value:rows_local.append(emit("I",skeleton,difference,value))
    if f"package/main/{locale}/dateFields.json" in members:
        fields=load_locale(locale,"dateFields.json")["fields"]
        for key,value in fields.items():
            label=value.get("displayName")
            if isinstance(label,str):rows_local.append(emit("D",key,label))
    for key,rule in choose_dayperiod(locale).items():
        if not key.startswith("_"):
            rows_local.append(emit("B",key,rule.get("_from",""),rule.get("_before",""),rule.get("_at","")))
    if f"package/main/{locale}/timeZoneNames.json" in members:
        zones=load_locale(locale,"timeZoneNames.json")["timeZoneNames"]
        for key in ("hourFormat","gmtFormat","gmtZeroFormat","regionFormat","regionFormat-type-daylight","regionFormat-type-standard","fallbackFormat"):
            if key in zones:rows_local.append(emit("G",key,zones[key]))
        for zone,value in zones.get("zone",{}).items():
            tz_names(zone,value,"Z",rows_local)
        for zone,value in zones.get("metazone",{}).items():
            tz_names(zone,value,"M",rows_local)
    raw="".join(rows_local)
    if raw in unique_slices:
        start,end,uncompressed=unique_slices[raw]
    else:
        encoded=raw.encode("utf8")
        compressed=zlib.compress(encoded,9)
        start,end=offset,offset+len(compressed)
        uncompressed=len(encoded)
        unique_slices[raw]=(start,end,uncompressed)
        offset=end
        rows.append(compressed)
    index.append((locale,start,end,uncompressed))
a.directory.mkdir(parents=True,exist_ok=True)
helper = importlib.util.spec_from_file_location("intl_date_chunks", Path(__file__).with_name("intl-date-chunks.py"))
chunks = importlib.util.module_from_spec(helper)
helper.loader.exec_module(chunks)
chunks.write_chunks(a.directory, "date_data", rows)
(a.directory/"date_data_index.rs").write_text(
    "// Generated from Unicode CLDR 48. Do not edit.\n"
    "pub(super) const LOCALES: &[(&str, usize, usize, usize)] = &[\n"
    +"".join(f'    ("{locale}", {start:_}, {end:_}, {uncompressed:_}),\n' for locale,start,end,uncompressed in index)
    +"];\n",encoding="utf8")
# Global timezone->metazone intervals and region hour cycle preferences.
# JSON retains original date/time interval strings; conversion is handled
# by the runtime's existing epoch/zone provider.
out=[]
for region,info in sorted(time_data.items()):
    out.append(emit("H",region,info.get("_preferred",""),info.get("_allowed","")))
def flatten_meta(prefix,obj):
    if isinstance(obj,list):
        for item in obj:
            rule=item.get("usesMetazone")
            if rule:out.append(emit("T",prefix,rule.get("_mzone",""),rule.get("_from","-"),rule.get("_to","-")))
    else:
        for key,value in obj.items():
            flatten_meta(prefix+"/"+key if prefix else key,value)
flatten_meta("",meta["metazoneInfo"]["timezone"])
# Actual CLDR regional numbering defaults and decimal separators are needed
# for all date locales; the smaller unit formatter's locale set is not enough.
with tarfile.open(a.cldr/"cldr-numbers-full-48.0.0.tgz","r|gz") as numbers:
    for member in numbers:
        if not member.name.endswith("/numbers.json"):continue
        locale=member.name.split("/")[2]
        data=json.load(numbers.extractfile(member))["main"][locale]["numbers"]
        out.append(emit("N",locale,data["defaultNumberingSystem"]))
        for key,value in sorted(data.items()):
            if key.startswith("symbols-numberSystem-") and isinstance(value.get("decimal"),str):
                out.append(emit("D",locale,key.removeprefix("symbols-numberSystem-"),value["decimal"]))
(a.directory/"date_global_data.tsv").write_bytes("".join(out).encode("utf8"))
print(len(locales),"real Gregorian locale data slices",offset,"bytes",len(out),"global rows")
