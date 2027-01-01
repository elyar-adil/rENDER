# Locale-aware DateTimeFormat and Temporal integration

Gregorian/ISO date-time patterns, field names, intervals, localized digits,
time-zone and metazone names come from Unicode CLDR JSON 48.0.0. The generator
is `tools/generate-intl-date-data.py`, consuming the original
`cldr-dates-full-48.0.0.tgz`, `cldr-core-48.0.0.tgz` and
`cldr-numbers-full-48.0.0.tgz` distributions. Source:
https://github.com/unicode-org/cldr-json/tree/48.0.0/cldr-json.

766 locale slices use bounded zlib decoding with an eight-locale cache.
Compressed records are partitioned at exact record boundaries into static
chunks of at most 192 KiB; lookup returns a single borrowed compressed slice
without joining the entire dataset. The joined bytes are identical to the
original generated dataset. Actual
CLDR locale records are reused by equivalent locales rather than duplicating
identical bytes. Unicode data licensing and attribution are retained in
`crates/render-js/src/runtime/builtins/intl/date_data.LICENSE`. The IANA time
zone provider is the existing bundled Jiff provider shared with Temporal, not
a hand-authored offset table.

TimeClip applies only to ordinary DateTimeFormat numbers. Temporal Instant
uses its real epoch nanoseconds and the selected zone. Temporal plain date,
date-time, time, year-month and month-day values use exact intrinsic ISO
coordinates and type-appropriate locale patterns, ignoring the selected zone.
Range conversion preserves argument-coercion order, rejects mixed kinds and
different calendars, and uses genuine interval patterns where available.

This does not claim complete ECMA-402: locale-specific non-Gregorian pattern
and names coverage is not yet generated, and some types still store only ISO
calendar slots. ZonedDateTime is rejected by this formatting API as required.
Unknown calendars and timezone options must not be silently represented as a
claimed implementation of the requested calendar. Existing implementation
limitations remain visible in actual stock Test262 and Chrome comparisons.
