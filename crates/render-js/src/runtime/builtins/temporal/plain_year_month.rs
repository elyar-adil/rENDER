//! Calendar-bearing Temporal.PlainYearMonth, storing an ISO reference date.
use super::calendar::{self, CalendarDate, CalendarId, DateParts};
use super::format::{date_text, year_text};
use super::iso::{IsoDate, date_within_limits, epoch_days, regulate_date};
use super::options::{CalendarDisplay, DifferenceSettings, UnitGroup};
use super::plain_date::{CalendarBag, DateBag, order_dates};
use super::rounding::{RoundingMode, Unit};
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::runtime::JsRuntime;
use crate::value::ObjectHost;
use crate::{JsError, JsValue, ObjectId};
use render_dom::Dom;

impl JsRuntime {
    fn year_month_of(&self, receiver: ObjectId) -> Result<CalendarDate, JsError> {
        match self.temporal_host(receiver) {
            Some(TemporalValue::PlainYearMonth(date)) => Ok(date),
            _ => Err(JsError::type_error(
                "receiver is not a Temporal.PlainYearMonth",
            )),
        }
    }

    pub(super) fn year_month_value(&mut self, date: CalendarDate) -> Result<JsValue, JsError> {
        if !year_month_within_limits(date.iso) {
            return Err(
                self.range_error("Temporal.PlainYearMonth is outside the representable range")
            );
        }
        self.temporal_instance(
            TemporalKind::PlainYearMonth,
            TemporalValue::PlainYearMonth(date),
        )
    }

    fn to_temporal_year_month(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        options: &JsValue,
    ) -> Result<CalendarDate, JsError> {
        match item {
            JsValue::Object(object) => {
                let calendar = match self.temporal_host(*object) {
                    Some(TemporalValue::PlainYearMonth(date)) => {
                        self.overflow_option(dom, Self::options_object(options)?)?;
                        return Ok(date);
                    }
                    Some(TemporalValue::PlainDate(date) | TemporalValue::PlainMonthDay(date)) => {
                        date.calendar
                    }
                    Some(TemporalValue::PlainDateTime(dt)) => dt.calendar,
                    Some(TemporalValue::ZonedDateTime(zoned)) => zoned.calendar,
                    _ => {
                        let calendar = self.get_member(dom, *object, "calendar")?;
                        self.temporal_calendar_identifier(&calendar)?
                    }
                };
                // Prepare the observable item fields before obtaining options.
                // Only an actual YearMonth slot can bypass this conversion.
                let bag = self.read_year_month_bag(dom, *object, calendar)?;
                let constrain = self.overflow_option(dom, Self::options_object(options)?)?;
                self.year_month_from_bag(calendar, bag, constrain)
            }
            JsValue::String(text) => {
                let text = text.to_lossy();
                let parsed = super::parse::parse_year_month(&text)
                    .ok_or_else(|| self.range_error("invalid ISO year-month string"))?;
                if parsed.utc {
                    return Err(
                        self.range_error("a year-month string may not have a UTC designator")
                    );
                }
                let calendar = match parsed.calendar.as_deref() {
                    None => CalendarId::Iso,
                    Some(id) => CalendarId::parse(id)
                        .ok_or_else(|| self.range_error("unsupported calendar"))?,
                };
                if calendar != CalendarId::Iso && super::parse::parse_date_time(&text).is_none() {
                    return Err(self.range_error("a non-ISO year-month needs a reference date"));
                }
                let iso = regulate_date(
                    parsed.date.year,
                    i64::from(parsed.date.month),
                    i64::from(parsed.date.day),
                    false,
                )
                .ok_or_else(|| self.range_error("invalid ISO reference date"))?;
                self.overflow_option(dom, Self::options_object(options)?)?;
                if !year_month_within_limits(iso) {
                    return Err(self.range_error("year-month string is out of range"));
                }
                calendar::year_month_reference(CalendarDate { iso, calendar })
                    .ok_or_else(|| self.range_error("year-month outside range"))
            }
            _ => Err(JsError::type_error(
                "expected a Temporal.PlainYearMonth, object or ISO string",
            )),
        }
    }

    fn year_month_from_bag(
        &mut self,
        calendar: CalendarId,
        mut bag: CalendarBag,
        constrain: bool,
    ) -> Result<CalendarDate, JsError> {
        if calendar != CalendarId::Iso {
            bag.date.day = Some(1.0);
            return self.calendar_date_from_bag_with_month_limits(calendar, &bag, constrain);
        }
        let year = bag
            .date
            .year
            .ok_or_else(|| JsError::type_error("a year-month needs a year"))?;
        let month = match (bag.date.month, bag.date.month_code.as_deref()) {
            (Some(month), Some(code)) if month == self.month_from_code(code)? => month,
            (Some(_), Some(_)) => return Err(self.range_error("month and monthCode disagree")),
            (Some(month), None) => month,
            (None, Some(code)) => self.month_from_code(code)?,
            (None, None) => {
                return Err(JsError::type_error(
                    "a year-month needs a month or monthCode",
                ));
            }
        };
        if !(-1e6..=1e6).contains(&year) || !(1.0..=1e9).contains(&month) {
            return Err(self.range_error("year-month fields are out of range"));
        }
        // A YearMonth can name the first ISO month even when its first day is
        // outside PlainDate's narrower range. Validate the month itself.
        regulate_date(year as i32, month as i64, 1, constrain)
            .filter(|date| year_month_within_limits(*date))
            .map(CalendarDate::iso)
            .ok_or_else(|| self.range_error("year-month outside range"))
    }

    fn read_year_month_bag(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        calendar: CalendarId,
    ) -> Result<CalendarBag, JsError> {
        let (era, era_year) = self.read_year_era(dom, object, calendar)?;
        let month = self.read_integer_field(dom, object, "month")?;
        let code = self.get_member(dom, object, "monthCode")?;
        let month_code = if matches!(code, JsValue::Undefined) {
            None
        } else {
            let code = self.temporal_field_string(dom, &code)?;
            self.check_month_code_syntax(&code)?;
            Some(code)
        };
        let year = self.read_integer_field(dom, object, "year")?;
        Ok(CalendarBag {
            date: DateBag {
                month,
                month_code,
                year,
                day: None,
            },
            era,
            era_year,
        })
    }

    pub(super) fn read_year_era(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        calendar: CalendarId,
    ) -> Result<(Option<String>, Option<f64>), JsError> {
        if !calendar.has_era() {
            return Ok((None, None));
        }
        let era = self.get_member(dom, object, "era")?;
        let era = if matches!(era, JsValue::Undefined) {
            None
        } else {
            Some(self.temporal_field_string(dom, &era)?)
        };
        Ok((era, self.read_integer_field(dom, object, "eraYear")?))
    }

    pub(super) fn plain_year_month_construct(
        &mut self,
        dom: &mut Dom,
        new_target: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let year = self.to_integer_with_truncation(dom, &argument(arguments, 0))?;
        let month = self.to_integer_with_truncation(dom, &argument(arguments, 1))?;
        let calendar = self.constructor_calendar_identifier(&argument(arguments, 2))?;
        let reference = match argument(arguments, 3) {
            JsValue::Undefined => 1.0,
            value => self.to_integer_with_truncation(dom, &value)?,
        };
        if ![year, month, reference]
            .iter()
            .all(|v| (-1e6..=1e6).contains(v))
        {
            return Err(self.range_error("year-month fields are out of range"));
        }
        let iso = regulate_date(year as i32, month as i64, reference as i64, false)
            .filter(|date| year_month_within_limits(*date))
            .ok_or_else(|| self.range_error("year-month fields are out of range"))?;
        let prototype =
            self.temporal_prototype_for(dom, TemporalKind::PlainYearMonth, new_target)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.allocate_host(
            Some(prototype),
            ObjectHost::Temporal(Box::new(TemporalValue::PlainYearMonth(CalendarDate {
                iso,
                calendar,
            }))),
        )))
    }

    fn year_month_add(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        sign: i64,
    ) -> Result<JsValue, JsError> {
        let date = self.year_month_of(receiver)?;
        let duration = self.to_temporal_duration(dom, &argument(arguments, 0))?;
        let options = Self::options_object(&argument(arguments, 1))?;
        let constrain = self.overflow_option(dom, options)?;
        let exact = duration.exact();
        // AddDurationToYearMonth reads overflow before rejecting a duration
        // containing units below month, and always starts on civil day one.
        // A negative amount must not choose the last day: the length of the
        // target month is irrelevant, and the final representable month can
        // extend beyond the PlainDate range.
        if exact[2..].iter().any(|&part| part != 0) {
            return Err(self.range_error("year-month arithmetic accepts only years and months"));
        }
        let parts = [sign * exact[0] as i64, sign * exact[1] as i64, 0, 0];
        let date = year_month_plain_date(date)
            .ok_or_else(|| self.range_error("year-month outside range"))?;
        let result = calendar::add(date, parts, constrain)
            .and_then(calendar::year_month_reference)
            .ok_or_else(|| self.range_error("year-month arithmetic is out of range"))?;
        self.year_month_value(result)
    }

    fn year_month_difference(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        since: bool,
    ) -> Result<JsValue, JsError> {
        let this = self.year_month_of(receiver)?;
        let other =
            self.to_temporal_year_month(dom, &argument(arguments, 0), &JsValue::Undefined)?;
        if this.calendar != other.calendar {
            return Err(self.range_error("calendars differ"));
        }
        let options = Self::options_object(&argument(arguments, 1))?;
        let settings = self.difference_settings(
            dom,
            options,
            since,
            UnitGroup::YearAndMonth,
            Unit::Month,
            Unit::Year,
        )?;
        // Equal stored references have zero difference, including a partially
        // representable boundary month. Distinct references are converted to
        // actual PlainDates with civil day one before any difference.
        let parts = if this.iso == other.iso {
            [0; 4]
        } else {
            let from = year_month_plain_date(this)
                .ok_or_else(|| self.range_error("year-month outside range"))?;
            let to = year_month_plain_date(other)
                .ok_or_else(|| self.range_error("year-month outside range"))?;
            rounded_year_month_difference(from, to, &settings)
                .ok_or_else(|| self.range_error("year-month difference outside range"))?
        };
        let record = super::duration::DurationRecord::from_array([
            parts[0] as f64,
            parts[1] as f64,
            parts[2] as f64,
            parts[3] as f64,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ]);
        let record = if since { record.negated() } else { record };
        self.temporal_instance(TemporalKind::Duration, TemporalValue::Duration(record))
    }

    fn year_month_to_string(
        &mut self,
        dom: &mut Dom,
        date: CalendarDate,
        options: &JsValue,
    ) -> Result<String, JsError> {
        let options = Self::options_object(options)?;
        let display = self.calendar_name_option(dom, options)?;
        Ok(year_month_text(date, display))
    }

    pub(super) fn plain_year_month_native(
        &mut self,
        dom: &mut Dom,
        method: TemporalMethod,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let first = argument(arguments, 0);
        match method {
            TemporalMethod::From => {
                let date = self.to_temporal_year_month(dom, &first, &argument(arguments, 1))?;
                self.year_month_value(date)
            }
            TemporalMethod::Compare => {
                let one = self.to_temporal_year_month(dom, &first, &JsValue::Undefined)?;
                let two =
                    self.to_temporal_year_month(dom, &argument(arguments, 1), &JsValue::Undefined)?;
                Ok(JsValue::Number(f64::from(order_dates(one.iso, two.iso))))
            }
            TemporalMethod::With => {
                let date = self.year_month_of(receiver)?;
                let JsValue::Object(object) = first else {
                    return Err(JsError::type_error("with() requires an object"));
                };
                if self.temporal_host(object).is_some() {
                    return Err(JsError::type_error("with() requires a partial date object"));
                }
                let calendar = self.get_member(dom, object, "calendar")?;
                if !matches!(calendar, JsValue::Undefined) {
                    return Err(JsError::type_error("with() does not accept a calendar"));
                }
                let zone = self.get_member(dom, object, "timeZone")?;
                if !matches!(zone, JsValue::Undefined) {
                    return Err(JsError::type_error("with() does not accept a timeZone"));
                }
                let mut bag = self.read_year_month_bag(dom, object, date.calendar)?;
                if bag.date.month.is_none()
                    && bag.date.month_code.is_none()
                    && bag.date.year.is_none()
                    && bag.era.is_none()
                    && bag.era_year.is_none()
                {
                    return Err(JsError::type_error("with() requires at least one field"));
                }
                let options = Self::options_object(&argument(arguments, 1))?;
                let constrain = self.overflow_option(dom, options)?;
                let fields = date
                    .fields()
                    .ok_or_else(|| self.range_error("year-month unavailable"))?;
                if bag.date.month.is_none() && bag.date.month_code.is_none() {
                    bag.date.month_code = Some(fields.month_code);
                }
                if bag.date.year.is_none() && bag.era.is_none() && bag.era_year.is_none() {
                    bag.date.year = Some(f64::from(fields.year));
                }
                let result = self.year_month_from_bag(date.calendar, bag, constrain)?;
                self.year_month_value(result)
            }
            TemporalMethod::Add => self.year_month_add(dom, receiver, arguments, 1),
            TemporalMethod::Subtract => self.year_month_add(dom, receiver, arguments, -1),
            TemporalMethod::Until => self.year_month_difference(dom, receiver, arguments, false),
            TemporalMethod::Since => self.year_month_difference(dom, receiver, arguments, true),
            TemporalMethod::Equals => {
                let date = self.year_month_of(receiver)?;
                let other = self.to_temporal_year_month(dom, &first, &JsValue::Undefined)?;
                Ok(JsValue::Boolean(date == other))
            }
            TemporalMethod::ToString => {
                let date = self.year_month_of(receiver)?;
                Ok(JsValue::String(
                    self.year_month_to_string(dom, date, &first)?.into(),
                ))
            }
            TemporalMethod::ToJSON => Ok(JsValue::String(
                year_month_text(self.year_month_of(receiver)?, CalendarDisplay::Auto).into(),
            )),
            TemporalMethod::ToLocaleString => {
                let date = self.year_month_of(receiver)?;
                self.intl_temporal_to_locale_string(
                    dom,
                    TemporalValue::PlainYearMonth(date),
                    arguments,
                )
            }
            TemporalMethod::ValueOf => Err(JsError::type_error(
                "Temporal.PlainYearMonth cannot be converted to a primitive",
            )),
            TemporalMethod::ToPlainDate => {
                let date = self.year_month_of(receiver)?;
                let JsValue::Object(object) = first else {
                    return Err(JsError::type_error(
                        "toPlainDate() requires an object with a day",
                    ));
                };
                let day = self.read_integer_field(dom, object, "day")?;
                let fields = date
                    .fields()
                    .ok_or_else(|| self.range_error("year-month unavailable"))?;
                let bag = CalendarBag {
                    date: DateBag {
                        year: Some(f64::from(fields.year)),
                        month_code: Some(fields.month_code),
                        day,
                        month: None,
                    },
                    ..CalendarBag::default()
                };
                let result = self.calendar_date_from_bag(date.calendar, &bag, true)?;
                self.calendar_date_value(result)
            }
            other => {
                let date = self.year_month_of(receiver)?;
                self.calendar_date_getter_value(date, other)
            }
        }
    }
}

/// Convert a year-month to the first civil day as a real `PlainDate`, whose
/// range is narrower than `PlainYearMonth` at the negative boundary.
fn year_month_plain_date(date: CalendarDate) -> Option<CalendarDate> {
    calendar::year_month_reference(date).filter(|date| date_within_limits(date.iso))
}

/// The calendar difference of two valid first-of-month dates, adjusted to
/// the resolution of `PlainYearMonth`. ISO has exactly twelve months per year:
/// a direct month index avoids constructing an invalid intermediate January
/// at the negative ISO date limit. Other calendars retain provider arithmetic.
fn year_month_parts(from: CalendarDate, to: CalendarDate, largest: Unit) -> Option<DateParts> {
    if from.calendar == CalendarId::Iso {
        let months = (i64::from(to.iso.year) - i64::from(from.iso.year)) * 12
            + i64::from(to.iso.month)
            - i64::from(from.iso.month);
        return Some(if largest == Unit::Year {
            [months / 12, months % 12, 0, 0]
        } else {
            [0, months, 0, 0]
        });
    }
    let mut parts = calendar::difference(from, to, largest)?;
    parts[2..].fill(0);
    Some(parts)
}

/// Round a month/year difference against actual calendar-date anchors. Both
/// anchors must be representable even when the lower one equals the exact
/// destination; `NudgeToCalendarUnit` validates the upper date before choosing.
fn rounded_year_month_difference(
    from: CalendarDate,
    to: CalendarDate,
    settings: &DifferenceSettings,
) -> Option<DateParts> {
    let mut lower = year_month_parts(from, to, settings.largest)?;
    if from.iso == to.iso || (settings.smallest == Unit::Month && settings.increment == 1) {
        return Some(lower);
    }
    let index = match settings.smallest {
        Unit::Year => 0,
        Unit::Month => 1,
        _ => return None,
    };
    let increment = i64::try_from(settings.increment).ok()?;
    if increment <= 0 {
        return None;
    }
    let sign = i64::from(order_dates(to.iso, from.iso));
    lower[index] = lower[index]
        .checked_div(increment)?
        .checked_mul(increment)?;
    lower[index + 1..].fill(0);
    let mut upper = lower;
    upper[index] = upper[index].checked_add(sign.checked_mul(increment)?)?;
    let lower_date = calendar::add(from, lower, true)?;
    let upper_date = calendar::add(from, upper, true)?;
    let end = epoch_days(to.iso);
    let a = (end - epoch_days(lower_date.iso)).checked_mul(sign)?;
    let b = (epoch_days(upper_date.iso) - end).checked_mul(sign)?;
    if a < 0 || b < 0 {
        return None;
    }
    if a == 0 {
        return Some(lower);
    }
    let pick_upper = match settings.mode {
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
        RoundingMode::HalfEven => (lower[index] / increment).rem_euclid(2) != 0,
    };
    year_month_parts(
        from,
        if pick_upper { upper_date } else { lower_date },
        settings.largest,
    )
}

/// A year-month may represent either partially representable boundary month.
fn year_month_within_limits(date: IsoDate) -> bool {
    ((-271_821, 4)..=(275_760, 9)).contains(&(date.year, date.month))
}

fn year_month_text(date: CalendarDate, display: CalendarDisplay) -> String {
    if date.calendar == CalendarId::Iso
        && matches!(display, CalendarDisplay::Auto | CalendarDisplay::Never)
    {
        format!("{}-{:02}", year_text(date.iso.year), date.iso.month)
    } else {
        format!(
            "{}{}",
            date_text(date.iso),
            calendar::annotation(date.calendar, display)
        )
    }
}

/// The members of `Temporal.PlainYearMonth` and its prototype.
pub(super) const SURFACE: Surface = Surface {
    constructor_length: Some(2),
    statics: &[
        member("from", TemporalMethod::From, 1),
        member("compare", TemporalMethod::Compare, 2),
    ],
    methods: &[
        member("with", TemporalMethod::With, 1),
        member("add", TemporalMethod::Add, 1),
        member("subtract", TemporalMethod::Subtract, 1),
        member("until", TemporalMethod::Until, 1),
        member("since", TemporalMethod::Since, 1),
        member("equals", TemporalMethod::Equals, 1),
        member("toString", TemporalMethod::ToString, 0),
        member("toJSON", TemporalMethod::ToJSON, 0),
        member("toLocaleString", TemporalMethod::ToLocaleString, 0),
        member("valueOf", TemporalMethod::ValueOf, 0),
        member("toPlainDate", TemporalMethod::ToPlainDate, 1),
    ],
    getters: &[
        ("calendarId", TemporalMethod::CalendarId),
        ("era", TemporalMethod::Era),
        ("eraYear", TemporalMethod::EraYear),
        ("year", TemporalMethod::Year),
        ("month", TemporalMethod::Month),
        ("monthCode", TemporalMethod::MonthCode),
        ("daysInYear", TemporalMethod::DaysInYear),
        ("daysInMonth", TemporalMethod::DaysInMonth),
        ("monthsInYear", TemporalMethod::MonthsInYear),
        ("inLeapYear", TemporalMethod::InLeapYear),
    ],
};

#[cfg(test)]
mod tests {
    use crate::JsRuntime;
    use render_html::parse_document;

    #[test]
    fn year_month_arithmetic_anchors_to_civil_first_day_and_checks_ranges() {
        let mut dom = parse_document("<!doctype html><html><body></body></html>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let result = runtime
            .execute(
                &mut dom,
                r"let results = [];
                let attempt = f => { try { return f().toString(); } catch (e) { return e.name; } };
                for (let overflow of ['constrain','reject']) {
                  results.push(attempt(() => new Temporal.PlainYearMonth(2024,3).subtract({months:1},{overflow})));
                  results.push(attempt(() => new Temporal.PlainYearMonth(275760,9,'iso8601',30).add({years:-1},{overflow})));
                  results.push(attempt(() => new Temporal.PlainYearMonth(-271821,4,'iso8601',30).add({months:1},{overflow})));
                  results.push(attempt(() => new Temporal.PlainYearMonth(2024,1).add({days:1},{overflow})));
                }
                let a = new Temporal.PlainYearMonth(1970,1), b = new Temporal.PlainYearMonth(1971,1);
                let min = new Temporal.PlainYearMonth(-271821,4), max = new Temporal.PlainYearMonth(275760,9);
                results.push(attempt(() => a.until(b,{roundingIncrement:100000000})));
                results.push(attempt(() => a.since(b,{roundingIncrement:100000000})));
                results.push(attempt(() => a.until(b,{roundingIncrement:24})));
                results.push(attempt(() => min.until(min)));
                results.push(attempt(() => min.until(max)));
                results.push(attempt(() => a.until('-271821-05')));
                results.join('|')",
            )
            .expect("year-month arithmetic must execute");
        assert_eq!(
            result.value.to_js_string().to_lossy(),
            "2024-02|+275759-09|RangeError|RangeError|2024-02|+275759-09|RangeError|RangeError|RangeError|RangeError|P1Y|PT0S|RangeError|-P273790Y8M"
        );
    }
}
