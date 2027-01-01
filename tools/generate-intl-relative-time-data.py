#!/usr/bin/env python3
"""Generate compact relative-time patterns and numeric locale metadata.

Inputs: exact official Unicode CLDR JSON 48.0.0 dates and numbers packages.
Only dateFields and decimal number symbols/grouping are extracted; the existing
CLDR root positional symbols/digit table is reused for numeric-system fallback.
Source: https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json
The generated data is under Unicode-3.0; see relative_time_data.LICENSE.
"""
import argparse
import hashlib
import json
from pathlib import Path
import struct
import tarfile

UNITS = 'second minute hour day week month quarter year'.split()
STYLES = ('', '-short', '-narrow')
CATEGORIES = 'zero one two few many other'.split()
HASHES = {
    'cldr-dates-full-48.0.0.tgz': '72fece9f1c86dc2a5e5ae71fdece65f0dc9907ce4371453b3033cb6ed0c2438b',
    'cldr-numbers-full-48.0.0.tgz': 'd3d12515b0f6f7c4b5f82586b52b16164a0cffbf4d45a9f2bd894380a96b1cb3',
}


def records(archive, filename, section):
    assert hashlib.sha256(archive.read_bytes()).hexdigest() == HASHES[archive.name]
    with tarfile.open(archive) as tar:
        license_text = tar.extractfile('package/LICENSE').read()
        values = {}
        for member in tar:
            if not member.name.endswith('/' + filename):
                continue
            locale = member.name.split('/')[-2]
            obj = json.load(tar.extractfile(member))
            values[locale] = obj['main'][locale][section]
        return values, license_text


def intern(values, indexes, value):
    if value not in indexes:
        indexes[value] = len(values)
        values.append(value)
    return indexes[value]


def rust_string(s):
    return json.dumps(s, ensure_ascii=False)


def grouping(pattern):
    groups = pattern.split('.')[0].split(',')
    assert all(set(g) <= {'#', '0'} for g in groups)
    primary = len(groups[-1]) if len(groups) > 1 else 3
    secondary = len(groups[-2]) if len(groups) > 2 else primary
    assert primary and secondary
    return primary, secondary


def generate(args):
    output = args.output
    dates, license_text = records(args.cldr / 'cldr-dates-full-48.0.0.tgz', 'dateFields.json', 'dates')
    numbers, number_license = records(args.cldr / 'cldr-numbers-full-48.0.0.tgz', 'numbers.json', 'numbers')
    assert license_text == number_license and set(dates) == set(numbers)
    unit_data = (output / 'unit_data.tsv').read_text(encoding='utf-8').splitlines()
    digits = {row.split('\t')[1] for row in unit_data if row.startswith('D\t')}
    root_symbols = []
    for row in unit_data:
        if row.startswith('S\troot\t'):
            _, _, system, decimal, group, _, _, _, primary, secondary = row.split('\t')
            root_symbols.append((system, decimal, group, int(primary), int(secondary)))
    assert 'latn' in digits
    strings, string_map = [''], {'': 0}
    patterns, pattern_map = [], {}
    profiles, profile_map = [], {}
    locales = []
    for locale in sorted(dates):
        fields = dates[locale]['fields']
        pattern_record = []
        for unit in UNITS:
            for style in STYLES:
                data = fields[unit + style]
                slots = [data.get(f'relative-type-{i}', '') for i in range(-2, 3)]
                for direction in ('past', 'future'):
                    plurals = data[f'relativeTime-type-{direction}']
                    other = plurals['relativeTimePattern-count-other']
                    slots.extend(plurals.get(f'relativeTimePattern-count-{cat}', other)
                                 for cat in CATEGORIES)
                assert len(slots) == 17 and all(s.count('{0}') <= 1 for s in slots)
                pattern_record.extend(intern(strings, string_map, s) for s in slots)
        pattern_id = intern(patterns, pattern_map, tuple(pattern_record))
        data = numbers[locale]
        default = data['defaultNumberingSystem']
        minimum = int(data['minimumGroupingDigits'])
        assert default in digits
        symbols = []
        for key, value in sorted(data.items()):
            if not key.startswith('symbols-numberSystem-'):
                continue
            system = key.removeprefix('symbols-numberSystem-')
            if system not in digits:
                continue
            number_pattern = data.get(f'decimalFormats-numberSystem-{system}', {}).get(
                'standard', data[f'decimalFormats-numberSystem-{default}']['standard'])
            primary, secondary = grouping(number_pattern)
            symbols.append((system, value['decimal'], value['group'], primary, secondary))
        assert default in {row[0] for row in symbols} and 'latn' in {row[0] for row in symbols}
        profile_id = intern(profiles, profile_map, (default, minimum, tuple(symbols)))
        locales.append((locale, pattern_id, profile_id))
    assert len(strings) < 2**16 and len(patterns) < 2**16 and len(profiles) < 2**16
    pool = bytearray()
    offsets = bytearray()
    for text in strings:
        offsets += struct.pack('<I', len(pool))
        pool += text.encode('utf-8')
    offsets += struct.pack('<I', len(pool))
    pattern_bytes = b''.join(struct.pack('<' + 'H' * len(row), *row) for row in patterns)
    # Individual binary files remain small enough to upload as exact blobs.
    for name, blob in [('strings', pool), ('offsets', offsets), ('patterns', pattern_bytes)]:
        assert len(blob) <= 240 * 1024
        (output / f'relative_time_{name}.bin').write_bytes(blob)
    out = ['// Generated from Unicode CLDR 48.0.0; see relative_time_data.LICENSE.',
           '// Source: tools/generate-intl-relative-time-data.py. Do not edit.',
           'use super::{NumericProfile, NumberSymbols};',
           'pub(super) const LOCALES: &[(&str, usize, usize)] = &[']
    for locale, pattern, profile in locales:
        out.append(f'    ({rust_string(locale)}, {pattern}, {profile}),')
    out.append('];')
    out.append('#[rustfmt::skip]')
    out.append('pub(super) const NUMBERS: &[NumericProfile] = &[')
    for default, minimum, symbols in profiles:
        out.extend(['    NumericProfile {', f'        default: {rust_string(default)},',
                    f'        minimum_grouping: {minimum},', '        symbols: &['])
        for system, decimal, group, primary, secondary in symbols:
            out.append(f'            ({rust_string(system)}, NumberSymbols {{ decimal: {rust_string(decimal)}, group: {rust_string(group)}, primary: {primary}, secondary: {secondary} }}),')
        out.extend(['        ],', '    },'])
    out.append('];')
    out.append('#[rustfmt::skip]')
    out.append('pub(super) const ROOT_SYMBOLS: &[(&str, NumberSymbols)] = &[')
    for system, decimal, group, primary, secondary in sorted(root_symbols):
        out.append(f'    ({rust_string(system)}, NumberSymbols {{ decimal: {rust_string(decimal)}, group: {rust_string(group)}, primary: {primary}, secondary: {secondary} }}),')
    out.append('];')
    (output / 'relative_time_data.rs').write_text('\n'.join(out) + '\n', encoding='utf-8')
    (output / 'relative_time_data.LICENSE').write_bytes(license_text)
    print(f'{len(locales)} locales, {len(patterns)} unique pattern records, {len(profiles)} number profiles, {len(strings)} strings; {len(pool)}+{len(offsets)}+{len(pattern_bytes)} binary bytes')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cldr', type=Path)
    parser.add_argument('output', type=Path)
    generate(parser.parse_args())
