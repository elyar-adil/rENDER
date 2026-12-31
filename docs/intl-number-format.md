# Intl.NumberFormat: exact decimal rounding and locale data

The implementation uses an exact decimal coefficient rather than multiplying a
binary floating-point magnitude by a power of ten. It supports the ECMA-402
rounding modes, increments, significant/fraction digit selection, rounding
priority, and trailing zero display. Percent, scientific, engineering, and
compact notation shift the decimal point before rounding. The currently
decimal string parser classifies overflow and underflow as specified by
`ToIntlMathematicalValue`; finite decimal and radix-string coefficients are
kept exact. Existing BigInt values retain their full exact digits. Input
coefficient size remains bounded by the engine's explicit numeric-resource
budget; no unbounded memory claim is made.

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

Number ranges use the locale's actual CLDR range separator and approximate
symbol, exact mathematical endpoints, and ordinary range parts with explicit
startRange/endRange/shared source attribution. Identical formatted endpoints
produce an approximate result; shared unit and currency-name grammar uses
actual CLDR pluralRanges rules, so grammatical number elision in a standalone
unit does not erase an endpoint of a range. The affix-collapse strategy is
conservative and implementation-defined in ECMA-402; ICU-specific part source
classification is not treated as normative. The added data is from
cldr-core/supplemental/pluralRanges.json in CLDR JSON 48.0.0.

The ECMA-402 normative optional legacy constructor chaining is implemented
for both NumberFormat and DateTimeFormat, using the active realm's intrinsic
constructors and a realm-specific non-registry fallback symbol. The frozen
own symbol property is defined through the normal observable object operation;
only the format getter and resolvedOptions unwrap legacy instances. Other
methods require their actual formatter slots. Bound format functions retain
identity and their formatter receiver across garbage collection.
See https://tc39.es/ecma402/#sec-chainnumberformat and
https://tc39.es/ecma402/#sec-unwrapnumberformat.

The implementation is not claimed to provide every ECMA-402 capability.
Remaining locale and pattern differences should be reported from actual
official and independent-browser tests, not hidden by test exclusions.
