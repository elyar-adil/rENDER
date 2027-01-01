# Calendar-bearing Temporal dates

`Temporal.PlainDate` and `Temporal.PlainDateTime` keep an exact ISO backing date and a separate canonical
calendar identifier. ISO ordering and calendar-specific civil fields therefore
cannot be confused. Non-ISO dates use ICU4X's calendar conversion and
arithmetic algorithms and bundled calendar data, pinned to `icu_calendar`
2.1.1 (Unicode-3.0 license). The new unstable API feature is used only against
this exact pinned version; update and revalidate together with the data and
standalone lockfiles.

Supported identifiers: iso8601, buddhist, chinese, coptic, dangi, ethioaa,
ethiopic, gregory, hebrew, indian, islamic-civil, islamic-tbla,
islamic-umalqura, japanese, persian and roc. Legacy aliases islamicc and
ethiopic-amete-alem canonicalize to their corresponding supported calendars.
The observational Islamic and non-Temporal extended Japanese identifiers
remain rejected, rather than substituting a different calendar.

The provider handles civil field projection, actual leap months, eras, calendar
arithmetic and date differences. The engine owns all ECMAScript property
access, coercion order, option validation, receiver checks and string annotation
behavior. PlainDateTime now shares this civil provider, keeps exact wall time, and uses
calendar-relative anchors for date-time differences and rounding. ZonedDateTime,
YearMonth, MonthDay, Duration relative arithmetic and non-Gregorian locale
formatting are not yet migrated; these
paths refuse non-ISO input rather than silently interpreting a civil date in
the ISO calendar. This work does not claim complete support for all Temporal
constructors or Intl formatting.
