//! Calendar identity and date arithmetic independent of JavaScript. Temporal
//! stores an ISO date for ordering/timezone conversion, while an explicit
//! calendar selects the civil field projection. ISO retains the engine's own
//! fast arithmetic. Non-ISO calculations use pinned ICU4X calendar algorithms
//! and bundled data (Unicode-3.0); unknown identifiers fail closed.

use super::iso::{self, IsoDate, IsoDateTime, IsoTime};
use super::rounding::{RoundingMode, Unit};
use icu_calendar::options::{
    DateAddOptions, DateDifferenceOptions, DateFromFieldsOptions, Overflow,
};
use icu_calendar::types::{DateDuration, DateDurationUnit, DateFields};
use icu_calendar::{AnyCalendar, AnyCalendarKind, Date};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CalendarId {
    #[default]
    Iso,
    Buddhist,
    Chinese,
    Coptic,
    Dangi,
    Ethioaa,
    Ethiopic,
    Gregorian,
    Hebrew,
    Indian,
    IslamicCivil,
    IslamicTabular,
    IslamicUmmAlQura,
    Japanese,
    Persian,
    Roc,
}

impl CalendarId {
    /// Calendar identifiers with an actual civil-date provider and locale
    /// formatting support, in the order required by `supportedValuesOf`.
    pub(crate) const SUPPORTED_NAMES: &[&str] = &[
        "buddhist",
        "chinese",
        "coptic",
        "dangi",
        "ethioaa",
        "ethiopic",
        "gregory",
        "hebrew",
        "indian",
        "islamic-civil",
        "islamic-tbla",
        "islamic-umalqura",
        "iso8601",
        "japanese",
        "persian",
        "roc",
    ];

    /// Canonical calendar identifier. The observational Islamic and private
    /// Japanese extended variants are not Temporal calendars; never substitute
    /// a different calendar when the requested one isn't supported.
    pub(crate) fn parse(id: &str) -> Option<Self> {
        Some(match id.to_ascii_lowercase().as_str() {
            "iso8601" => Self::Iso,
            "buddhist" => Self::Buddhist,
            "chinese" => Self::Chinese,
            "coptic" => Self::Coptic,
            "dangi" => Self::Dangi,
            "ethioaa" | "ethiopic-amete-alem" => Self::Ethioaa,
            "ethiopic" => Self::Ethiopic,
            "gregory" => Self::Gregorian,
            "hebrew" => Self::Hebrew,
            "indian" => Self::Indian,
            "islamic-civil" | "islamicc" => Self::IslamicCivil,
            "islamic-tbla" => Self::IslamicTabular,
            "islamic-umalqura" => Self::IslamicUmmAlQura,
            "japanese" => Self::Japanese,
            "persian" => Self::Persian,
            "roc" => Self::Roc,
            _ => return None,
        })
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Iso => "iso8601",
            Self::Buddhist => "buddhist",
            Self::Chinese => "chinese",
            Self::Coptic => "coptic",
            Self::Dangi => "dangi",
            Self::Ethioaa => "ethioaa",
            Self::Ethiopic => "ethiopic",
            Self::Gregorian => "gregory",
            Self::Hebrew => "hebrew",
            Self::Indian => "indian",
            Self::IslamicCivil => "islamic-civil",
            Self::IslamicTabular => "islamic-tbla",
            Self::IslamicUmmAlQura => "islamic-umalqura",
            Self::Japanese => "japanese",
            Self::Persian => "persian",
            Self::Roc => "roc",
        }
    }

    pub(crate) const fn has_era(self) -> bool {
        !matches!(self, Self::Iso | Self::Chinese | Self::Dangi)
    }

    const fn provider(self) -> AnyCalendar {
        AnyCalendar::new(match self {
            Self::Iso => AnyCalendarKind::Iso,
            Self::Buddhist => AnyCalendarKind::Buddhist,
            Self::Chinese => AnyCalendarKind::Chinese,
            Self::Coptic => AnyCalendarKind::Coptic,
            Self::Dangi => AnyCalendarKind::Dangi,
            Self::Ethioaa => AnyCalendarKind::EthiopianAmeteAlem,
            Self::Ethiopic => AnyCalendarKind::Ethiopian,
            Self::Gregorian => AnyCalendarKind::Gregorian,
            Self::Hebrew => AnyCalendarKind::Hebrew,
            Self::Indian => AnyCalendarKind::Indian,
            Self::IslamicCivil => AnyCalendarKind::HijriTabularTypeIIFriday,
            Self::IslamicTabular => AnyCalendarKind::HijriTabularTypeIIThursday,
            Self::IslamicUmmAlQura => AnyCalendarKind::HijriUmmAlQura,
            Self::Japanese => AnyCalendarKind::Japanese,
            Self::Persian => AnyCalendarKind::Persian,
            Self::Roc => AnyCalendarKind::Roc,
        })
    }

    /// Project an ISO date to calendar-specific fields. This is shared lower
    /// level date conversion suitable for formatting, not a formatting API.
    pub(crate) fn fields(self, iso: IsoDate) -> Option<CalendarFields> {
        if self == Self::Iso {
            return Some(CalendarFields {
                year: iso.year,
                era: None,
                era_year: None,
                month: iso.month,
                month_code: iso::month_code(iso.month),
                day: iso.day,
                day_of_year: iso::day_of_year(iso),
                days_in_month: iso::days_in_month(iso.year, iso.month),
                days_in_year: iso::days_in_year(iso.year),
                months_in_year: 12,
                in_leap_year: iso::is_leap_year(iso.year),
            });
        }
        let date = self.project(iso)?;
        let year = date.year();
        let month = date.month();
        let era = year.era();
        // The ECMAScript Japanese civil calendar starts contemporary era
        // labels with the adoption of the Gregorian calendar on 1873-01-01.
        // Earlier civil dates retain the proleptic CE/BCE era, even though
        // ICU's general-purpose Japanese calendar can report Meiji from 1868.
        let (era, era_year) = if self == Self::Japanese && iso.year < 1873 {
            if iso.year > 0 {
                (Some("ce".to_owned()), Some(iso.year))
            } else {
                (Some("bce".to_owned()), Some(1 - iso.year))
            }
        } else {
            (era.map(|e| e.era.as_str().to_owned()), era.map(|e| e.year))
        };
        Some(CalendarFields {
            year: date.extended_year(),
            era,
            era_year,
            month: month.ordinal,
            month_code: month.standard_code.0.as_str().to_owned(),
            day: date.day_of_month().0,
            day_of_year: date.day_of_year().0,
            days_in_month: date.days_in_month(),
            days_in_year: date.days_in_year(),
            months_in_year: date.months_in_year(),
            in_leap_year: date.is_in_leap_year(),
        })
    }

    fn project(self, iso: IsoDate) -> Option<Date<AnyCalendar>> {
        let iso = Date::try_new_iso(iso.year, iso.month, iso.day).ok()?;
        Some(Date::new_from_iso(iso, self.provider()))
    }
}

/// Calendar-bearing date slots: ISO storage is never replaced with civil
/// year/month/day. Same ISO fields can have different calendar identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CalendarDate {
    pub(crate) iso: IsoDate,
    pub(crate) calendar: CalendarId,
}

impl CalendarDate {
    pub(crate) const fn iso(iso: IsoDate) -> Self {
        Self {
            iso,
            calendar: CalendarId::Iso,
        }
    }

    pub(crate) fn fields(self) -> Option<CalendarFields> {
        self.calendar.fields(self.iso)
    }
}

/// `PlainDateTime` stores real ISO date/time coordinates plus a civil calendar.
/// This lets clock operations remain fixed-unit without discarding calendar
/// identity or treating civil fields as Gregorian coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CalendarDateTime {
    pub(crate) date: IsoDate,
    pub(crate) time: IsoTime,
    pub(crate) calendar: CalendarId,
}

impl CalendarDateTime {
    pub(crate) const fn from_iso(iso: IsoDateTime, calendar: CalendarId) -> Self {
        Self {
            date: iso.date,
            time: iso.time,
            calendar,
        }
    }

    pub(crate) const fn iso(self) -> IsoDateTime {
        IsoDateTime {
            date: self.date,
            time: self.time,
        }
    }

    pub(crate) const fn calendar_date(self) -> CalendarDate {
        CalendarDate {
            iso: self.date,
            calendar: self.calendar,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CalendarFields {
    pub(crate) year: i32,
    pub(crate) era: Option<String>,
    pub(crate) era_year: Option<i32>,
    pub(crate) month: u8,
    pub(crate) month_code: String,
    pub(crate) day: u8,
    pub(crate) day_of_year: u16,
    pub(crate) days_in_month: u8,
    pub(crate) days_in_year: u16,
    pub(crate) months_in_year: u8,
    pub(crate) in_leap_year: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CivilFields {
    pub(crate) year: Option<i32>,
    pub(crate) era: Option<String>,
    pub(crate) era_year: Option<i32>,
    pub(crate) month: Option<u8>,
    pub(crate) month_code: Option<String>,
    pub(crate) day: Option<u8>,
}

fn overflow(constrain: bool) -> Overflow {
    if constrain {
        Overflow::Constrain
    } else {
        Overflow::Reject
    }
}

fn provider_iso_raw(date: &Date<AnyCalendar>) -> IsoDate {
    let date = date.to_iso();
    IsoDate {
        year: date.extended_year(),
        month: date.month().ordinal,
        day: date.day_of_month().0,
    }
}

fn provider_iso(date: &Date<AnyCalendar>) -> Option<IsoDate> {
    let iso = provider_iso_raw(date);
    iso::date_within_limits(iso).then_some(iso)
}

/// Convert civil fields to an ISO date using the chosen real calendar. The
/// JS caller validates missing fields and the prescribed coercion order.
pub(crate) fn from_fields(
    calendar: CalendarId,
    fields: &CivilFields,
    constrain: bool,
) -> Option<CalendarDate> {
    from_fields_with_limits(calendar, fields, constrain, iso::date_within_limits)
}

/// `YearMonth` names an entire ISO boundary month, unlike `PlainDate`. Civil
/// calendar months may start later than the final ISO day or earlier than
/// the first ISO day while their ISO reference month remains representable.
pub(super) fn year_month_from_fields(
    calendar: CalendarId,
    fields: &CivilFields,
    constrain: bool,
) -> Option<CalendarDate> {
    from_fields_with_limits(calendar, fields, constrain, |date| {
        ((-271_821, 4)..=(275_760, 9)).contains(&(date.year, date.month))
    })
}

fn from_fields_with_limits(
    calendar: CalendarId,
    fields: &CivilFields,
    constrain: bool,
    valid: impl FnOnce(IsoDate) -> bool,
) -> Option<CalendarDate> {
    let mut input = DateFields::default();
    input.extended_year = fields.year;
    input.era = fields.era.as_deref().map(str::as_bytes);
    input.era_year = fields.era_year;
    if calendar == CalendarId::Japanese
        && let (Some(era), Some(year)) = (fields.era.as_deref(), fields.era_year)
    {
        // Era years are offsets from the first civil year, not restrictions
        // to an era's date interval. The normalized date can lie in an older
        // or newer era. Resolve the actual extended year, then validate the
        // month/day and optional redundant year through the same provider.
        let extended = match era {
            "ce" | "ad" => year,
            "bce" | "bc" => 1_i32.checked_sub(year)?,
            "meiji" => 1867_i32.checked_add(year)?,
            "taisho" => 1911_i32.checked_add(year)?,
            "showa" => 1925_i32.checked_add(year)?,
            "heisei" => 1988_i32.checked_add(year)?,
            "reiwa" => 2018_i32.checked_add(year)?,
            _ => return None,
        };
        if fields.year.is_some_and(|value| value != extended) {
            return None;
        }
        input.extended_year = Some(extended);
        input.era = None;
        input.era_year = None;
    }
    input.ordinal_month = fields.month;
    input.month_code = fields.month_code.as_deref().map(str::as_bytes);
    input.day = fields.day;
    let mut options = DateFromFieldsOptions::default();
    options.overflow = Some(overflow(constrain));
    let date = Date::try_from_fields(input, options, calendar.provider()).ok()?;
    let iso = provider_iso_raw(&date);
    valid(iso).then_some(CalendarDate { iso, calendar })
}

/// Canonical reference to the first day of the corresponding civil month.
pub(super) fn year_month_reference(date: CalendarDate) -> Option<CalendarDate> {
    if date.calendar == CalendarId::Iso {
        return Some(CalendarDate::iso(IsoDate { day: 1, ..date.iso }));
    }
    let day = date.fields()?.day;
    let iso = iso::date_from_epoch_days(iso::epoch_days(date.iso) - i64::from(day - 1));
    ((-271_821, 4)..=(275_760, 9))
        .contains(&(iso.year, iso.month))
        .then_some(CalendarDate { iso, ..date })
}

/// Resolve a civil month/day to the ECMAScript-defined reference year using
/// the same calendar provider. This handles lunar leap months and month lengths.
pub(super) fn month_day_from_code(
    calendar: CalendarId,
    code: &str,
    day: u8,
    constrain: bool,
) -> Option<CalendarDate> {
    let provider_reference = |code: &str, day: u8, constrain: bool| {
        let mut input = DateFields::default();
        input.month_code = Some(code.as_bytes());
        input.day = Some(day);
        let mut options = DateFromFieldsOptions::default();
        options.overflow = Some(overflow(constrain));
        options.missing_fields_strategy = Some(icu_calendar::options::MissingFieldsStrategy::Ecma);
        let date = Date::try_from_fields(input, options, calendar.provider()).ok()?;
        let iso = provider_iso(&date)?;
        // CalendarMonthDayToISOReferenceDate defines the latest matching ISO
        // date in 1900..1972, else the earliest in 1973..2035. Pre-1900
        // astronomical approximations are not reliable reference dates.
        (1900..=2035)
            .contains(&iso.year)
            .then_some(CalendarDate { iso, calendar })
    };
    if matches!(calendar, CalendarId::Chinese | CalendarId::Dangi) {
        let day = if constrain { day.min(30) } else { day };
        if day == 0 || day > 30 {
            return None;
        }
        if let Some(date) = provider_reference(code, day, false) {
            return Some(date);
        }
        // ECMA-402's Chinese/Dangi reference-year rule explicitly constrains
        // a leap month absent from the reliable reference interval to the
        // corresponding ordinary month, keeping the regulated day.
        if constrain && let Some(ordinary_code) = code.strip_suffix('L') {
            return provider_reference(ordinary_code, day, false);
        }
        return None;
    }
    let date = provider_reference(code, day, constrain)?;
    if !constrain {
        return Some(date);
    }
    // The provider can select a reference year for the original day before
    // clamping it. Canonicalize the actual regulated month/day, notably an
    // Islamic alternating 29-day month requested with day 30.
    let fields = date.fields()?;
    if fields.month_code == code && fields.day == day {
        Some(date)
    } else {
        provider_reference(&fields.month_code, fields.day, false)
    }
}

/// Preserve the civil month code and regulate rare leap months using the
/// caller's overflow option before choosing their ISO reference date.
pub(super) fn month_day_reference(date: CalendarDate, constrain: bool) -> Option<CalendarDate> {
    let fields = date.fields()?;
    month_day_from_code(date.calendar, &fields.month_code, fields.day, constrain)
}

/// Signed year/month/week/day counts, all in the same direction.
pub(crate) type DateParts = [i64; 4];

/// Add actual calendar units, carrying the chosen calendar and checking the
/// Temporal representable range. ICU's arithmetic preserves leap month codes.
pub(crate) fn add(date: CalendarDate, parts: DateParts, constrain: bool) -> Option<CalendarDate> {
    let [years, months, weeks, days] = parts;
    if date.calendar == CalendarId::Iso {
        return Some(CalendarDate::iso(iso::add_iso_date(
            date.iso, years, months, weeks, days, constrain,
        )?));
    }
    let negative = parts.iter().any(|n| *n < 0);
    if negative && parts.iter().any(|n| *n > 0) {
        return None;
    }
    // Calendar arithmetic must not pass absurd multi-billion-year arguments
    // to the lower-level date implementation.
    if years.unsigned_abs() > 1_000_000
        || months.unsigned_abs() > 12_000_000
        || weeks.unsigned_abs() > 30_000_000
        || days.unsigned_abs() > 210_000_000
    {
        return None;
    }
    let delta_days = weeks.checked_mul(7)?.checked_add(days)?;
    let shifted = if years == 0 && months == 0 {
        // Fixed days are independent of the civil month/era; don't run ICU
        // day regulation when no calendar unit changes.
        iso::epoch_days(date.iso).checked_add(delta_days)?
    } else {
        let original_day = date.calendar.project(date.iso)?.day_of_month().0;
        let month_start = iso::date_from_epoch_days(
            iso::epoch_days(date.iso).checked_sub(i64::from(original_day) - 1)?,
        );
        let anchor = date.calendar.project(month_start)?;
        let duration = DateDuration {
            is_negative: negative,
            years: u32::try_from(years.unsigned_abs()).ok()?,
            months: u32::try_from(months.unsigned_abs()).ok()?,
            weeks: 0,
            days: 0,
        };
        let mut options = DateAddOptions::default();
        options.overflow = Some(overflow(constrain));
        let month = anchor.try_added_with_options(duration, options).ok()?;
        // Regulate the original day in the *final* target month. ICU4X 2.1
        // rejects even an exactly-last day in overflow=reject, so use a
        // valid day-one anchor and check the final inclusive day bound here.
        let maximum_day = month.days_in_month();
        if original_day > maximum_day && !constrain {
            return None;
        }
        iso::epoch_days(provider_iso_raw(&month))
            .checked_add(i64::from(original_day.min(maximum_day)) - 1)?
            .checked_add(delta_days)?
    };
    let iso = iso::date_from_epoch_days(shifted);
    iso::date_within_limits(iso).then_some(CalendarDate { iso, ..date })
}

/// The duration between two civil dates in the same calendar.
pub(crate) fn difference(one: CalendarDate, two: CalendarDate, largest: Unit) -> Option<DateParts> {
    if one.calendar != two.calendar {
        return None;
    }
    if one.calendar == CalendarId::Iso {
        let (y, m, w, d) = iso::difference_iso_date(one.iso, two.iso, largest);
        return Some([y, m, w, d]);
    }
    let mut options = DateDifferenceOptions::default();
    options.largest_unit = Some(match largest {
        Unit::Year => DateDurationUnit::Years,
        Unit::Month => DateDurationUnit::Months,
        Unit::Week => DateDurationUnit::Weeks,
        Unit::Day => DateDurationUnit::Days,
        _ => return None,
    });
    let start = one.calendar.project(one.iso)?;
    let end = two.calendar.project(two.iso)?;
    let result = start.try_until_with_options(&end, options).ok()?;
    let sign = if result.is_negative { -1 } else { 1 };
    // In lunar calendars a leap month absent in a target year can
    // constrain to a different regular month during addition. Calendar
    // difference must not count that constrained anniversary as a whole
    // year when the end's original month code/day precedes it (or follows
    // it when going backward). Compare the civil fields before constraining.
    if largest == Unit::Year
        && matches!(
            one.calendar,
            CalendarId::Chinese | CalendarId::Dangi | CalendarId::Hebrew
        )
    {
        let first = one.fields()?;
        let last = two.fields()?;
        let mut years = i64::from(last.year) - i64::from(first.year);
        let order = (&last.month_code, last.day).cmp(&(&first.month_code, first.day));
        if years > 0 && order.is_lt() {
            years -= 1;
        } else if years < 0 && order.is_gt() {
            years += 1;
        }
        if years.unsigned_abs() < u64::from(result.years) {
            // Determine the remaining month count on day-one anchors so a
            // clamped February/leap-month day does not leak into subsequent
            // months. Apply all parts to the original civil date once.
            let to_month_start = |date: CalendarDate, day: u8| CalendarDate {
                iso: iso::date_from_epoch_days(iso::epoch_days(date.iso) - i64::from(day - 1)),
                ..date
            };
            let first_month = to_month_start(one, first.day);
            let last_month = to_month_start(two, last.day);
            let after_years = add(first_month, [years, 0, 0, 0], true)?;
            let [_, mut months, _, _] = difference(after_years, last_month, Unit::Month)?;
            if months != 0
                && (i64::from(last.day) - i64::from(first.day)).signum() == -months.signum()
            {
                months -= months.signum();
            }
            let anchor = add(one, [years, months, 0, 0], true)?;
            let days = iso::epoch_days(two.iso) - iso::epoch_days(anchor.iso);
            return Some([years, months, 0, days]);
        }
    }
    Some([
        sign * i64::from(result.years),
        sign * i64::from(result.months),
        sign * i64::from(result.weeks),
        sign * i64::try_from(result.days).ok()?,
    ])
}

/// Calendar annotation in a Temporal string; automatic display includes every
/// non-ISO identity, while 'never' omits it without changing stored data.
pub(super) fn annotation(id: CalendarId, display: super::options::CalendarDisplay) -> String {
    use super::options::CalendarDisplay;
    match display {
        CalendarDisplay::Never => String::new(),
        CalendarDisplay::Auto if id == CalendarId::Iso => String::new(),
        CalendarDisplay::Auto | CalendarDisplay::Always => format!("[u-ca={}]", id.name()),
        CalendarDisplay::Critical => format!("[!u-ca={}]", id.name()),
    }
}

/// Round a calendar-relative date difference using actual neighboring dates
/// and their real elapsed-day spans, never a fixed 30-day/365-day estimate.
pub(super) fn round_difference(
    one: CalendarDate,
    two: CalendarDate,
    largest: Unit,
    smallest: Unit,
    increment: i128,
    mode: RoundingMode,
) -> Option<DateParts> {
    let parts = difference(one, two, largest)?;
    let index = match smallest {
        Unit::Year => 0,
        Unit::Month => 1,
        Unit::Week => 2,
        Unit::Day => 3,
        _ => return None,
    };
    let inc = i64::try_from(increment).ok()?;
    if inc <= 0 {
        return None;
    }
    let sign = (iso::epoch_days(two.iso) - iso::epoch_days(one.iso)).signum();
    if sign == 0 {
        return Some([0; 4]);
    }
    let mut lower = parts;
    lower[index] = lower[index].checked_div(inc)?.checked_mul(inc)?;
    lower[index + 1..].fill(0);
    let lower_date = add(one, lower, true)?;
    let lower_days = iso::epoch_days(lower_date.iso);
    let end_days = iso::epoch_days(two.iso);
    if lower_days == end_days {
        return Some(lower);
    }
    let mut upper = lower;
    upper[index] = upper[index].checked_add(sign.checked_mul(inc)?)?;
    let upper_date = add(one, upper, true)?;
    let upper_days = iso::epoch_days(upper_date.iso);
    let a = (end_days - lower_days).checked_mul(sign)?;
    let b = (upper_days - end_days).checked_mul(sign)?;
    if a < 0 || b < 0 {
        return None;
    }
    let pick_upper = match mode {
        RoundingMode::Ceil => sign > 0,
        RoundingMode::Floor => sign < 0,
        RoundingMode::Expand => true,
        RoundingMode::Trunc => false,
        _ if a < b => false,
        _ if a > b => true,
        RoundingMode::HalfCeil => sign > 0,
        RoundingMode::HalfFloor => sign < 0,
        RoundingMode::HalfExpand => true,
        RoundingMode::HalfTrunc => false,
        RoundingMode::HalfEven => (lower[index] / inc).rem_euclid(2) != 0,
    };
    difference(
        one,
        if pick_upper { upper_date } else { lower_date },
        largest,
    )
}
