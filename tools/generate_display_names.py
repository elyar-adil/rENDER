#!/usr/bin/env python3
"""Generate a compact actual CLDR 48 DisplayNames table (Unicode-3.0).
Usage: python tools/generate_display_names.py CLDR/common OUTPUT
Source commit: https://github.com/unicode-org/cldr/tree/acd6d88ae493633240e19a87a721076a8a75c310
License: crates/render-js/src/runtime/builtins/intl/locale_aliases.LICENSE
The locale set is deliberately limited; formatter resolves only to shipped data.
"""
import pathlib
import sys
import xml.etree.ElementTree as ET

common, output = map(pathlib.Path, sys.argv[1:])
locales = ['en', 'en_GB', 'zh', 'zh_Hant', 'fr', 'de', 'es', 'ja', 'ko', 'ar', 'ru']
aliases = {}
for node in ET.parse(common/'bcp47/calendar.xml').findall(".//key[@name='ca']/type"):
    name = node.get('name')
    for alias in [name,*node.get('alias','').split()]:
        aliases[alias] = node.get('preferred', name)
# CLDR has distinct component parents; only use general locale data parents.
parents = {}
for group in ET.parse(common/'supplemental/supplementalData.xml').findall('./parentLocales'):
    if group.get('component') is None:
        for parent in group.findall('parentLocale'):
            for loc in parent.get('locales','').split():
                parents[loc] = parent.get('parent')

def add(data, kind, code, style, node):
    text = node.text
    if not text or text == '↑↑↑' or node.get('scope'):
        return
    key = f'{kind}:{code}:{style}'
    if text == '∅∅∅':
        data[key] = None
        return
    if '\t' in text or '\n' in text:
        raise ValueError((kind, code, text))
    data[key] = text

def load(loc):
    path = common/'main'/f'{loc}.xml'
    if not path.exists():
        return {}
    root = ET.parse(path)
    data = {}
    for kind, section, item in [('l','languages','language'),('s','scripts','script'),('r','territories','territory'),('v','variants','variant')]:
        for node in root.findall(f'./localeDisplayNames/{section}/{item}'):
            alt = node.get('alt','long')
            if alt not in ('long','short','narrow'):
                continue
            code = node.get('type').replace('_','-')
            if kind == 'v':
                code = code.lower()
            add(data,kind,code,alt,node)
    for node in root.findall("./localeDisplayNames/types/type[@key='calendar']"):
        code=aliases.get(node.get('type'),node.get('type'))
        add(data,'c',code,node.get('alt','long'),node)
    for node in root.findall('./numbers/currencies/currency'):
        for name in node.findall('displayName'):
            if not name.get('count') and not name.get('alt'):
                add(data,'u',node.get('type'),'long',name)
    field_map={'era':'era','year':'year','quarter':'quarter','month':'month','week':'weekOfYear','weekday':'weekday','day':'day','dayperiod':'dayPeriod','hour':'hour','minute':'minute','second':'second','zone':'timeZoneName'}
    for node in root.findall('./dates/fields/field'):
        code,_,style=node.get('type').partition('-')
        label=node.find('displayName')
        if code in field_map and label is not None:
            add(data,'d',field_map[code],style or 'long',label)
    for kind in ('localePattern','localeSeparator'):
        node=root.find(f'./localeDisplayNames/localeDisplayPattern/{kind}')
        if node is not None:
            add(data,'p',kind,'long',node)
    return data

def resolve(loc):
    if loc == 'root':
        return {key:value for key,value in load(loc).items() if value is not None}
    parent = parents.get(loc, loc.rsplit('_',1)[0] if '_' in loc else 'root')
    data=resolve(parent)
    for key, value in load(loc).items():
        if value is None:
            data.pop(key, None)
        else:
            data[key] = value
    return data

# Use one compact UTF-8 TSV for each locale, indexed lazily with offsets in Rust.
# A row is key TAB value LF; sorted full keys permit binary search.
with output.open('w',encoding='utf-8') as f:
    f.write('# CLDR 48 (acd6d88ae493633240e19a87a721076a8a75c310); Unicode-3.0, see locale_aliases.LICENSE.\n')
    for loc in locales:
        f.write(f'@{loc.replace("_","-")}\n')
        for key,value in sorted(resolve(loc).items()):
            f.write(f'{key}\t{value}\n')
