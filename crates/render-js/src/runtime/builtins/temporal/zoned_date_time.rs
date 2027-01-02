//! `Temporal.ZonedDateTime`: exact epoch nanoseconds and a timezone identity
//! with a civil calendar identity. Named-zone rules are supplied by the
//! bundled IANA timezone provider; all observable JS algorithms live here.

use super::calendar::{self, CalendarDate, CalendarDateTime, CalendarId};
use super::duration::{DurationRecord, balance_time};
use super::format::{Precision, date_text, time_text};
use super::instant::{bigint_of, nanos_of_bigint, seconds_precision};
use super::iso::{
    IsoDateTime, MIDNIGHT, NANOS_PER_SECOND, add_days, datetime_epoch_nanos,
    datetime_from_epoch_nanos, datetime_within_limits, epoch_days, instant_within_limits,
    is_valid_date, time_nanos,
};
use super::options::{CalendarDisplay, DifferenceSettings, UnitGroup};
use super::plain_date::CalendarBag;
use super::rounding::{RoundingMode, Unit, increment_is_valid, round_instant, round_to_increment};
use super::time_zone::{Disambiguation, ZoneId, offset_text, round_offset_minute};
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::{JsError, JsValue, ObjectId, runtime::JsRuntime};
use render_dom::Dom;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ZonedDateTime {
    pub(super) nanos: i128,
    pub(super) zone: ZoneId,
    pub(super) calendar: CalendarId,
}

impl ZonedDateTime {
    pub(super) fn local(self) -> Option<IsoDateTime> {
        self.zone.local_datetime(self.nanos)
    }

    pub(super) fn calendar_date(self) -> Option<CalendarDate> {
        Some(CalendarDate {
            iso: self.local()?.date,
            calendar: self.calendar,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OffsetOption {
    Ignore,
    Use,
    Prefer,
    Reject,
}

#[derive(Clone, Copy)]
struct ZonedOptions {
    disambiguation: Disambiguation,
    offset: OffsetOption,
    constrain: bool,
}

#[derive(Clone, Copy)]
enum OffsetBehavior {
    Wall,
    Exact(i128),
    Option { nanos: i128, match_minutes: bool },
}

#[derive(Default)]
struct ZonedBag {
    date: CalendarBag,
    time: [Option<f64>; 6],
    offset: Option<i128>,
    zone: Option<ZoneId>,
}

impl ZonedBag {
    fn any_field(&self) -> bool {
        self.date.date.year.is_some()
            || self.date.date.month.is_some()
            || self.date.date.month_code.is_some()
            || self.date.date.day.is_some()
            || self.date.era.is_some()
            || self.date.era_year.is_some()
            || self.offset.is_some()
            || self.time.iter().any(Option::is_some)
    }
}

/// Resolve a wall date/time or explicit offset into the actual instant,
/// allowing minute-rounded historical offsets only for the string grammar.
fn interpret(
    zone: ZoneId,
    datetime: IsoDateTime,
    behavior: OffsetBehavior,
    options: ZonedOptions,
) -> Option<i128> {
    if !datetime_within_limits(datetime) {
        return None;
    }
    let local = datetime_epoch_nanos(datetime);
    let result =
        match (behavior, options.offset) {
            (OffsetBehavior::Wall, _) | (OffsetBehavior::Option { .. }, OffsetOption::Ignore) => {
                zone.resolve(datetime, options.disambiguation)?
            }
            (OffsetBehavior::Exact(offset), _)
            | (OffsetBehavior::Option { nanos: offset, .. }, OffsetOption::Use) => {
                local.checked_sub(offset)?
            }
            (
                OffsetBehavior::Option {
                    nanos,
                    match_minutes,
                },
                offset_option,
            ) => {
                // CheckISODaysRange is required before deriving the unbalanced
                // UTC wall-clock epoch for offset matching (unlike exact/use).
                if epoch_days(datetime.date).unsigned_abs() > 100_000_000 {
                    return None;
                }
                let possible = zone.wall_offsets(datetime)?.possible();
                if possible.into_iter().flatten().any(|offset| {
                    !instant_within_limits(local - i128::from(offset) * NANOS_PER_SECOND)
                }) {
                    return None;
                }
                let candidate = possible.into_iter().flatten().find(|offset| {
                    let candidate = i128::from(*offset) * NANOS_PER_SECOND;
                    candidate == nanos || (match_minutes && round_offset_minute(candidate) == nanos)
                });
                if let Some(candidate) = candidate {
                    local - i128::from(candidate) * NANOS_PER_SECOND
                } else if offset_option == OffsetOption::Reject {
                    return None;
                } else {
                    zone.resolve(datetime, options.disambiguation)?
                }
            }
        };
    instant_within_limits(result).then_some(result)
}

impl JsRuntime {
    pub(super) fn zoned_value(&mut self, nanos: i128, zone: ZoneId) -> Result<JsValue, JsError> {
        self.calendar_zoned_value(nanos, zone, CalendarId::Iso)
    }

    pub(super) fn calendar_zoned_value(
        &mut self,
        nanos: i128,
        zone: ZoneId,
        calendar: CalendarId,
    ) -> Result<JsValue, JsError> {
        if !instant_within_limits(nanos) {
            return Err(self.range_error("Temporal.ZonedDateTime is outside its epoch range"));
        }
        self.temporal_instance(
            TemporalKind::ZonedDateTime,
            TemporalValue::ZonedDateTime(ZonedDateTime {
                nanos,
                zone,
                calendar,
            }),
        )
    }

    fn zoned_of(&self, receiver: ObjectId) -> Result<ZonedDateTime, JsError> {
        match self.temporal_host(receiver) {
            Some(TemporalValue::ZonedDateTime(zoned)) => Ok(zoned),
            _ => Err(JsError::type_error(
                "receiver is not a Temporal.ZonedDateTime",
            )),
        }
    }

    fn checked_local(&mut self, zoned: ZonedDateTime) -> Result<IsoDateTime, JsError> {
        zoned
            .local()
            .ok_or_else(|| self.range_error("cannot resolve timezone offset"))
    }

    fn checked_offset(&mut self, zoned: ZonedDateTime) -> Result<i128, JsError> {
        zoned
            .zone
            .offset_nanos(zoned.nanos)
            .ok_or_else(|| self.range_error("cannot resolve timezone offset"))
    }

    fn checked_interpret(
        &mut self,
        zone: ZoneId,
        datetime: IsoDateTime,
        behavior: OffsetBehavior,
        options: ZonedOptions,
    ) -> Result<i128, JsError> {
        interpret(zone, datetime, behavior, options)
            .ok_or_else(|| self.range_error("invalid or ambiguous zoned date-time or offset"))
    }

    /// The constructor accepts only an identifier string, not a date string
    /// or an object convertible to a string.
    pub(super) fn zoned_date_time_construct(
        &mut self,
        dom: &mut Dom,
        new_target: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let value = self.to_bigint_value(dom, &argument(arguments, 0))?;
        let nanos = nanos_of_bigint(&value)
            .filter(|n| instant_within_limits(*n))
            .ok_or_else(|| self.range_error("Temporal.ZonedDateTime is outside its epoch range"))?;
        let JsValue::String(zone) = argument(arguments, 1) else {
            return Err(JsError::type_error("timeZone must be an identifier string"));
        };
        let zone = ZoneId::parse_identifier(&zone.to_lossy())
            .ok_or_else(|| self.range_error("invalid time zone identifier"))?;
        let calendar = self.constructor_calendar_identifier(&argument(arguments, 2))?;
        let prototype =
            self.temporal_prototype_for(dom, TemporalKind::ZonedDateTime, new_target)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.allocate_host(
            Some(prototype),
            crate::value::ObjectHost::Temporal(Box::new(TemporalValue::ZonedDateTime(
                ZonedDateTime {
                    nanos,
                    zone,
                    calendar,
                },
            ))),
        )))
    }

    /// Convert a string or `ZonedDateTime` object into a timezone identifier.
    /// ISO representations use their annotation in preference to an offset,
    /// and sub-minute offsets are not themselves timezones.
    pub(super) fn to_temporal_zone(&mut self, value: &JsValue) -> Result<ZoneId, JsError> {
        match value {
            JsValue::Object(object) => match self.temporal_host(*object) {
                Some(TemporalValue::ZonedDateTime(zdt)) => Ok(zdt.zone),
                _ => Err(JsError::type_error(
                    "timeZone must be a string or a ZonedDateTime",
                )),
            },
            JsValue::String(text) => {
                let text = text.to_lossy();
                if let Some(zone) = ZoneId::parse_identifier(&text) {
                    return Ok(zone);
                }
                let parsed = super::parse::parse_date_time(&text)
                    .or_else(|| super::parse::parse_time_string(&text))
                    .or_else(|| super::parse::parse_year_month(&text))
                    .or_else(|| super::parse::parse_month_day(&text));
                let Some(parsed) = parsed else {
                    return Err(self.range_error("invalid time zone string"));
                };
                if !is_valid_date(
                    parsed.date.year,
                    i64::from(parsed.date.month),
                    i64::from(parsed.date.day),
                ) {
                    return Err(self.range_error("invalid time zone string date"));
                }
                if let Some(annotation) = parsed.time_zone {
                    return ZoneId::parse_identifier(&annotation)
                        .ok_or_else(|| self.range_error("invalid time zone annotation"));
                }
                if parsed.utc {
                    return ZoneId::parse_identifier("UTC")
                        .ok_or_else(|| self.range_error("UTC timezone unavailable"));
                }
                if let Some(offset) = parsed.offset.filter(|_| !parsed.offset_has_subminute) {
                    let seconds = i32::try_from(offset / NANOS_PER_SECOND)
                        .map_err(|_| self.range_error("invalid offset"))?;
                    return Ok(ZoneId::Fixed(seconds));
                }
                Err(self.range_error("time zone string has no valid timezone identifier"))
            }
            _ => Err(JsError::type_error(
                "timeZone must be a string or a ZonedDateTime",
            )),
        }
    }

    /// `PrepareTemporalFields` for the ISO calendar. Each field is obtained and
    /// converted at the specified alphabetical position.
    fn read_zoned_fields(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        partial: bool,
        require_zone: bool,
        calendar: CalendarId,
    ) -> Result<ZonedBag, JsError> {
        let mut bag = ZonedBag::default();
        for field in [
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
            "offset",
            "second",
            "timeZone",
            "year",
        ] {
            if (partial && field == "timeZone")
                || (matches!(field, "era" | "eraYear") && !calendar.has_era())
            {
                continue;
            }
            let value = self.get_member(dom, object, field)?;
            if matches!(value, JsValue::Undefined) {
                if field == "timeZone" && require_zone {
                    return Err(JsError::type_error("a zoned date-time needs timeZone"));
                }
                continue;
            }
            match field {
                "era" => bag.date.era = Some(self.temporal_field_string(dom, &value)?),
                "eraYear" => {
                    bag.date.era_year = Some(self.to_integer_with_truncation(dom, &value)?);
                }
                "timeZone" => bag.zone = Some(self.to_temporal_zone(&value)?),
                "offset" => {
                    let text = self.temporal_field_string(dom, &value)?;
                    let Some((offset, _)) = super::parse::parse_offset_string(&text) else {
                        return Err(self.range_error("invalid UTC offset string"));
                    };
                    bag.offset = Some(offset);
                }
                "monthCode" => {
                    let text = self.temporal_field_string(dom, &value)?;
                    self.check_month_code_syntax(&text)?;
                    bag.date.date.month_code = Some(text);
                }
                field => {
                    let number = self.to_integer_with_truncation(dom, &value)?;
                    match field {
                        "day" => {
                            if number <= 0.0 {
                                return Err(self.range_error("day must be positive"));
                            }
                            bag.date.date.day = Some(number);
                        }
                        "month" => {
                            if number <= 0.0 {
                                return Err(self.range_error("month must be positive"));
                            }
                            bag.date.date.month = Some(number);
                        }
                        "year" => bag.date.date.year = Some(number),
                        "hour" => bag.time[0] = Some(number),
                        "minute" => bag.time[1] = Some(number),
                        "second" => bag.time[2] = Some(number),
                        "millisecond" => bag.time[3] = Some(number),
                        "microsecond" => bag.time[4] = Some(number),
                        _ => bag.time[5] = Some(number),
                    }
                }
            }
        }
        Ok(bag)
    }

    pub(super) fn zoned_disambiguation_option(
        &mut self,
        dom: &mut Dom,
        options: Option<ObjectId>,
    ) -> Result<Disambiguation, JsError> {
        Ok(
            match self.enumerated_option(
                dom,
                options,
                "disambiguation",
                &["compatible", "earlier", "later", "reject"],
            )? {
                Some("earlier") => Disambiguation::Earlier,
                Some("later") => Disambiguation::Later,
                Some("reject") => Disambiguation::Reject,
                _ => Disambiguation::Compatible,
            },
        )
    }

    /// Read and independently validate options after the item fields.
    fn zoned_options(
        &mut self,
        dom: &mut Dom,
        options: &JsValue,
        fallback: OffsetOption,
    ) -> Result<ZonedOptions, JsError> {
        let options = Self::options_object(options)?;
        let disambiguation = self.zoned_disambiguation_option(dom, options)?;
        let offset = match self.enumerated_option(
            dom,
            options,
            "offset",
            &["ignore", "use", "prefer", "reject"],
        )? {
            Some("ignore") => OffsetOption::Ignore,
            Some("use") => OffsetOption::Use,
            Some("prefer") => OffsetOption::Prefer,
            Some("reject") => OffsetOption::Reject,
            _ => fallback,
        };
        let constrain = self.overflow_option(dom, options)?;
        Ok(ZonedOptions {
            disambiguation,
            offset,
            constrain,
        })
    }

    /// `relativeTo` property bags use the same alphabetically ordered field
    /// conversions as `ZonedDateTime`, but a missing timezone denotes a date.
    pub(super) fn relative_datetime_bag(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
    ) -> Result<super::duration::RelativeTo, JsError> {
        let calendar = self.get_member(dom, object, "calendar")?;
        let calendar = self.temporal_calendar_identifier(&calendar)?;
        let bag = self.read_zoned_fields(dom, object, false, false, calendar)?;
        let calendar_date = self.calendar_date_from_bag(calendar, &bag.date, true)?;
        let date = calendar_date.iso;
        let time = self.time_from_bag(&bag.time, true)?;
        let Some(zone) = bag.zone else {
            return Ok(super::duration::RelativeTo::Plain(calendar_date));
        };
        let behavior = bag
            .offset
            .map_or(OffsetBehavior::Wall, |nanos| OffsetBehavior::Option {
                nanos,
                match_minutes: false,
            });
        let nanos = self.checked_interpret(
            zone,
            IsoDateTime { date, time },
            behavior,
            ZonedOptions {
                disambiguation: Disambiguation::Compatible,
                offset: OffsetOption::Reject,
                constrain: true,
            },
        )?;
        Ok(super::duration::RelativeTo::Zoned(ZonedDateTime {
            nanos,
            zone,
            calendar,
        }))
    }

    pub(super) fn to_temporal_zoned_datetime(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        options: &JsValue,
    ) -> Result<ZonedDateTime, JsError> {
        match item {
            JsValue::Object(object) => {
                if let Some(TemporalValue::ZonedDateTime(zoned)) = self.temporal_host(*object) {
                    self.zoned_options(dom, options, OffsetOption::Reject)?;
                    return Ok(zoned);
                }
                let calendar = self.get_member(dom, *object, "calendar")?;
                let calendar = self.temporal_calendar_identifier(&calendar)?;
                let bag = self.read_zoned_fields(dom, *object, false, true, calendar)?;
                let opts = self.zoned_options(dom, options, OffsetOption::Reject)?;
                let date = self
                    .calendar_date_from_bag(calendar, &bag.date, opts.constrain)?
                    .iso;
                let time = self.time_from_bag(&bag.time, opts.constrain)?;
                let zone = bag
                    .zone
                    .ok_or_else(|| JsError::type_error("a zoned date-time needs timeZone"))?;
                let behavior =
                    bag.offset
                        .map_or(OffsetBehavior::Wall, |nanos| OffsetBehavior::Option {
                            nanos,
                            match_minutes: false,
                        });
                let nanos =
                    self.checked_interpret(zone, IsoDateTime { date, time }, behavior, opts)?;
                Ok(ZonedDateTime {
                    nanos,
                    zone,
                    calendar,
                })
            }
            JsValue::String(text) => {
                let parsed = super::parse::parse_date_time(&text.to_lossy())
                    .ok_or_else(|| self.range_error("invalid zoned date-time string"))?;
                if !is_valid_date(
                    parsed.date.year,
                    i64::from(parsed.date.month),
                    i64::from(parsed.date.day),
                ) {
                    return Err(self.range_error("invalid date in zoned date-time string"));
                }
                let annotation = parsed.time_zone.ok_or_else(|| {
                    self.range_error("zoned date-time strings require timezone annotation")
                })?;
                let zone = ZoneId::parse_identifier(&annotation)
                    .ok_or_else(|| self.range_error("invalid timezone annotation"))?;
                let calendar = match parsed.calendar.as_deref() {
                    None => CalendarId::Iso,
                    Some(id) => CalendarId::parse(id)
                        .ok_or_else(|| self.range_error("unsupported calendar identifier"))?,
                };
                let opts = self.zoned_options(dom, options, OffsetOption::Reject)?;
                let nanos = if let Some(time) = parsed.time {
                    let behavior = if parsed.utc {
                        OffsetBehavior::Exact(0)
                    } else {
                        parsed
                            .offset
                            .map_or(OffsetBehavior::Wall, |nanos| OffsetBehavior::Option {
                                nanos,
                                match_minutes: !parsed.offset_has_subminute,
                            })
                    };
                    self.checked_interpret(
                        zone,
                        IsoDateTime {
                            date: parsed.date,
                            time,
                        },
                        behavior,
                        opts,
                    )?
                } else {
                    zone.start_of_day(parsed.date)
                        .filter(|n| instant_within_limits(*n))
                        .ok_or_else(|| self.range_error("start of day is outside instant range"))?
                };
                Ok(ZonedDateTime {
                    nanos,
                    zone,
                    calendar,
                })
            }
            _ => Err(JsError::type_error(
                "expected a ZonedDateTime, string or object",
            )),
        }
    }

    fn zoned_getter(
        &mut self,
        zdt: ZonedDateTime,
        method: TemporalMethod,
    ) -> Result<JsValue, JsError> {
        use TemporalMethod as M;
        match method {
            M::EpochNanoseconds => Ok(JsValue::BigInt(bigint_of(zdt.nanos))),
            M::EpochMilliseconds => Ok(JsValue::Number(zdt.nanos.div_euclid(1_000_000) as f64)),
            M::CalendarId => Ok(JsValue::String(zdt.calendar.name().into())),
            M::TimeZoneId => Ok(JsValue::String(
                zdt.zone
                    .name()
                    .ok_or_else(|| self.range_error("invalid timezone identity"))?
                    .into(),
            )),
            M::Offset => Ok(JsValue::String(
                offset_text(self.checked_offset(zdt)?, true).into(),
            )),
            M::OffsetNanoseconds => Ok(JsValue::Number(self.checked_offset(zdt)? as f64)),
            M::HoursInDay => {
                let local = self.checked_local(zdt)?;
                let start = zdt
                    .zone
                    .start_of_day(local.date)
                    .ok_or_else(|| self.range_error("cannot determine start of day"))?;
                let end = zdt
                    .zone
                    .start_of_day(add_days(local.date, 1))
                    .ok_or_else(|| self.range_error("cannot determine end of day"))?;
                // An offset transition can produce fractional-hour days.
                Ok(JsValue::Number((end - start) as f64 / 3_600_000_000_000.0))
            }
            _ => {
                let local = self.checked_local(zdt)?;
                Ok(match method {
                    M::Hour => JsValue::Number(f64::from(local.time.hour)),
                    M::Minute => JsValue::Number(f64::from(local.time.minute)),
                    M::Second => JsValue::Number(f64::from(local.time.second)),
                    M::Millisecond => JsValue::Number(f64::from(local.time.millisecond)),
                    M::Microsecond => JsValue::Number(f64::from(local.time.microsecond)),
                    M::Nanosecond => JsValue::Number(f64::from(local.time.nanosecond)),
                    _ => {
                        return self.calendar_date_getter_value(
                            CalendarDate {
                                iso: local.date,
                                calendar: zdt.calendar,
                            },
                            method,
                        );
                    }
                })
            }
        }
    }

    fn zoned_text(
        &mut self,
        dom: &mut Dom,
        zdt: ZonedDateTime,
        options: &JsValue,
    ) -> Result<JsValue, JsError> {
        let options = Self::options_object(options)?;
        let calendar = self.calendar_name_option(dom, options)?;
        let digits = self.fractional_digits_option(dom, options)?;
        let show_offset =
            self.enumerated_option(dom, options, "offset", &["auto", "never"])? != Some("never");
        let mode = self.rounding_mode_option(dom, options, RoundingMode::Trunc)?;
        let smallest = self.unit_option(dom, options, "smallestUnit", false)?;
        let zone_name =
            self.enumerated_option(dom, options, "timeZoneName", &["auto", "never", "critical"])?;
        if smallest.is_some_and(|u| !u.is_time() || u == Unit::Hour) {
            return Err(self.range_error("invalid smallestUnit for ZonedDateTime.toString"));
        }
        let (precision, increment) = seconds_precision(smallest, digits);
        let rounded = ZonedDateTime {
            nanos: round_instant(zdt.nanos, increment, mode),
            zone: zdt.zone,
            calendar: zdt.calendar,
        };
        self.format_zoned(rounded, precision, calendar, show_offset, zone_name)
    }

    fn format_zoned(
        &mut self,
        zdt: ZonedDateTime,
        precision: Precision,
        calendar: CalendarDisplay,
        show_offset: bool,
        zone_name: Option<&str>,
    ) -> Result<JsValue, JsError> {
        let local = self.checked_local(zdt)?;
        let mut text = format!(
            "{}T{}",
            date_text(local.date),
            time_text(local.time, precision)
        );
        if show_offset {
            text.push_str(&offset_text(self.checked_offset(zdt)?, false));
        }
        if zone_name != Some("never") {
            let name = zdt
                .zone
                .name()
                .ok_or_else(|| self.range_error("invalid timezone identity"))?;
            text.push('[');
            if zone_name == Some("critical") {
                text.push('!');
            }
            text.push_str(&name);
            text.push(']');
        }
        text.push_str(&calendar::annotation(zdt.calendar, calendar));
        Ok(JsValue::String(text.into()))
    }

    fn zoned_with(
        &mut self,
        dom: &mut Dom,
        zdt: ZonedDateTime,
        item: &JsValue,
        options: &JsValue,
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(object) = item else {
            return Err(JsError::type_error("with requires an object"));
        };
        if self.temporal_host(*object).is_some() {
            return Err(JsError::type_error(
                "with requires a partial Temporal object",
            ));
        }
        let calendar = self.get_member(dom, *object, "calendar")?;
        if !matches!(calendar, JsValue::Undefined) {
            return Err(JsError::type_error("with does not accept a calendar"));
        }
        let zone = self.get_member(dom, *object, "timeZone")?;
        if !matches!(zone, JsValue::Undefined) {
            return Err(JsError::type_error("with does not accept a timeZone"));
        }
        let base = self.checked_local(zdt)?;
        let old_offset = self.checked_offset(zdt)?;
        let mut bag = self.read_zoned_fields(dom, *object, true, false, zdt.calendar)?;
        if !bag.any_field() {
            return Err(JsError::type_error("with requires at least one field"));
        }
        let fields = CalendarDate {
            iso: base.date,
            calendar: zdt.calendar,
        }
        .fields()
        .ok_or_else(|| self.range_error("calendar date unavailable"))?;
        let merged = &mut bag.date;
        if merged.date.day.is_none() {
            merged.date.day = Some(f64::from(fields.day));
        }
        if merged.date.year.is_none() && merged.era.is_none() && merged.era_year.is_none() {
            merged.date.year = Some(f64::from(fields.year));
        }
        if merged.date.month.is_none() && merged.date.month_code.is_none() {
            merged.date.month_code = Some(fields.month_code);
            if zdt.calendar == CalendarId::Iso {
                merged.date.month = Some(f64::from(fields.month));
            }
        }
        let base_fields = [
            f64::from(base.time.hour),
            f64::from(base.time.minute),
            f64::from(base.time.second),
            f64::from(base.time.millisecond),
            f64::from(base.time.microsecond),
            f64::from(base.time.nanosecond),
        ];
        let merged_time = std::array::from_fn(|i| Some(bag.time[i].unwrap_or(base_fields[i])));
        let opts = self.zoned_options(dom, options, OffsetOption::Prefer)?;
        let date = self
            .calendar_date_from_bag(zdt.calendar, &bag.date, opts.constrain)?
            .iso;
        let time = self.time_from_bag(&merged_time, opts.constrain)?;
        let nanos = self.checked_interpret(
            zdt.zone,
            IsoDateTime { date, time },
            OffsetBehavior::Option {
                nanos: bag.offset.unwrap_or(old_offset),
                match_minutes: false,
            },
            opts,
        )?;
        self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar)
    }

    /// Calendar portions of a duration advance local date first; clock
    /// portions then advance absolute time, so one day can differ from 24h.
    pub(super) fn zoned_add_record(
        &mut self,
        zdt: ZonedDateTime,
        duration: DurationRecord,
        constrain: bool,
    ) -> Result<i128, JsError> {
        let mut intermediate = zdt.nanos;
        if duration.years != 0.0
            || duration.months != 0.0
            || duration.weeks != 0.0
            || duration.days != 0.0
        {
            let local = self.checked_local(zdt)?;
            let date = calendar::add(
                CalendarDate {
                    iso: local.date,
                    calendar: zdt.calendar,
                },
                [
                    duration.years as i64,
                    duration.months as i64,
                    duration.weeks as i64,
                    duration.days as i64,
                ],
                constrain,
            )
            .ok_or_else(|| {
                self.range_error("calendar date addition is outside the representable range")
            })?
            .iso;
            let dt = IsoDateTime {
                date,
                time: local.time,
            };
            if !datetime_within_limits(dt) {
                return Err(self.range_error("date-time is outside range"));
            }
            intermediate = zdt
                .zone
                .resolve(dt, Disambiguation::Compatible)
                .ok_or_else(|| self.range_error("could not resolve result date-time"))?;
        }
        intermediate
            .checked_add(duration.time_nanos())
            .filter(|n| instant_within_limits(*n))
            .ok_or_else(|| self.range_error("zoned date-time addition is outside range"))
    }

    fn zoned_round(
        &mut self,
        dom: &mut Dom,
        zdt: ZonedDateTime,
        value: &JsValue,
    ) -> Result<JsValue, JsError> {
        let (increment, mode, smallest) = match value {
            JsValue::Undefined => return Err(JsError::type_error("round requires an argument")),
            JsValue::String(text) => (1, RoundingMode::HalfExpand, Unit::parse(&text.to_lossy())),
            _ => {
                let options = Self::options_object(value)?;
                let increment = self.rounding_increment_option(dom, options)?;
                let mode = self.rounding_mode_option(dom, options, RoundingMode::HalfExpand)?;
                let smallest = self.unit_option(dom, options, "smallestUnit", false)?;
                (increment, mode, smallest)
            }
        };
        let Some(unit) = smallest else {
            return Err(self.range_error("round requires a valid smallestUnit"));
        };
        if !(unit.is_time() || unit == Unit::Day) || !increment_is_valid(unit, increment) {
            return Err(self.range_error("invalid ZonedDateTime rounding unit or increment"));
        }
        if unit == Unit::Nanosecond && increment == 1 {
            return self.calendar_zoned_value(zdt.nanos, zdt.zone, zdt.calendar);
        }
        let local = self.checked_local(zdt)?;
        let nanos = if unit == Unit::Day {
            if increment != 1 {
                return Err(self.range_error("day rounding increment must be one"));
            }
            let start = zdt
                .zone
                .start_of_day(local.date)
                .ok_or_else(|| self.range_error("cannot determine start of day"))?;
            let end = zdt
                .zone
                .start_of_day(add_days(local.date, 1))
                .ok_or_else(|| self.range_error("cannot determine end of day"))?;
            if end <= start || zdt.nanos < start {
                return Err(self.range_error("invalid day bounds"));
            }
            // A backward transition across midnight can make this local
            // date occur again after the next date's first start. Day
            // rounding nevertheless selects one of the first starts, not
            // a later repeated midnight (TC39 Temporal issue #3312).
            let progress = zdt.nanos.min(end - 1) - start;
            start + round_to_increment(progress, end - start, mode)
        } else {
            let nanos_per_unit = unit
                .nanos()
                .ok_or_else(|| self.range_error("invalid rounding unit"))?;
            let rounded =
                round_to_increment(time_nanos(local.time), increment * nanos_per_unit, mode);
            let dt = datetime_from_epoch_nanos(
                datetime_epoch_nanos(IsoDateTime {
                    date: local.date,
                    time: MIDNIGHT,
                }) + rounded,
            );
            let original_offset = self.checked_offset(zdt)?;
            self.checked_interpret(
                zdt.zone,
                dt,
                OffsetBehavior::Option {
                    nanos: original_offset,
                    match_minutes: false,
                },
                ZonedOptions {
                    disambiguation: Disambiguation::Compatible,
                    offset: OffsetOption::Prefer,
                    constrain: true,
                },
            )?
        };
        self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar)
    }

    /// Compute a difference with ISO dates first and the exact time remainder.
    /// The intermediate date can need up to two corrections around an
    /// offset change; never blindly divide elapsed nanoseconds by 86400.
    pub(super) fn zoned_difference_exact(
        &mut self,
        start: ZonedDateTime,
        end: i128,
        largest: Unit,
    ) -> Result<DurationRecord, JsError> {
        if start.nanos == end {
            return Ok(DurationRecord::default());
        }
        let from = self.checked_local(start)?;
        let to = self.checked_local(ZonedDateTime {
            nanos: end,
            zone: start.zone,
            calendar: start.calendar,
        })?;
        let mut ns = end - start.nanos;
        let mut date_parts = [0; 4];
        if largest <= Unit::Day && from.date != to.date {
            let sign = if end < start.nanos { 1 } else { -1 };
            let mut correction = i64::from(
                (time_nanos(to.time) - time_nanos(from.time)).signum() == i128::from(sign),
            );
            let max = if sign == -1 { 2 } else { 1 };
            let mut found = None;
            while correction <= max {
                let date = add_days(to.date, correction * sign);
                let candidate = start
                    .zone
                    .resolve(
                        IsoDateTime {
                            date,
                            time: from.time,
                        },
                        Disambiguation::Compatible,
                    )
                    .ok_or_else(|| {
                        self.range_error("zoned difference intermediate date invalid")
                    })?;
                let remainder = end - candidate;
                if remainder.signum() != i128::from(sign) {
                    found = Some((date, remainder));
                    break;
                }
                correction += 1;
            }
            let (date, remainder) =
                found.ok_or_else(|| self.range_error("zoned difference cannot balance dates"))?;
            ns = remainder;
            date_parts = calendar::difference(
                CalendarDate {
                    iso: from.date,
                    calendar: start.calendar,
                },
                CalendarDate {
                    iso: date,
                    calendar: start.calendar,
                },
                largest,
            )
            .ok_or_else(|| self.range_error("calendar difference outside range"))?;
        }
        let time = balance_time(ns, largest.max(Unit::Hour));
        Ok(DurationRecord::from_array([
            date_parts[0] as f64,
            date_parts[1] as f64,
            date_parts[2] as f64,
            date_parts[3] as f64,
            time[1] as f64,
            time[2] as f64,
            time[3] as f64,
            time[4] as f64,
            time[5] as f64,
            time[6] as f64,
        ]))
    }

    /// Round a date-unit difference against actual candidate instants, not
    /// a fixed seconds-per-day/month approximation. The nudge window's
    /// length can vary at DST, month-end, or a skipped date.
    fn round_zoned_calendar_difference(
        &mut self,
        start: ZonedDateTime,
        end: i128,
        raw: DurationRecord,
        settings: DifferenceSettings,
    ) -> Result<DurationRecord, JsError> {
        if start.nanos == end {
            return Ok(DurationRecord::default());
        }
        let sign = (end - start.nanos).signum();
        let index = match settings.smallest {
            Unit::Year => 0,
            Unit::Month => 1,
            Unit::Week => 2,
            Unit::Day => 3,
            _ => return Err(self.range_error("invalid calendar rounding unit")),
        };
        let mut fields = raw.to_array();
        if settings.smallest == Unit::Week {
            fields[2] += (fields[3] / 7.0).trunc();
        }
        fields[index + 1..].fill(0.0);
        let mut count = (fields[index] as i128) / settings.increment * settings.increment;
        // Usually the exact calendar difference places the destination in
        // this window. A discontinuous timezone can shift its boundary one
        // calendar increment; recompute the actual endpoints if needed.
        for attempt in 0..2 {
            fields[index] = count as f64;
            let near = DurationRecord::from_array(fields);
            let near_epoch = self.zoned_add_record(start, near, true)?;
            fields[index] = (count + sign * settings.increment) as f64;
            let far = DurationRecord::from_array(fields);
            let far_epoch = self.zoned_add_record(start, far, true)?;
            let span = (far_epoch - near_epoch) * sign;
            let progress = (end - near_epoch) * sign;
            if span <= 0 {
                return Err(self.range_error("invalid calendar rounding interval"));
            }
            if progress < 0 || progress > span {
                if attempt == 0 {
                    count += if progress < 0 { -sign } else { sign } * settings.increment;
                    continue;
                }
                return Err(self.range_error("destination outside calendar rounding interval"));
            }
            let mode = if sign < 0 {
                settings.mode.negated()
            } else {
                settings.mode
            };
            let round_far = if progress == 0 {
                false
            } else if progress == span {
                true
            } else {
                match mode {
                    RoundingMode::Ceil | RoundingMode::Expand => true,
                    RoundingMode::Floor | RoundingMode::Trunc => false,
                    _ => match (progress * 2).cmp(&span) {
                        std::cmp::Ordering::Less => false,
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Equal => match mode {
                            RoundingMode::HalfCeil | RoundingMode::HalfExpand => true,
                            RoundingMode::HalfFloor | RoundingMode::HalfTrunc => false,
                            RoundingMode::HalfEven => {
                                (count / settings.increment).rem_euclid(2) != 0
                            }
                            _ => unreachable!(),
                        },
                    },
                }
            };
            if !round_far {
                return Ok(near);
            }
            // Weeks remain calendar weeks even when a month boundary is
            // crossed. Other date units can bubble up into larger units.
            if settings.smallest == Unit::Week || settings.smallest == settings.largest {
                return Ok(far);
            }
            let balanced = self.zoned_difference_exact(start, far_epoch, settings.largest)?;
            return Ok(balanced);
        }
        Err(self.range_error("could not construct calendar rounding interval"))
    }

    /// A rounded instant difference with already validated Temporal units.
    pub(super) fn zoned_difference_record(
        &mut self,
        zdt: ZonedDateTime,
        end: i128,
        settings: DifferenceSettings,
    ) -> Result<DurationRecord, JsError> {
        let duration = if settings.largest.is_time() {
            let unit = settings
                .smallest
                .nanos()
                .ok_or_else(|| self.range_error("invalid time unit"))?;
            let ns = round_to_increment(end - zdt.nanos, unit * settings.increment, settings.mode);
            let parts = balance_time(ns, settings.largest);
            DurationRecord::from_array([
                0.,
                0.,
                0.,
                0.,
                parts[1] as f64,
                parts[2] as f64,
                parts[3] as f64,
                parts[4] as f64,
                parts[5] as f64,
                parts[6] as f64,
            ])
        } else {
            let raw = self.zoned_difference_exact(zdt, end, settings.largest)?;
            if settings.smallest == Unit::Nanosecond && settings.increment == 1 {
                raw
            } else if settings.smallest.is_time() {
                let unit = settings
                    .smallest
                    .nanos()
                    .ok_or_else(|| self.range_error("invalid time unit"))?;
                let quantum = unit * settings.increment;
                let rounded = round_to_increment(raw.time_nanos(), quantum, settings.mode);
                let anchor = end - raw.time_nanos();
                let sign = (end - zdt.nanos).signum();
                let endpoint = if sign == 0 {
                    anchor
                } else {
                    // Nudge to the next actual zoned day, not a fixed 24h
                    // span. If rounding crosses it, round the remaining
                    // clock time again to the requested increment.
                    let anchor_zdt = ZonedDateTime {
                        nanos: anchor,
                        ..zdt
                    };
                    let day = DurationRecord {
                        days: sign as f64,
                        ..DurationRecord::default()
                    };
                    let next = self.zoned_add_record(anchor_zdt, day, true)?;
                    let span = next - anchor;
                    if span * sign > 0 && rounded * sign >= span * sign {
                        next + round_to_increment(rounded - span, quantum, settings.mode)
                    } else {
                        anchor + rounded
                    }
                };
                self.zoned_difference_exact(zdt, endpoint, settings.largest)?
            } else {
                self.round_zoned_calendar_difference(zdt, end, raw, settings)?
            }
        };
        Ok(duration)
    }

    fn zoned_difference(
        &mut self,
        dom: &mut Dom,
        zdt: ZonedDateTime,
        item: &JsValue,
        options: &JsValue,
        since: bool,
    ) -> Result<JsValue, JsError> {
        let other = self.to_temporal_zoned_datetime(dom, item, &JsValue::Undefined)?;
        if zdt.calendar != other.calendar {
            return Err(self.range_error("calendar identifiers differ"));
        }
        let options = Self::options_object(options)?;
        let settings = self.difference_settings(
            dom,
            options,
            since,
            UnitGroup::DateTime,
            Unit::Nanosecond,
            Unit::Hour,
        )?;
        if settings.largest <= Unit::Day && !zdt.zone.equivalent(other.zone) {
            return Err(self.range_error("date-unit difference requires equal time zones"));
        }
        let mut duration = self.zoned_difference_record(zdt, other.nanos, settings)?;
        if since {
            duration = duration.negated();
        }
        self.temporal_instance(TemporalKind::Duration, TemporalValue::Duration(duration))
    }

    pub(super) fn zoned_date_time_native(
        &mut self,
        dom: &mut Dom,
        method: TemporalMethod,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        use TemporalMethod as M;
        let first = argument(arguments, 0);
        let second = argument(arguments, 1);
        match method {
            M::From => {
                let value = self.to_temporal_zoned_datetime(dom, &first, &second)?;
                return self.calendar_zoned_value(value.nanos, value.zone, value.calendar);
            }
            M::Compare => {
                let a = self.to_temporal_zoned_datetime(dom, &first, &JsValue::Undefined)?;
                let b = self.to_temporal_zoned_datetime(dom, &second, &JsValue::Undefined)?;
                return Ok(JsValue::Number(match a.nanos.cmp(&b.nanos) {
                    std::cmp::Ordering::Less => -1.0,
                    std::cmp::Ordering::Equal => 0.0,
                    std::cmp::Ordering::Greater => 1.0,
                }));
            }
            _ => {}
        }
        let zdt = self.zoned_of(receiver)?;
        match method {
            M::Equals => {
                let other = self.to_temporal_zoned_datetime(dom, &first, &JsValue::Undefined)?;
                Ok(JsValue::Boolean(
                    zdt.nanos == other.nanos
                        && zdt.zone.equivalent(other.zone)
                        && zdt.calendar == other.calendar,
                ))
            }
            M::WithTimeZone => {
                let zone = self.to_temporal_zone(&first)?;
                self.calendar_zoned_value(zdt.nanos, zone, zdt.calendar)
            }
            M::WithCalendar => {
                if matches!(first, JsValue::Undefined) {
                    return Err(JsError::type_error("calendar is required"));
                }
                let calendar = self.temporal_calendar_identifier(&first)?;
                self.calendar_zoned_value(zdt.nanos, zdt.zone, calendar)
            }
            M::With => self.zoned_with(dom, zdt, &first, &second),
            M::WithPlainTime => {
                let local = self.checked_local(zdt)?;
                let nanos = if matches!(first, JsValue::Undefined) {
                    zdt.zone.start_of_day(local.date)
                } else {
                    let time = self.to_temporal_plain_time(dom, &first, &JsValue::Undefined)?;
                    zdt.zone.resolve(
                        IsoDateTime {
                            date: local.date,
                            time,
                        },
                        Disambiguation::Compatible,
                    )
                }
                .ok_or_else(|| self.range_error("cannot resolve wall time"))?;
                self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar)
            }
            M::StartOfDay => {
                let local = self.checked_local(zdt)?;
                let nanos = zdt
                    .zone
                    .start_of_day(local.date)
                    .ok_or_else(|| self.range_error("cannot find start of day"))?;
                self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar)
            }
            M::GetTimeZoneTransition => {
                let direction = if let JsValue::String(text) = &first {
                    match text.to_lossy().as_str() {
                        "next" => true,
                        "previous" => false,
                        _ => return Err(self.range_error("invalid transition direction")),
                    }
                } else {
                    if matches!(first, JsValue::Undefined) {
                        return Err(JsError::type_error("transition direction is required"));
                    }
                    let opts = Self::options_object(&first)?;
                    match self.enumerated_option(dom, opts, "direction", &["next", "previous"])? {
                        Some("next") => true,
                        Some("previous") => false,
                        _ => return Err(self.range_error("transition direction is required")),
                    }
                };
                match zdt
                    .zone
                    .transition(zdt.nanos, direction)
                    .filter(|n| instant_within_limits(*n))
                {
                    Some(nanos) => self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar),
                    None => Ok(JsValue::Null),
                }
            }
            M::Add | M::Subtract => {
                let mut duration = self.to_temporal_duration(dom, &first)?;
                if method == M::Subtract {
                    duration = duration.negated();
                }
                let constrain = self.overflow_option(dom, Self::options_object(&second)?)?;
                let nanos = self.zoned_add_record(zdt, duration, constrain)?;
                self.calendar_zoned_value(nanos, zdt.zone, zdt.calendar)
            }
            M::Round => self.zoned_round(dom, zdt, &first),
            M::Until | M::Since => {
                self.zoned_difference(dom, zdt, &first, &second, method == M::Since)
            }
            M::ToString => self.zoned_text(dom, zdt, &first),
            M::ToLocaleString => self.intl_zoned_to_locale_string(
                dom,
                zdt.nanos,
                zdt.calendar,
                zdt.zone.into(),
                arguments,
            ),
            M::ToJSON => self.format_zoned(zdt, Precision::Auto, CalendarDisplay::Auto, true, None),
            M::ValueOf => Err(JsError::type_error(
                "use Temporal.ZonedDateTime.compare or equals instead of valueOf",
            )),
            M::ToInstant => self.instant_value(zdt.nanos),
            M::ToPlainDate => {
                let local = self.checked_local(zdt)?;
                self.calendar_date_value(CalendarDate {
                    iso: local.date,
                    calendar: zdt.calendar,
                })
            }
            M::ToPlainTime => {
                let local = self.checked_local(zdt)?;
                self.temporal_instance(
                    TemporalKind::PlainTime,
                    TemporalValue::PlainTime(local.time),
                )
            }
            M::ToPlainDateTime => {
                let local = self.checked_local(zdt)?;
                self.calendar_date_time_value(CalendarDateTime::from_iso(local, zdt.calendar))
            }
            other => self.zoned_getter(zdt, other),
        }
    }
}

pub(super) const SURFACE: Surface = Surface {
    constructor_length: Some(2),
    statics: &[
        member("from", TemporalMethod::From, 1),
        member("compare", TemporalMethod::Compare, 2),
    ],
    methods: &[
        member("with", TemporalMethod::With, 1),
        member("withPlainTime", TemporalMethod::WithPlainTime, 0),
        member("withTimeZone", TemporalMethod::WithTimeZone, 1),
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
        member("startOfDay", TemporalMethod::StartOfDay, 0),
        member(
            "getTimeZoneTransition",
            TemporalMethod::GetTimeZoneTransition,
            1,
        ),
        member("toInstant", TemporalMethod::ToInstant, 0),
        member("toPlainDate", TemporalMethod::ToPlainDate, 0),
        member("toPlainTime", TemporalMethod::ToPlainTime, 0),
        member("toPlainDateTime", TemporalMethod::ToPlainDateTime, 0),
    ],
    getters: &[
        ("calendarId", TemporalMethod::CalendarId),
        ("timeZoneId", TemporalMethod::TimeZoneId),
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
        ("epochMilliseconds", TemporalMethod::EpochMilliseconds),
        ("epochNanoseconds", TemporalMethod::EpochNanoseconds),
        ("dayOfWeek", TemporalMethod::DayOfWeek),
        ("dayOfYear", TemporalMethod::DayOfYear),
        ("weekOfYear", TemporalMethod::WeekOfYear),
        ("yearOfWeek", TemporalMethod::YearOfWeek),
        ("hoursInDay", TemporalMethod::HoursInDay),
        ("daysInWeek", TemporalMethod::DaysInWeek),
        ("daysInMonth", TemporalMethod::DaysInMonth),
        ("daysInYear", TemporalMethod::DaysInYear),
        ("monthsInYear", TemporalMethod::MonthsInYear),
        ("inLeapYear", TemporalMethod::InLeapYear),
        ("offsetNanoseconds", TemporalMethod::OffsetNanoseconds),
        ("offset", TemporalMethod::Offset),
    ],
};
