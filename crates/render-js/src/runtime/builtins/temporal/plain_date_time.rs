//! `Temporal.PlainDateTime`: a date and a time of day, with no zone.

use super::calendar::{self, CalendarDate, CalendarDateTime, CalendarId};
use super::duration::{DurationRecord, balance_time};
use super::format::{date_text, time_text};
use super::iso::{
    IsoDateTime, IsoTime, NANOS_PER_DAY, add_iso_date, datetime_epoch_nanos,
    datetime_from_epoch_nanos, datetime_within_limits, time_from_nanos, time_nanos,
};
use super::options::UnitGroup;
use super::plain_date::{CalendarBag, order_dates};
use super::rounding::{RoundingMode, Unit, increment_is_valid, round_to_increment};
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::value::ObjectHost;
use render_dom::Dom;

impl JsRuntime {
    /// The date-time of `receiver`, or a `TypeError` for another value.
    pub(super) fn datetime_of(&self, receiver: ObjectId) -> Result<CalendarDateTime, JsError> {
        match self.temporal_host(receiver) {
            Some(TemporalValue::PlainDateTime(datetime)) => Ok(datetime),
            _ => Err(JsError::type_error(
                "receiver is not a Temporal.PlainDateTime",
            )),
        }
    }

    /// A new `PlainDateTime`, refused outside the representable range.
    pub(super) fn plain_date_time_value(
        &mut self,
        datetime: IsoDateTime,
    ) -> Result<JsValue, JsError> {
        self.calendar_date_time_value(CalendarDateTime::from_iso(datetime, CalendarId::Iso))
    }

    pub(super) fn calendar_date_time_value(
        &mut self,
        datetime: CalendarDateTime,
    ) -> Result<JsValue, JsError> {
        if !datetime_within_limits(datetime.iso()) {
            return Err(
                self.range_error("Temporal.PlainDateTime is outside the representable range")
            );
        }
        self.temporal_instance(
            TemporalKind::PlainDateTime,
            TemporalValue::PlainDateTime(datetime),
        )
    }

    /// The date and time fields of a property bag, read in the alphabetical
    /// order the specification uses for `PrepareCalendarFields`, each converted
    /// as it is read. Returns the date fields and the time fields (`None` when absent).
    pub(super) fn read_datetime_bag(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        calendar: CalendarId,
    ) -> Result<(CalendarBag, [Option<f64>; 6]), JsError> {
        let mut bag = CalendarBag::default();
        let mut time = [None; 6];
        for name in [
            "day",
            "era",
            "eraYear",
            "hour",
            "microsecond",
            "millisecond",
            "minute",
            "month",
            "monthCode",
            "nanosecond",
            "second",
            "year",
        ] {
            if matches!(name, "era" | "eraYear") && !calendar.has_era() {
                continue;
            }
            let value = self.get_member(dom, object, name)?;
            if matches!(value, JsValue::Undefined) {
                continue;
            }
            let number = match name {
                "era" => {
                    bag.era = Some(self.temporal_field_string(dom, &value)?);
                    continue;
                }
                "monthCode" => {
                    let code = self.temporal_field_string(dom, &value)?;
                    self.check_month_code_syntax(&code)?;
                    bag.date.month_code = Some(code);
                    continue;
                }
                _ => self.to_integer_with_truncation(dom, &value)?,
            };
            if matches!(name, "day" | "month") && number <= 0.0 {
                return Err(self.range_error("day and month must be positive"));
            }
            match name {
                "day" => bag.date.day = Some(number),
                "eraYear" => bag.era_year = Some(number),
                "month" => bag.date.month = Some(number),
                "year" => bag.date.year = Some(number),
                "hour" => time[0] = Some(number),
                "minute" => time[1] = Some(number),
                "second" => time[2] = Some(number),
                "millisecond" => time[3] = Some(number),
                "microsecond" => time[4] = Some(number),
                _ => time[5] = Some(number),
            }
        }
        Ok((bag, time))
    }

    /// `ToTemporalDateTime(item, options)`: a `PlainDateTime`, a `PlainDate` (at
    /// midnight), a property bag, or an ISO date-time string.
    fn to_temporal_datetime(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        options: Option<ObjectId>,
    ) -> Result<CalendarDateTime, JsError> {
        let options = options.map_or(JsValue::Undefined, JsValue::Object);
        self.to_temporal_datetime_with_options(dom, item, &options)
    }

    fn to_temporal_datetime_with_options(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        options: &JsValue,
    ) -> Result<CalendarDateTime, JsError> {
        match item {
            JsValue::Object(object) => {
                if let Some(value) = self.temporal_host(*object) {
                    let datetime = match value {
                        TemporalValue::PlainDateTime(datetime) => datetime,
                        TemporalValue::ZonedDateTime(zoned) => CalendarDateTime::from_iso(
                            zoned
                                .local()
                                .ok_or_else(|| self.range_error("invalid zoned date-time"))?,
                            CalendarId::Iso,
                        ),
                        TemporalValue::PlainDate(date) => CalendarDateTime {
                            date: date.iso,
                            time: IsoTime::default(),
                            calendar: date.calendar,
                        },
                        _ => {
                            return Err(JsError::type_error("expected a Temporal date-time value"));
                        }
                    };
                    self.overflow_option(dom, Self::options_object(options)?)?;
                    return Ok(datetime);
                }
                let calendar = self.get_member(dom, *object, "calendar")?;
                let calendar = self.temporal_calendar_identifier(&calendar)?;
                let (date_bag, time_bag) = self.read_datetime_bag(dom, *object, calendar)?;
                let constrain = self.overflow_option(dom, Self::options_object(options)?)?;
                let date = self.calendar_date_from_bag(calendar, &date_bag, constrain)?;
                let time = self.time_from_bag(&time_bag, constrain)?;
                Ok(CalendarDateTime {
                    date: date.iso,
                    time,
                    calendar,
                })
            }
            JsValue::String(text) => {
                let Some(parsed) = super::parse::parse_date_time(&(text).to_lossy()) else {
                    return Err(self.range_error("invalid ISO date-time string"));
                };
                if parsed.utc {
                    return Err(
                        self.range_error("a date-time string may not have a UTC designator")
                    );
                }
                let calendar = match parsed.calendar.as_deref() {
                    None => CalendarId::Iso,
                    Some(id) => CalendarId::parse(id)
                        .ok_or_else(|| self.range_error("unsupported calendar identifier"))?,
                };
                self.overflow_option(dom, Self::options_object(options)?)?;
                let date = super::iso::regulate_date(
                    parsed.date.year,
                    i64::from(parsed.date.month),
                    i64::from(parsed.date.day),
                    false,
                )
                .ok_or_else(|| self.range_error("date-time string is out of range"))?;
                let time = match parsed.time {
                    Some(time) => time,
                    None => super::iso::MIDNIGHT,
                };
                let datetime = CalendarDateTime {
                    date,
                    time,
                    calendar,
                };
                if !datetime_within_limits(datetime.iso()) {
                    return Err(self
                        .range_error("Temporal.PlainDateTime is outside the representable range"));
                }
                Ok(datetime)
            }
            _ => Err(JsError::type_error(
                "expected a Temporal.PlainDateTime, an object or an ISO string",
            )),
        }
    }

    /// The time of a bag's time fields, with absent fields as zero.
    pub(super) fn time_from_bag(
        &mut self,
        fields: &[Option<f64>; 6],
        constrain: bool,
    ) -> Result<IsoTime, JsError> {
        let mut values = [0_i64; 6];
        for (slot, value) in values.iter_mut().zip(fields) {
            if let Some(value) = value {
                if !(-1e15..=1e15).contains(value) {
                    return Err(self.range_error("time fields are out of range"));
                }
                *slot = *value as i64;
            }
        }
        super::iso::regulate_time(values, constrain)
            .ok_or_else(|| self.range_error("time fields are out of range"))
    }

    pub(super) fn plain_date_time_construct(
        &mut self,
        dom: &mut Dom,
        new_target: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let year = self.to_integer_with_truncation(dom, &argument(arguments, 0))?;
        let month = self.to_integer_with_truncation(dom, &argument(arguments, 1))?;
        let day = self.to_integer_with_truncation(dom, &argument(arguments, 2))?;
        let mut time_fields = [None; 6];
        for (index, slot) in time_fields.iter_mut().enumerate() {
            let value = argument(arguments, index + 3);
            if !matches!(value, JsValue::Undefined) {
                *slot = Some(self.to_integer_with_truncation(dom, &value)?);
            }
        }
        let calendar = self.constructor_calendar_identifier(&argument(arguments, 9))?;
        if !(-1e6..=1e6).contains(&year)
            || !(-1e6..=1e6).contains(&month)
            || !(-1e6..=1e6).contains(&day)
        {
            return Err(self.range_error("date fields are out of range"));
        }
        let Some(date) = super::iso::regulate_date(year as i32, month as i64, day as i64, false)
        else {
            return Err(self.range_error("date fields are out of range"));
        };
        let time = self.time_from_bag(&time_fields, false)?;
        let datetime = CalendarDateTime {
            date,
            time,
            calendar,
        };
        if !datetime_within_limits(datetime.iso()) {
            return Err(
                self.range_error("Temporal.PlainDateTime is outside the representable range")
            );
        }
        let prototype =
            self.temporal_prototype_for(dom, TemporalKind::PlainDateTime, new_target)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.allocate_host(
            Some(prototype),
            ObjectHost::Temporal(Box::new(TemporalValue::PlainDateTime(datetime))),
        )))
    }

    /// `AddDateTime`: the time part is added to the time of day, and the whole
    /// days it carries join the date fields of the duration.
    fn datetime_add(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        item: &JsValue,
        options: &JsValue,
        sign: i64,
    ) -> Result<JsValue, JsError> {
        let datetime = self.datetime_of(receiver)?;
        let duration = self.to_temporal_duration(dom, item)?;
        let options = Self::options_object(options)?;
        let constrain = self.overflow_option(dom, options)?;
        let total = time_nanos(datetime.time) + i128::from(sign) * duration.time_nanos();
        let carry = total.div_euclid(NANOS_PER_DAY) as i64;
        let time = time_from_nanos(total.rem_euclid(NANOS_PER_DAY));
        let exact = duration.exact();
        let date = calendar::add(
            datetime.calendar_date(),
            [
                sign * exact[0] as i64,
                sign * exact[1] as i64,
                sign * exact[2] as i64,
                sign * exact[3] as i64 + carry,
            ],
            constrain,
        )
        .ok_or_else(|| self.range_error("date-time arithmetic is out of range"))?;
        self.calendar_date_time_value(CalendarDateTime {
            date: date.iso,
            time,
            calendar: datetime.calendar,
        })
    }

    /// `DifferenceISODateTime`: the calendar difference of the dates, with the
    /// later date stepped back a day when the times of day run the other way.
    fn datetime_difference_record(
        from: CalendarDateTime,
        to: CalendarDateTime,
        largest: Unit,
    ) -> Option<DurationRecord> {
        let mut time_diff = time_nanos(to.time) - time_nanos(from.time);
        let time_sign = time_diff.signum() as i64;
        let date_sign = i64::from(order_dates(to.date, from.date));
        let mut adjusted = to.date;
        if time_sign != 0 && time_sign == -date_sign {
            adjusted = add_iso_date(to.date, 0, 0, 0, time_sign, true)?;
            time_diff -= i128::from(time_sign) * NANOS_PER_DAY;
        }
        let date_largest = largest.min(Unit::Day);
        let [years, months, weeks, days] = calendar::difference(
            from.calendar_date(),
            CalendarDate {
                iso: adjusted,
                calendar: from.calendar,
            },
            date_largest,
        )?;
        let (days, parts) = if largest.nanos().is_some() {
            let total = i128::from(days) * NANOS_PER_DAY + time_diff;
            let parts = balance_time(total, largest);
            (parts[0], parts)
        } else {
            let parts = balance_time(time_diff, Unit::Day);
            (i128::from(days) + parts[0], parts)
        };
        let (years, months, weeks) = if largest.nanos().is_some() {
            (0, 0, 0)
        } else {
            (years, months, weeks)
        };
        let record = [
            years as f64,
            months as f64,
            weeks as f64,
            days as f64,
            parts[1] as f64,
            parts[2] as f64,
            parts[3] as f64,
            parts[4] as f64,
            parts[5] as f64,
            parts[6] as f64,
        ];
        Some(DurationRecord::from_array(record))
    }

    /// `until` and `since` between two date-times.
    fn datetime_difference(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
        since: bool,
    ) -> Result<JsValue, JsError> {
        let from = self.datetime_of(receiver)?;
        let to = self.to_temporal_datetime(dom, &argument(arguments, 0), None)?;
        if from.calendar != to.calendar {
            return Err(self.range_error("date-times use different calendars"));
        }
        let options = Self::options_object(&argument(arguments, 1))?;
        let settings = self.difference_settings(
            dom,
            options,
            since,
            UnitGroup::DateTime,
            Unit::Nanosecond,
            Unit::Day,
        )?;
        let record = Self::datetime_difference_record(from, to, settings.largest)
            .ok_or_else(|| self.range_error("date-time difference out of range"))?;
        let rounded = if settings.smallest == Unit::Nanosecond && settings.increment == 1 {
            record
        } else if from.calendar == CalendarId::Iso {
            self.round_record(
                record,
                settings.largest,
                settings.smallest,
                settings.increment,
                settings.mode,
                Some(from.date),
            )?
        } else {
            Self::round_calendar_datetime_difference(
                from,
                to,
                settings.largest,
                settings.smallest,
                settings.increment,
                settings.mode,
            )
            .ok_or_else(|| self.range_error("rounded date-time difference out of range"))?
        };
        let rounded = if since { rounded.negated() } else { rounded };
        self.temporal_instance(TemporalKind::Duration, TemporalValue::Duration(rounded))
    }

    /// Round against actual civil-calendar anchors; fixed-unit tails are exact
    /// nanoseconds, while year/month/week intervals use their real durations.
    fn round_calendar_datetime_difference(
        from: CalendarDateTime,
        to: CalendarDateTime,
        largest: Unit,
        smallest: Unit,
        increment: i128,
        mode: RoundingMode,
    ) -> Option<DurationRecord> {
        let start = datetime_epoch_nanos(from.iso());
        let end = datetime_epoch_nanos(to.iso());
        let sign = (end - start).signum();
        if sign == 0 {
            return Some(DurationRecord::default());
        }
        let record = Self::datetime_difference_record(from, to, largest)?;
        let exact = record.exact();
        let anchor = |parts| {
            let date = calendar::add(from.calendar_date(), parts, true)?;
            Some(datetime_epoch_nanos(IsoDateTime {
                date: date.iso,
                time: from.time,
            }))
        };
        let result = if let Some(unit) = smallest.nanos() {
            let base = if largest.nanos().is_some() {
                start
            } else {
                anchor([exact[0] as i64, exact[1] as i64, exact[2] as i64, 0])?
            };
            base.checked_add(round_to_increment(
                end - base,
                unit.checked_mul(increment)?,
                mode,
            ))?
        } else {
            let index = match smallest {
                Unit::Year => 0,
                Unit::Month => 1,
                Unit::Week => 2,
                _ => return None,
            };
            let inc = i64::try_from(increment).ok()?;
            if inc <= 0 {
                return None;
            }
            let mut lower = [
                exact[0] as i64,
                exact[1] as i64,
                exact[2] as i64,
                exact[3] as i64,
            ];
            lower[index] = lower[index].checked_div(inc)?.checked_mul(inc)?;
            lower[index + 1..].fill(0);
            let lower_time = anchor(lower)?;
            if lower_time == end {
                lower_time
            } else {
                let mut upper = lower;
                upper[index] = upper[index].checked_add((sign as i64).checked_mul(inc)?)?;
                let upper_time = anchor(upper)?;
                let a = (end - lower_time) * sign;
                let b = (upper_time - end) * sign;
                if a < 0 || b < 0 {
                    return None;
                }
                let upper = match mode {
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
                if upper { upper_time } else { lower_time }
            }
        };
        let rounded = datetime_from_epoch_nanos(result);
        if !datetime_within_limits(rounded) {
            return None;
        }
        Self::datetime_difference_record(
            from,
            CalendarDateTime::from_iso(rounded, from.calendar),
            largest,
        )
    }

    /// `round(roundTo)`: the date-time rounded to a day or a time unit.
    fn datetime_round(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let datetime = self.datetime_of(receiver)?;
        let round_to = argument(arguments, 0);
        let (increment, mode, smallest) = match &round_to {
            JsValue::Undefined => {
                return Err(JsError::type_error("round requires an options argument"));
            }
            JsValue::String(text) => match Unit::parse(&(text).to_lossy()) {
                Some(unit) if unit >= Unit::Day => (1, RoundingMode::HalfExpand, Some(unit)),
                _ => return Err(self.range_error("invalid smallestUnit")),
            },
            other => {
                let options = Self::options_object(other)?;
                let increment = self.rounding_increment_option(dom, options)?;
                let mode = self.rounding_mode_option(dom, options, RoundingMode::HalfExpand)?;
                let smallest =
                    self.unit_in_group(dom, options, "smallestUnit", UnitGroup::DayAndTime, false)?;
                (increment, mode, smallest)
            }
        };
        let Some(unit) = smallest else {
            return Err(self.range_error("round requires smallestUnit"));
        };
        if !increment_is_valid(unit, increment) {
            return Err(self.range_error("roundingIncrement is not valid for this unit"));
        }
        let unit_nanos = unit.nanos().unwrap_or(NANOS_PER_DAY);
        let rounded = round_to_increment(time_nanos(datetime.time), unit_nanos * increment, mode);
        let carry = rounded.div_euclid(NANOS_PER_DAY) as i64;
        let date = add_iso_date(datetime.date, 0, 0, 0, carry, true)
            .ok_or_else(|| self.range_error("date-time is outside the representable range"))?;
        let time = time_from_nanos(rounded.rem_euclid(NANOS_PER_DAY));
        self.calendar_date_time_value(CalendarDateTime {
            date,
            time,
            calendar: datetime.calendar,
        })
    }

    /// `toString` and `toJSON`: the date, the time at the requested precision,
    /// and the calendar annotation, from the rounded date-time.
    fn datetime_to_string(
        &mut self,
        dom: &mut Dom,
        datetime: CalendarDateTime,
        options: &JsValue,
    ) -> Result<String, JsError> {
        let options = Self::options_object(options)?;
        let display = self.calendar_name_option(dom, options)?;
        let digits = self.fractional_digits_option(dom, options)?;
        let mode = self.rounding_mode_option(dom, options, RoundingMode::Trunc)?;
        let smallest = self.unit_in_group(
            dom,
            options,
            "smallestUnit",
            UnitGroup::MinuteAndFiner,
            false,
        )?;
        let (precision, unit_nanos) = super::instant::seconds_precision(smallest, digits);
        let rounded = round_to_increment(time_nanos(datetime.time), unit_nanos, mode);
        let carry = rounded.div_euclid(NANOS_PER_DAY) as i64;
        let date = add_iso_date(datetime.date, 0, 0, 0, carry, true).ok_or_else(|| {
            self.range_error("Temporal.PlainDateTime is outside the representable range")
        })?;
        let time = time_from_nanos(rounded.rem_euclid(NANOS_PER_DAY));
        if !datetime_within_limits(IsoDateTime { date, time }) {
            return Err(
                self.range_error("Temporal.PlainDateTime is outside the representable range")
            );
        }
        Ok(format!(
            "{}T{}{}",
            date_text(date),
            time_text(time, precision),
            calendar::annotation(datetime.calendar, display)
        ))
    }

    /// The `PlainDateTime` statics, getters and methods, dispatched by name.
    pub(super) fn plain_date_time_native(
        &mut self,
        dom: &mut Dom,
        method: TemporalMethod,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let first = argument(arguments, 0);
        match method {
            TemporalMethod::From => {
                let datetime =
                    self.to_temporal_datetime_with_options(dom, &first, &argument(arguments, 1))?;
                self.calendar_date_time_value(datetime)
            }
            TemporalMethod::Compare => {
                let one = self.to_temporal_datetime(dom, &first, None)?;
                let two = self.to_temporal_datetime(dom, &argument(arguments, 1), None)?;
                Ok(JsValue::Number(f64::from(order_datetimes(
                    one.iso(),
                    two.iso(),
                ))))
            }
            TemporalMethod::Add | TemporalMethod::Subtract => {
                let sign = if method == TemporalMethod::Add { 1 } else { -1 };
                self.datetime_add(dom, receiver, &first, &argument(arguments, 1), sign)
            }
            TemporalMethod::Until => self.datetime_difference(dom, receiver, arguments, false),
            TemporalMethod::Since => self.datetime_difference(dom, receiver, arguments, true),
            TemporalMethod::Round => self.datetime_round(dom, receiver, arguments),
            TemporalMethod::Equals => {
                let datetime = self.datetime_of(receiver)?;
                let other = self.to_temporal_datetime(dom, &first, None)?;
                Ok(JsValue::Boolean(datetime == other))
            }
            TemporalMethod::ToString => {
                let datetime = self.datetime_of(receiver)?;
                Ok(JsValue::String(
                    self.datetime_to_string(dom, datetime, &first)?.into(),
                ))
            }
            TemporalMethod::ToLocaleString => {
                let datetime = self.datetime_of(receiver)?;
                self.intl_temporal_to_locale_string(
                    dom,
                    TemporalValue::PlainDateTime(datetime),
                    arguments,
                )
            }
            TemporalMethod::ToJSON => {
                let datetime = self.datetime_of(receiver)?;
                Ok(JsValue::String(
                    (format!(
                        "{}T{}{}",
                        date_text(datetime.date),
                        time_text(datetime.time, super::format::Precision::Auto),
                        calendar::annotation(
                            datetime.calendar,
                            super::options::CalendarDisplay::Auto
                        )
                    ))
                    .into(),
                ))
            }
            TemporalMethod::ValueOf => Err(JsError::type_error(
                "Temporal.PlainDateTime cannot be converted to a primitive; use compare() or toString()",
            )),
            TemporalMethod::With => self.datetime_with(dom, receiver, arguments),
            TemporalMethod::WithPlainTime => {
                let datetime = self.datetime_of(receiver)?;
                let time = if matches!(first, JsValue::Undefined) {
                    super::iso::MIDNIGHT
                } else {
                    self.to_temporal_plain_time(dom, &first, None)?
                };
                self.calendar_date_time_value(CalendarDateTime { time, ..datetime })
            }
            TemporalMethod::WithCalendar => {
                let datetime = self.datetime_of(receiver)?;
                if matches!(first, JsValue::Undefined) {
                    return Err(JsError::type_error("withCalendar requires a calendar"));
                }
                let calendar = self.temporal_calendar_identifier(&first)?;
                self.calendar_date_time_value(CalendarDateTime {
                    calendar,
                    ..datetime
                })
            }
            TemporalMethod::ToZonedDateTime => {
                let datetime = self.datetime_of(receiver)?;
                if datetime.calendar != CalendarId::Iso {
                    return Err(
                        self.range_error("non-ISO calendar not yet supported by ZonedDateTime")
                    );
                }
                let zone = self.to_temporal_zone(&first)?;
                let options = Self::options_object(&argument(arguments, 1))?;
                let choice = self.zoned_disambiguation_option(dom, options)?;
                let nanos = zone
                    .resolve(datetime.iso(), choice)
                    .ok_or_else(|| self.range_error("ambiguous or invalid zoned wall time"))?;
                self.zoned_value(nanos, zone)
            }
            TemporalMethod::ToPlainDate => {
                let datetime = self.datetime_of(receiver)?;
                self.temporal_instance(
                    TemporalKind::PlainDate,
                    TemporalValue::PlainDate(datetime.calendar_date()),
                )
            }
            TemporalMethod::ToPlainTime => {
                let datetime = self.datetime_of(receiver)?;
                self.temporal_instance(
                    TemporalKind::PlainTime,
                    TemporalValue::PlainTime(datetime.time),
                )
            }
            other => self.datetime_getter(receiver, other),
        }
    }

    /// `with(dateTimeLike, options)`: the date-time with the named fields replaced.
    fn datetime_with(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let datetime = self.datetime_of(receiver)?;
        let JsValue::Object(object) = argument(arguments, 0) else {
            return Err(JsError::type_error("with() requires an object"));
        };
        if self.temporal_host(object).is_some() {
            return Err(JsError::type_error(
                "with() requires a partial date-time object",
            ));
        }
        let calendar = self.get_member(dom, object, "calendar")?;
        if !matches!(calendar, JsValue::Undefined) {
            return Err(JsError::type_error("with() does not accept a calendar"));
        }
        let zone = self.get_member(dom, object, "timeZone")?;
        if !matches!(zone, JsValue::Undefined) {
            return Err(JsError::type_error("with() does not accept a timeZone"));
        }
        let (mut date_bag, time_bag) = self.read_datetime_bag(dom, object, datetime.calendar)?;
        let any_time = time_bag.iter().any(Option::is_some);
        let any_date = date_bag.date.day.is_some()
            || date_bag.date.month.is_some()
            || date_bag.date.month_code.is_some()
            || date_bag.date.year.is_some()
            || date_bag.era.is_some()
            || date_bag.era_year.is_some();
        if !any_time && !any_date {
            return Err(JsError::type_error("with() requires at least one field"));
        }
        let options = Self::options_object(&argument(arguments, 1))?;
        let constrain = self.overflow_option(dom, options)?;
        let base = datetime
            .calendar_date()
            .fields()
            .ok_or_else(|| self.range_error("calendar date out of range"))?;
        date_bag.date.day = Some(date_bag.date.day.unwrap_or(f64::from(base.day)));
        if date_bag.date.month.is_none() && date_bag.date.month_code.is_none() {
            date_bag.date.month_code = Some(base.month_code);
            if datetime.calendar == CalendarId::Iso {
                date_bag.date.month = Some(f64::from(base.month));
            }
        }
        if date_bag.date.year.is_none() && date_bag.era.is_none() && date_bag.era_year.is_none() {
            date_bag.date.year = Some(f64::from(base.year));
        }
        let date = self.calendar_date_from_bag(datetime.calendar, &date_bag, constrain)?;
        let time = datetime.time;
        let base = [
            f64::from(time.hour),
            f64::from(time.minute),
            f64::from(time.second),
            f64::from(time.millisecond),
            f64::from(time.microsecond),
            f64::from(time.nanosecond),
        ];
        let mut merged_time = [None; 6];
        for (index, slot) in merged_time.iter_mut().enumerate() {
            *slot = Some(time_bag[index].unwrap_or(base[index]));
        }
        let time = self.time_from_bag(&merged_time, constrain)?;
        self.calendar_date_time_value(CalendarDateTime {
            date: date.iso,
            time,
            calendar: datetime.calendar,
        })
    }

    /// The `PlainDateTime` getters, derived from the stored date and time.
    fn datetime_getter(
        &mut self,
        receiver: ObjectId,
        method: TemporalMethod,
    ) -> Result<JsValue, JsError> {
        let datetime = self.datetime_of(receiver)?;
        let time = datetime.time;
        Ok(match method {
            TemporalMethod::Hour => JsValue::Number(f64::from(time.hour)),
            TemporalMethod::Minute => JsValue::Number(f64::from(time.minute)),
            TemporalMethod::Second => JsValue::Number(f64::from(time.second)),
            TemporalMethod::Millisecond => JsValue::Number(f64::from(time.millisecond)),
            TemporalMethod::Microsecond => JsValue::Number(f64::from(time.microsecond)),
            TemporalMethod::Nanosecond => JsValue::Number(f64::from(time.nanosecond)),
            _ => return self.calendar_date_getter_value(datetime.calendar_date(), method),
        })
    }
}

/// The date-time order as -1, 0 or 1, comparing dates and then times.
fn order_datetimes(one: IsoDateTime, two: IsoDateTime) -> i8 {
    match one.cmp(&two) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// The members of `Temporal.PlainDateTime` and its prototype.
pub(super) const SURFACE: Surface = Surface {
    constructor_length: Some(3),
    statics: &[
        member("from", TemporalMethod::From, 1),
        member("compare", TemporalMethod::Compare, 2),
    ],
    methods: &[
        member("with", TemporalMethod::With, 1),
        member("withPlainTime", TemporalMethod::WithPlainTime, 0),
        member("withCalendar", TemporalMethod::WithCalendar, 1),
        member("add", TemporalMethod::Add, 1),
        member("subtract", TemporalMethod::Subtract, 1),
        member("until", TemporalMethod::Until, 1),
        member("since", TemporalMethod::Since, 1),
        member("round", TemporalMethod::Round, 1),
        member("equals", TemporalMethod::Equals, 1),
        member("toString", TemporalMethod::ToString, 0),
        member("toJSON", TemporalMethod::ToJSON, 0),
        member("toLocaleString", TemporalMethod::ToLocaleString, 0),
        member("valueOf", TemporalMethod::ValueOf, 0),
        member("toPlainDate", TemporalMethod::ToPlainDate, 0),
        member("toZonedDateTime", TemporalMethod::ToZonedDateTime, 1),
        member("toPlainTime", TemporalMethod::ToPlainTime, 0),
    ],
    getters: &[
        ("calendarId", TemporalMethod::CalendarId),
        ("era", TemporalMethod::Era),
        ("eraYear", TemporalMethod::EraYear),
        ("year", TemporalMethod::Year),
        ("month", TemporalMethod::Month),
        ("monthCode", TemporalMethod::MonthCode),
        ("day", TemporalMethod::Day),
        ("hour", TemporalMethod::Hour),
        ("minute", TemporalMethod::Minute),
        ("second", TemporalMethod::Second),
        ("millisecond", TemporalMethod::Millisecond),
        ("microsecond", TemporalMethod::Microsecond),
        ("nanosecond", TemporalMethod::Nanosecond),
        ("dayOfWeek", TemporalMethod::DayOfWeek),
        ("dayOfYear", TemporalMethod::DayOfYear),
        ("weekOfYear", TemporalMethod::WeekOfYear),
        ("yearOfWeek", TemporalMethod::YearOfWeek),
        ("daysInWeek", TemporalMethod::DaysInWeek),
        ("daysInMonth", TemporalMethod::DaysInMonth),
        ("daysInYear", TemporalMethod::DaysInYear),
        ("monthsInYear", TemporalMethod::MonthsInYear),
        ("inLeapYear", TemporalMethod::InLeapYear),
    ],
};
