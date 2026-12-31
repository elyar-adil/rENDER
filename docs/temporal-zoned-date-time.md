# Temporal zoned date-time implementation

`render-js` owns the JavaScript-facing Temporal object model, internal slots,
argument and options conversion, ISO-calendar arithmetic, bigint epoch values,
rounding, and serialization. The named timezone rule provider is Jiff 1.1.1
with the pinned `jiff-tzdb` 1.0.0 bundled IANA Time Zone Database (2026f), under
its Unlicense OR MIT license. See [Jiff's source and license](https://github.com/BurntSushi/jiff)
and the [IANA Time Zone Database](https://www.iana.org/time-zones). The
`tzdb-bundle-always` and `std` features are selected explicitly with default
features disabled, so named timezone lookup does not depend on the operating
system's installed tzdata or a network service. Fixed numeric offset identifiers
and all Temporal epoch arithmetic use native exact integer arithmetic.

Implemented scope includes ISO-calendar ZonedDateTime construction, conversion,
fields, canonical case and primary identifier comparison, numeric offset
identifiers, real named-zone transitions, ambiguous and nonexistent wall-clock
times, skipped local dates, ISO date versus absolute-time addition and
difference, sub-day, variable-day and relative calendar-endpoint rounding, and conversion to/from other
Temporal ISO classes. The existing embedding default timezone remains UTC;
explicit timezone arguments use the provider's rules. The provider's recurring
POSIX future rules are mapped by a Gregorian 400-year cycle when the Temporal
epoch extends beyond the provider's native date range, while all returned
epoch nanoseconds remain exact.

Non-ISO calendars and full ECMA-402 localized formatting are not yet covered
by this implementation and are not reported as complete support.
