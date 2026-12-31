# Intl.DurationFormat and measurement units

The JS runtime implements the ECMA-402 DurationFormat unit options and methods
using the existing Temporal duration-record conversion/validation, exact
128-bit integer arithmetic for seconds/subseconds, real CLDR measurement
patterns and the ICU4X list formatter. Formatting a duration neither executes
Temporal prototype getters nor rounds the normalized seconds through binary64.
The fractional digit mode truncates according to ECMA-402, and only the first
displayed part shows a negative sign. FormatToParts includes unit annotations.

Data-backed unit and date/number digit defaults are independent from browser
web content. Unit/number symbols and cardinal plural rules use Unicode CLDR
JSON 48.0.0 and root number symbols from CLDR release-48, consistent with the
engine's Locale data. The unit data covers en, en-GB, es, de, zh, zh-Hant, sr, sr-Latn,
ja, ko, fr, ru, ar, hi, id, pt and it, with language/script fallback. Other
locales honestly fall back to the available default, rather than reporting
a locale whose unit patterns would not be used. All sanctioned simple units
and compound numerator/denominator combinations are supported with CLDR
explicit compound data or composition from CLDR per-unit patterns.

NumberFormat supports the new unit style in standard notation, exact decimal
strings and BigInts within its bounded decimal representation, truncation,
real ISO currency fraction data/symbols, and Number.prototype.toLocaleString
through NumberFormat. Compact measurement-unit notation is still rejected,
rather than silently dropping a unit. DateTimeFormat's numeric fields now
support positional digit mappings; its actual date/time field patterns remain
English. This is not a complete implementation of Intl.NumberFormat or
Intl.DateTimeFormat.

Intl.supportedValuesOf reports actual available capabilities: unit identifiers
from the sanctioned table with real data, current supported positional
digits, ICU marker-backed collation types, CLDR currency codes with names
and fraction data, and the currently implemented calendar/time-zone subset
(Gregorian calendar and UTC). The full ECMA-402 required calendar and IANA
time-zone sets are not yet implemented. No unsupported calendar or IANA
zone is advertised merely to raise conformance statistics.

## Reproduce the generated data

Obtain the upstream CLDR JSON release files from
https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json:
- cldr-units-full/main/{locale}/units.json (rename units-{locale}.json)
- cldr-numbers-full/main/{locale}/numbers.json (rename numbers-{locale}.json)
- cldr-numbers-full/main/en/currencies.json (rename currencies-en.json)
- cldr-core/supplemental/plurals.json
- cldr-core/supplemental/currencyData.json

- cldr-core/supplemental/numberingSystems.json

Obtain root.xml from https://github.com/unicode-org/cldr/tree/release-48/common/main.

Run:
```sh
python3 tools/generate-intl-unit-data.py /path/to/cldr-input crates/render-js/src/runtime/builtins/intl/unit_data.tsv
```

The Unicode license is retained alongside the generated data as
unit_data.LICENSE. Input data and official test262 are not modified.
