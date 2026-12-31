# Intl.NumberFormat: exact decimal rounding and locale data

The implementation uses an exact decimal coefficient rather than multiplying a
binary floating-point magnitude by a power of ten. It supports the ECMA-402
rounding modes, increments, significant/fraction digit selection, rounding
priority, and trailing zero display. Percent, scientific, engineering, and
compact notation shift the decimal point before rounding. The currently
implemented decimal string parser has bounded coefficient/exponent sizes;
there is no claim of unbounded string input.

Locale decimal, unit, and number-pattern data come from Unicode CLDR JSON
48.0.0 and CLDR release-48 root.xml. Twenty locales with real data are included:
en, en-GB, en-IN, es, de, zh, zh-Hant, sr, sr-Latn, ja, ko, fr, ru, ar, hi, id,
pt, pt-PT, th, it. Locale families can resolve to inherited data or genuine
maximized aliases (for example de-DE and zh-TW); unknown languages do not
become available simply because English is the default. Actual currency
patterns, localized currency symbols and names, and compact-number patterns
are generated from the corresponding source locale. Number affix data is
parsed lazily for the locale actually used.

Regenerate the tables from unmodified source documents using
`tools/generate-intl-unit-data.py` and `tools/generate-intl-number-data.py`;
both generators document their source layout. Data is covered by the Unicode
license in `crates/render-js/src/runtime/builtins/intl/unit_data.LICENSE`.
Source: https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json and
https://github.com/unicode-org/cldr/tree/release-48/common/main/root.xml.

Normative rounding reference: https://tc39.es/ecma402/#sec-setnumberformatdigitoptions
and https://tc39.es/ecma402/#sec-formatnumerictostring.

The implementation is not claimed to provide every ECMA-402 capability:
formatRange/formatRangeToParts and legacy optional constructor chaining are not
part of this change. Remaining locale and pattern differences should be
reported from actual official and independent-browser tests, not hidden by
test exclusions.
