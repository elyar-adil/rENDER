# Intl.PluralRules

The plural-rule implementation consumes Unicode CLDR 48.0.0 cardinal and
ordinal supplemental rules and plural range mappings. Locale matching is based
on these actual data sets (224 cardinal, 108 ordinal, 91 range locales), including
language/script/region fallback, not a list of advertised but unimplemented
languages. Compact exponent selection is generated from the official
cldr-numbers-full-48.0.0 package's locale-specific default-numbering-system
short/long decimal patterns, with actual CLDR root fallback.

The implementation uses the shared exact decimal NumberFormat digit-option
parser and rounding algorithm. Numeric strings and BigInt values use
ToIntlMathematicalValue as specified by current ECMA-402. Scientific,
engineering and compact decimal exponent and rounding are calculated without
binary64 coefficient reconstruction. The resulting full decimal magnitude
and exponent are the LDML rule operands. For selectRange, identical rounded
formatted endpoints return their plural category; otherwise the actual locale
range mapping is used (or the implementation-dependent fallback "other").
This behavior follows the current ECMA-402 specification even when older
browser implementations use ToNumber or apply a range mapping to equal
formatted endpoints.

The generated data is under the Unicode license in
`crates/render-js/src/runtime/builtins/intl/unit_data.LICENSE`.
Regenerate using `tools/generate-intl-plural-data.py` with the official release
inputs:

- https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json/cldr-core/supplemental
- https://registry.npmjs.org/cldr-numbers-full/-/cldr-numbers-full-48.0.0.tgz

Pinned input SHA256:

- plurals.json: 6c0a48e9bcfc25856f90202f703c2c7f89c105d6868f7712a943a6ed2dcbe8f4
- ordinals.json: 8a945afc483a4f677fb5641f08a2ccc62948ee05f316d21996be6561c2f83155
- pluralRanges.json: fb56214321fb18675196eda503779b8576fe785084bc0573e1def41dd0e39027
- cldr-numbers-full-48.0.0.tgz: d3d12515b0f6f7c4b5f82586b52b16164a0cffbf4d45a9f2bd894380a96b1cb3

Normative reference: https://tc39.es/ecma402/#pluralrules-objects.
