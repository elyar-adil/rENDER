//! `Temporal.Duration`: the ten-field record, its validity, balancing,
//! rounding and totals, and the class's constructor, statics and methods.

use super::calendar::{self, CalendarDate, CalendarId};
use super::format::{Precision, duration_text};
use super::iso::{NANOS_PER_DAY, date_from_epoch_days, epoch_days};
use super::options::DifferenceSettings;
use super::parse::{Component, ParsedDuration, parse_duration};
use super::rounding::{RoundingMode, Unit, increment_is_valid, round_to_increment};
use super::zoned_date_time::ZonedDateTime;
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::value::ObjectHost;
use render_dom::Dom;

/// The actual relative date or timezone-bearing instant of a duration.
#[derive(Clone, Copy)]
pub(super) enum RelativeTo {
    Plain(CalendarDate),
    Zoned(ZonedDateTime),
}
/// The ten fields of a Duration, in the order `years` through `nanoseconds`.
/// Each is an integer, held as a Number so that the getters return it as is.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub(crate) struct DurationRecord {
    pub(crate) years: f64,
    pub(crate) months: f64,
    pub(crate) weeks: f64,
    pub(crate) days: f64,
    pub(crate) hours: f64,
    pub(crate) minutes: f64,
    pub(crate) seconds: f64,
    pub(crate) milliseconds: f64,
    pub(crate) microseconds: f64,
    pub(crate) nanoseconds: f64,
}

/// The fields as exact integers, in the same order as the record.
type Exact = [i128; 10];

const TWO_POW_32: f64 = 4_294_967_296.0;

/// The length in nanoseconds of the unit each field index stands for. The
/// first three indices are calendar units and have no fixed length.
const FIELD_NANOS: Exact = [
    0,
    0,
    0,
    NANOS_PER_DAY,
    3_600_000_000_000,
    60_000_000_000,
    1_000_000_000,
    1_000_000,
    1_000,
    1,
];

/// The record fields in the order `Duration.from` reads a property bag,
/// with each field's index in [`DurationRecord`].
const DURATION_FIELDS_IN_READ_ORDER: [(&str, usize); 10] = [
    ("days", 3),
    ("hours", 4),
    ("microseconds", 8),
    ("milliseconds", 7),
    ("minutes", 5),
    ("months", 1),
    ("nanoseconds", 9),
    ("seconds", 6),
    ("weeks", 2),
    ("years", 0),
];

const NEEDS_RELATIVE_TO: &str =
    "a relativeTo is required for years, months, weeks or calendar rounding";
const OUT_OF_RANGE: &str = "duration fields are out of range";

impl DurationRecord {
    /// The record whose fields are the given Number values, in field order.
    pub(super) fn from_array(values: [f64; 10]) -> Self {
        Self {
            years: values[0],
            months: values[1],
            weeks: values[2],
            days: values[3],
            hours: values[4],
            minutes: values[5],
            seconds: values[6],
            milliseconds: values[7],
            microseconds: values[8],
            nanoseconds: values[9],
        }
    }

    /// The fields in field order, as Numbers.
    pub(super) fn to_array(self) -> [f64; 10] {
        [
            self.years,
            self.months,
            self.weeks,
            self.days,
            self.hours,
            self.minutes,
            self.seconds,
            self.milliseconds,
            self.microseconds,
            self.nanoseconds,
        ]
    }

    /// The fields as exact integers. Only a valid record reaches here, so
    /// every field is an integer of magnitude below 10^30.
    pub(crate) fn exact(&self) -> Exact {
        self.to_array().map(|value| value as i128)
    }

    /// The sign of the record: -1, 0 or 1. A valid record has one sign.
    pub(crate) fn sign(&self) -> i128 {
        self.to_array()
            .iter()
            .find(|value| **value != 0.0)
            .map_or(0, |value| if *value < 0.0 { -1 } else { 1 })
    }

    /// The time part, hours through nanoseconds, in nanoseconds.
    pub(crate) fn time_nanos(&self) -> i128 {
        let exact = self.exact();
        (4..10).map(|index| exact[index] * FIELD_NANOS[index]).sum()
    }

    /// The largest unit with a non-zero field, or `Nanosecond` for zero.
    pub(crate) fn largest_unit(&self) -> Unit {
        let units = [
            Unit::Year,
            Unit::Month,
            Unit::Week,
            Unit::Day,
            Unit::Hour,
            Unit::Minute,
            Unit::Second,
            Unit::Millisecond,
            Unit::Microsecond,
        ];
        units
            .into_iter()
            .zip(self.to_array())
            .find(|(_, value)| *value != 0.0)
            .map_or(Unit::Nanosecond, |(unit, _)| unit)
    }

    /// The record with each field negated. `0 - x` keeps zero as `+0`.
    pub(crate) fn negated(&self) -> Self {
        Self::from_array(self.to_array().map(|value| 0.0 - value))
    }

    fn absolute(&self) -> Self {
        Self::from_array(self.to_array().map(f64::abs))
    }
}

/// `IsValidDuration`: finite fields of one sign, with years, months and weeks
/// under 2^32 and a total under 2^53 seconds.
pub(crate) fn is_valid(fields: &[f64; 10]) -> bool {
    if fields.iter().any(|value| !value.is_finite()) {
        return false;
    }
    let positive = fields.iter().any(|value| *value > 0.0);
    let negative = fields.iter().any(|value| *value < 0.0);
    if positive && negative {
        return false;
    }
    if fields[..3].iter().any(|value| value.abs() >= TWO_POW_32) {
        return false;
    }
    if fields.iter().any(|value| value.abs() >= 1e30) {
        return false;
    }
    let exact = fields.map(|value| value as i128);
    let mut total: i128 = 0;
    for index in 3..10 {
        let Some(product) = exact[index].checked_mul(FIELD_NANOS[index]) else {
            return false;
        };
        let Some(sum) = total.checked_add(product) else {
            return false;
        };
        total = sum;
    }
    total.abs() < (1_i128 << 53) * 1_000_000_000
}

/// Balances a time total in nanoseconds into the units from `largest` down,
/// returned as `[days, hours, minutes, seconds, ms, us, ns]`. Days appear only
/// when `largest` is a day or larger, and the sign of `total` is kept.
pub(crate) fn balance_time(total: i128, largest: Unit) -> [i128; 7] {
    let chain = [
        Unit::Day,
        Unit::Hour,
        Unit::Minute,
        Unit::Second,
        Unit::Millisecond,
        Unit::Microsecond,
        Unit::Nanosecond,
    ];
    let start = chain.iter().position(|unit| *unit >= largest).unwrap_or(0);
    let sign = if total < 0 { -1 } else { 1 };
    let mut rest = total.abs();
    let mut parts = [0_i128; 7];
    for (index, unit) in chain.iter().enumerate().skip(start) {
        let size = unit.nanos().unwrap_or(1);
        parts[index] = sign * (rest / size);
        rest %= size;
    }
    parts
}

/// The exact fields multiplied by `sign`, as the Number fields of a record.
fn exact_sign_apply(sign: i128, exact: Exact) -> [f64; 10] {
    exact.map(|value| (sign * value) as f64)
}

/// `numerator / denominator` as the nearest Number to the exact quotient.
fn ratio(numerator: i128, denominator: i128) -> f64 {
    if numerator == 0 || denominator == 0 {
        return numerator as f64 / denominator as f64;
    }
    let sign = if (numerator < 0) == (denominator < 0) {
        1.0
    } else {
        -1.0
    };
    let n = numerator.unsigned_abs();
    let d = denominator.unsigned_abs();
    let mut exponent = n.ilog2() as i32 - d.ilog2() as i32;
    // Scale the rational to [1, 2) with exact integers.
    if if exponent >= 0 {
        n < d << exponent
    } else {
        n << -exponent < d
    } {
        exponent -= 1;
    }
    let (n, d) = if exponent >= 0 {
        (n, d << exponent)
    } else {
        (n << -exponent, d)
    };
    let mut remainder = n - d;
    let mut significand = 1_u64;
    for _ in 0..52 {
        significand <<= 1;
        if remainder >= d - remainder {
            remainder -= d - remainder;
            significand |= 1;
        } else {
            remainder *= 2;
        }
    }
    if remainder > d - remainder || (remainder == d - remainder && significand & 1 != 0) {
        significand += 1;
    }
    sign * significand as f64 * 2.0_f64.powi(exponent - 52)
}

/// The sign of `one` against `two` as -1, 0 or 1.
fn order(one: i128, two: i128) -> i8 {
    match one.cmp(&two) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// `ValidateTemporalRoundingIncrement`, as a `RangeError` when it fails.
fn check_increment(runtime: &mut JsRuntime, unit: Unit, increment: i128) -> Result<(), JsError> {
    if unit == Unit::Day || increment_is_valid(unit, increment) {
        Ok(())
    } else {
        Err(runtime.range_error("roundingIncrement is not valid for this unit"))
    }
}

impl JsRuntime {
    /// The record of `receiver`, or a `TypeError` when it is not a Duration.
    fn duration_of(&self, receiver: ObjectId) -> Result<DurationRecord, JsError> {
        match self.temporal_host(receiver) {
            Some(TemporalValue::Duration(record)) => Ok(record),
            _ => Err(JsError::type_error("receiver is not a Temporal.Duration")),
        }
    }

    /// `CreateTemporalDuration` for a new instance: an invalid record is a
    /// `RangeError`.
    fn duration_value(&mut self, record: DurationRecord) -> Result<JsValue, JsError> {
        if !is_valid(&record.to_array()) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        self.temporal_instance(TemporalKind::Duration, TemporalValue::Duration(record))
    }

    pub(super) fn duration_construct(
        &mut self,
        dom: &mut Dom,
        new_target: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let mut values = [0.0_f64; 10];
        for (index, slot) in values.iter_mut().enumerate() {
            let value = argument(arguments, index);
            if !matches!(value, JsValue::Undefined) {
                *slot = self.to_integer_if_integral(dom, &value)? + 0.0;
            }
        }
        if !is_valid(&values) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let prototype = self.temporal_prototype_for(dom, TemporalKind::Duration, new_target)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.allocate_host(
            Some(prototype),
            ObjectHost::Temporal(Box::new(TemporalValue::Duration(
                DurationRecord::from_array(values),
            ))),
        )))
    }

    /// `ToTemporalDurationRecord`: a Duration, a duration string, or a
    /// property bag with at least one duration field.
    pub(in crate::runtime::builtins) fn to_temporal_duration(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
    ) -> Result<DurationRecord, JsError> {
        match item {
            JsValue::Object(object) => {
                if let Some(TemporalValue::Duration(record)) = self.temporal_host(*object) {
                    return Ok(record);
                }
                let mut values = [0.0_f64; 10];
                let mut any = false;
                for (name, index) in DURATION_FIELDS_IN_READ_ORDER {
                    let value = self.get_member(dom, *object, name)?;
                    if !matches!(value, JsValue::Undefined) {
                        any = true;
                        values[index] = self.to_integer_if_integral(dom, &value)? + 0.0;
                    }
                }
                if !any {
                    return Err(JsError::type_error(
                        "a duration-like object needs at least one duration field",
                    ));
                }
                if !is_valid(&values) {
                    return Err(self.range_error(OUT_OF_RANGE));
                }
                Ok(DurationRecord::from_array(values))
            }
            JsValue::String(text) => {
                let Some(parsed) = parse_duration(&(text).to_lossy()) else {
                    return Err(self.range_error("invalid duration string"));
                };
                self.duration_from_string(&parsed)
            }
            _ => Err(JsError::type_error(
                "expected a Duration, a duration string or a duration-like object",
            )),
        }
    }

    /// The record a parsed duration string names. A fraction on the last
    /// component carries into the smaller time fields exactly.
    fn duration_from_string(&mut self, parsed: &ParsedDuration) -> Result<DurationRecord, JsError> {
        let slots: [(usize, &Option<Component>); 7] = [
            (0, &parsed.years),
            (1, &parsed.months),
            (2, &parsed.weeks),
            (3, &parsed.days),
            (4, &parsed.hours),
            (5, &parsed.minutes),
            (6, &parsed.seconds),
        ];
        let mut exact: Exact = [0; 10];
        for (index, component) in slots {
            let Some(component) = component else { continue };
            exact[index] = component.whole;
            if component.fraction.is_empty() {
                continue;
            }
            // Only the time components may carry a fraction.
            if index < 4 {
                return Err(self.range_error("only a time component may have a fraction"));
            }
            let digits = u32::try_from(component.fraction.len()).unwrap_or(9);
            let digit_value: i128 = component.fraction.parse().unwrap_or(0);
            let mut rest = digit_value * FIELD_NANOS[index] / 10_i128.pow(digits);
            for slot in index + 1..10 {
                exact[slot] += rest / FIELD_NANOS[slot];
                rest %= FIELD_NANOS[slot];
            }
        }
        let sign: i128 = if parsed.negative { -1 } else { 1 };
        let fields = exact_sign_apply(sign, exact);
        if !is_valid(&fields) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        Ok(DurationRecord::from_array(fields))
    }

    /// `AddDuration` for `add` and `subtract`. Calendar fields need a
    /// relative date, which these methods do not take, so they are refused.
    fn add_durations(
        &mut self,
        first: DurationRecord,
        second: DurationRecord,
    ) -> Result<DurationRecord, JsError> {
        let has_calendar_units = |record: &DurationRecord| {
            record.years != 0.0 || record.months != 0.0 || record.weeks != 0.0
        };
        if has_calendar_units(&first) || has_calendar_units(&second) {
            return Err(self.range_error(NEEDS_RELATIVE_TO));
        }
        let largest = first.largest_unit().min(second.largest_unit());
        let total = (first.days as i128 + second.days as i128) * NANOS_PER_DAY
            + first.time_nanos()
            + second.time_nanos();
        let parts = balance_time(total, largest);
        let exact = [
            0, 0, 0, parts[0], parts[1], parts[2], parts[3], parts[4], parts[5], parts[6],
        ];
        let fields = exact.map(|value| value as f64);
        if !is_valid(&fields) {
            return Err(self.range_error("duration result is out of range"));
        }
        Ok(DurationRecord::from_array(fields))
    }

    /// Convert the actual relative date or zoned instant, preserving named
    /// timezone rules and exact offsets instead of discarding them.
    fn relative_to_option(
        &mut self,
        dom: &mut Dom,
        options: Option<ObjectId>,
    ) -> Result<Option<RelativeTo>, JsError> {
        let value = self.option_value(dom, options, "relativeTo")?;
        if matches!(value, JsValue::Undefined) {
            return Ok(None);
        }
        let relative = match &value {
            JsValue::String(text) => {
                let parsed = super::parse::parse_date_time(&text.to_lossy())
                    .ok_or_else(|| self.range_error("invalid relativeTo string"))?;
                if parsed.time_zone.is_some() {
                    RelativeTo::Zoned(self.to_temporal_zoned_datetime(
                        dom,
                        &value,
                        &JsValue::Undefined,
                    )?)
                } else {
                    if parsed.utc
                        || !super::iso::is_valid_date(
                            parsed.date.year,
                            i64::from(parsed.date.month),
                            i64::from(parsed.date.day),
                        )
                        || !super::iso::date_within_limits(parsed.date)
                    {
                        return Err(self.range_error("invalid relativeTo date"));
                    }
                    let calendar = match parsed.calendar.as_deref() {
                        None => CalendarId::Iso,
                        Some(id) => CalendarId::parse(id)
                            .ok_or_else(|| self.range_error("unsupported calendar identifier"))?,
                    };
                    RelativeTo::Plain(CalendarDate {
                        iso: parsed.date,
                        calendar,
                    })
                }
            }
            JsValue::Object(object) => match self.temporal_host(*object) {
                Some(TemporalValue::ZonedDateTime(zdt)) => RelativeTo::Zoned(zdt),
                None => self.relative_datetime_bag(dom, *object)?,
                _ => RelativeTo::Plain(self.to_relative_plain_date(dom, &value)?),
            },
            _ => return Err(JsError::type_error("relativeTo must be a string or object")),
        };
        Ok(Some(relative))
    }

    /// `RoundDuration` for a record already read: the rounding of `unit` to
    /// `increment`, balanced up to `largest`. The arithmetic is signed and
    /// measured from `relative_to`, so a negative record is rounded backwards
    /// from it, as the specification's `NudgeToCalendarUnit` does.
    pub(super) fn round_record(
        &mut self,
        record: DurationRecord,
        largest: Unit,
        unit: Unit,
        increment: i128,
        mode: RoundingMode,
        relative_to: Option<CalendarDate>,
    ) -> Result<DurationRecord, JsError> {
        let sign = record.sign();
        if sign == 0 {
            return Ok(DurationRecord::default());
        }
        let exact = record.exact();
        let time = record.time_nanos();
        let calendar_unit = matches!(unit, Unit::Year | Unit::Month | Unit::Week);
        let calendar_largest = matches!(largest, Unit::Year | Unit::Month);
        let calendar_present = exact[0] != 0 || exact[1] != 0 || exact[2] != 0;
        let Some(relative) = relative_to else {
            // Weeks are a calendar unit here too: without a relative date, only a
            // record whose largest unit is no larger than a day can be balanced.
            if calendar_unit || calendar_largest || calendar_present || largest == Unit::Week {
                return Err(self.range_error(NEEDS_RELATIVE_TO));
            }
            return self.round_fixed_record(record, largest, unit, increment, mode);
        };
        if calendar_unit {
            let fields = [exact[0], exact[1], exact[2], exact[3], time];
            return self.round_calendar_unit(
                relative,
                sign,
                fields,
                DifferenceSettings {
                    largest,
                    smallest: unit,
                    increment,
                    mode,
                },
            );
        }
        // A calendar part that the result does not keep is folded into days.
        let (folded_days, rest) = if largest.nanos().is_some() {
            let folded = calendar::add(
                relative,
                [exact[0] as i64, exact[1] as i64, exact[2] as i64, 0],
                true,
            )
            .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
            let extra = i128::from(epoch_days(folded.iso) - epoch_days(relative.iso));
            (exact[3] + extra, [0_i64; 3])
        } else {
            (
                exact[3],
                [exact[0] as i64, exact[1] as i64, exact[2] as i64],
            )
        };
        let unit_nanos = unit.nanos().unwrap_or(NANOS_PER_DAY);
        let rounded = round_to_increment(
            folded_days * NANOS_PER_DAY + time,
            unit_nanos * increment,
            mode,
        );
        let balance_from = if largest.nanos().is_some() {
            largest
        } else {
            Unit::Day
        };
        let parts = balance_time(rounded, balance_from);
        let total_days = parts[0];
        let mut result = [0_i128; 10];
        if calendar_largest || (largest == Unit::Week && calendar_present) {
            let end = calendar::add(
                relative,
                [rest[0], rest[1], rest[2], total_days as i64],
                true,
            )
            .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
            let [years, months, weeks, days] = calendar::difference(relative, end, largest)
                .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
            result[..4].copy_from_slice(&[
                i128::from(years),
                i128::from(months),
                i128::from(weeks),
                i128::from(days),
            ]);
        } else if largest == Unit::Week {
            let weeks = total_days / 7;
            result[2] = weeks;
            result[3] = total_days - weeks * 7;
        } else {
            result[3] = total_days;
        }
        result[4..].copy_from_slice(&parts[1..]);
        self.signed_record(1, result)
    }

    /// Rounds a record whose calendar fields are absent and whose largest
    /// unit is no larger than a week: a fixed-length rounding.
    fn round_fixed_record(
        &mut self,
        record: DurationRecord,
        largest: Unit,
        unit: Unit,
        increment: i128,
        mode: RoundingMode,
    ) -> Result<DurationRecord, JsError> {
        let value = record.exact()[3] * NANOS_PER_DAY + record.time_nanos();
        let unit_nanos = unit.nanos().unwrap_or(NANOS_PER_DAY);
        let rounded = round_to_increment(value, unit_nanos * increment, mode);
        let balance_from = if largest.nanos().is_some() {
            largest
        } else {
            Unit::Day
        };
        let parts = balance_time(rounded, balance_from);
        let mut result = [0_i128; 10];
        if largest == Unit::Week {
            result[2] = parts[0] / 7;
            result[3] = parts[0] % 7;
        } else {
            result[3] = parts[0];
        }
        result[4..].copy_from_slice(&parts[1..]);
        self.signed_record(1, result)
    }

    /// `NudgeToCalendarUnit` relative to actual civil anchors. Normalize the
    /// supplied duration to its requested largest unit before selecting the
    /// lower and upper adjacent calendar increments. Weeks are not bubbled
    /// into months: seven-day weeks and variable-length months are independent.
    fn round_calendar_unit(
        &mut self,
        relative: CalendarDate,
        sign: i128,
        supplied: [i128; 5],
        settings: DifferenceSettings,
    ) -> Result<DurationRecord, JsError> {
        let DifferenceSettings {
            largest,
            smallest: unit,
            increment,
            mode,
        } = settings;
        let [years, months, weeks, days, time] = supplied;
        let destination = calendar::add(
            relative,
            [years as i64, months as i64, weeks as i64, days as i64],
            true,
        )
        .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let end_ns = i128::from(epoch_days(destination.iso)) * NANOS_PER_DAY + time;
        let target_days = end_ns.div_euclid(NANOS_PER_DAY)
            + i128::from(sign < 0 && end_ns.rem_euclid(NANOS_PER_DAY) != 0);
        if !(-100_000_001..=100_000_000).contains(&target_days) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let target = CalendarDate {
            iso: date_from_epoch_days(target_days as i64),
            ..relative
        };
        let [years, months, mut weeks, days] = calendar::difference(relative, target, largest)
            .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        if unit == Unit::Week && largest < Unit::Week {
            weeks = days / 7;
        }
        let index = match unit {
            Unit::Year => 0,
            Unit::Month => 1,
            Unit::Week => 2,
            _ => return Err(self.range_error("invalid calendar rounding unit")),
        };
        let mut lower = [i128::from(years), i128::from(months), i128::from(weeks), 0];
        lower[index] = lower[index] / increment * increment;
        lower[index + 1..].fill(0);
        let mut upper = lower;
        upper[index] += sign * increment;
        let anchor =
            |parts: [i128; 4]| calendar::add(relative, parts.map(|part| part as i64), true);
        let low = anchor(lower).ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let high = anchor(upper).ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let a = sign * (end_ns - i128::from(epoch_days(low.iso)) * NANOS_PER_DAY);
        let b = sign * (i128::from(epoch_days(high.iso)) * NANOS_PER_DAY - end_ns);
        if a < 0 || b < 0 {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let choose_upper = if a == 0 {
            false
        } else {
            match mode {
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
            }
        };
        let selected = if choose_upper { upper } else { lower };
        let mut result = [0_i128; 10];
        if unit == Unit::Week {
            result[..4].copy_from_slice(&selected);
        } else {
            let destination = if choose_upper { high } else { low };
            let [years, months, weeks, days] = calendar::difference(relative, destination, largest)
                .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
            result[..4].copy_from_slice(&[years.into(), months.into(), weeks.into(), days.into()]);
        }
        self.signed_record(1, result)
    }

    /// The record for `result` with `sign` applied, checked for validity.
    fn signed_record(&mut self, sign: i128, result: Exact) -> Result<DurationRecord, JsError> {
        let fields = exact_sign_apply(sign, result);
        if !is_valid(&fields) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        Ok(DurationRecord::from_array(fields))
    }

    /// `Temporal.Duration.prototype.round`. `roundTo` is a unit string or an
    /// options object with `largestUnit`, `relativeTo`, `roundingIncrement`,
    /// `roundingMode` and `smallestUnit`, read in that order.
    fn duration_round(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let record = self.duration_of(receiver)?;
        let round_to = argument(arguments, 0);
        let (largest, largest_present, relative_to, increment, mode, smallest) = match &round_to {
            JsValue::Undefined => {
                return Err(JsError::type_error("round requires an options argument"));
            }
            JsValue::String(text) => {
                let Some(smallest) = Unit::parse(&(text).to_lossy()) else {
                    return Err(self.range_error("invalid smallestUnit"));
                };
                (
                    None,
                    false,
                    None,
                    1,
                    RoundingMode::HalfExpand,
                    Some(smallest),
                )
            }
            other => {
                let options = Self::options_object(other)?;
                let largest_value = self.option_value(dom, options, "largestUnit")?;
                let largest_present = !matches!(largest_value, JsValue::Undefined);
                let largest = if largest_present {
                    let name = self.to_string_checked(dom, &largest_value)?;
                    if name == "auto" {
                        None
                    } else {
                        Some(
                            Unit::parse(&name)
                                .ok_or_else(|| self.option_range_error("largestUnit", &name))?,
                        )
                    }
                } else {
                    None
                };
                let relative_to = self.relative_to_option(dom, options)?;
                let increment = self.rounding_increment_option(dom, options)?;
                let mode = self.rounding_mode_option(dom, options, RoundingMode::HalfExpand)?;
                let smallest = self.unit_option(dom, options, "smallestUnit", false)?;
                (
                    largest,
                    largest_present,
                    relative_to,
                    increment,
                    mode,
                    smallest,
                )
            }
        };
        if !largest_present && smallest.is_none() {
            return Err(self.range_error("round requires largestUnit or smallestUnit"));
        }
        let unit = smallest.unwrap_or(Unit::Nanosecond);
        check_increment(self, unit, increment)?;
        let largest = match largest {
            Some(largest) if largest > unit => {
                return Err(self.range_error("largestUnit must not be smaller than smallestUnit"));
            }
            Some(largest) => largest,
            None => record.largest_unit().min(unit),
        };
        // A calendar unit cannot be rounded to an increment while the result
        // balances up past it.
        if unit <= Unit::Day && increment != 1 && largest < unit {
            return Err(self.range_error(
                "cannot round to an increment of a calendar unit while balancing up",
            ));
        }
        if record.sign() != 0
            && matches!(relative_to, Some(RelativeTo::Plain(date)) if epoch_days(date.iso) == -100_000_001)
        {
            // The earliest PlainDate exists, but its midnight is outside
            // the PlainDateTime range required for nonzero relative rounding.
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let rounded = match relative_to {
            Some(RelativeTo::Zoned(zdt)) => {
                let end = self.zoned_add_record(zdt, record, true)?;
                // Duration.round requires the adjacent day boundary even
                // for zero, unlike ZonedDateTime.until's zero early return.
                if end == zdt.nanos
                    && largest <= Unit::Day
                    && unit.is_time()
                    && (unit != Unit::Nanosecond || increment != 1)
                {
                    let day = DurationRecord {
                        days: 1.0,
                        ..DurationRecord::default()
                    };
                    self.zoned_add_record(zdt, day, true)?;
                }
                self.zoned_difference_record(
                    zdt,
                    end,
                    DifferenceSettings {
                        largest,
                        smallest: unit,
                        increment,
                        mode,
                    },
                )?
            }
            relative => self.round_record(
                record,
                largest,
                unit,
                increment,
                mode,
                relative.map(|relative| match relative {
                    RelativeTo::Plain(date) => date,
                    RelativeTo::Zoned(_) => unreachable!(),
                }),
            )?,
        };
        self.duration_value(rounded)
    }

    /// `Temporal.Duration.prototype.total`: the number of `unit` in the
    /// duration. `totalOf` is a unit string or an options object with `unit`
    /// and `relativeTo`.
    fn duration_total(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let record = self.duration_of(receiver)?;
        let total_of = argument(arguments, 0);
        let (unit, relative_to) = match &total_of {
            JsValue::Undefined => {
                return Err(JsError::type_error("total requires an argument"));
            }
            JsValue::String(text) => (Unit::parse(&(text).to_lossy()), None),
            other => {
                let options = Self::options_object(other)?;
                let relative_to = self.relative_to_option(dom, options)?;
                let unit = self.unit_option(dom, options, "unit", false)?;
                (unit, relative_to)
            }
        };
        let Some(unit) = unit else {
            return Err(self.range_error("total requires a unit"));
        };
        if record.sign() != 0
            && matches!(relative_to, Some(RelativeTo::Plain(date)) if epoch_days(date.iso)==-100_000_001)
        {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let total = match relative_to {
            Some(RelativeTo::Zoned(zdt)) => self.zoned_duration_total(zdt, record, unit)?,
            relative => self.total_of(
                record,
                unit,
                relative.map(|relative| match relative {
                    RelativeTo::Plain(date) => date,
                    RelativeTo::Zoned(_) => unreachable!(),
                }),
            )?,
        };
        Ok(JsValue::Number(total))
    }

    /// The fractional count of a calendar unit is interpolated between
    /// actual successive timezone-aware date-add endpoints.
    fn zoned_duration_total(
        &mut self,
        zdt: ZonedDateTime,
        record: DurationRecord,
        unit: Unit,
    ) -> Result<f64, JsError> {
        let end = self.zoned_add_record(zdt, record, true)?;
        if unit.is_time() {
            return Ok(ratio(end - zdt.nanos, unit.nanos().unwrap_or(1)));
        }
        if end == zdt.nanos {
            // Zero can still need the adjacent real calendar-unit endpoint;
            // it must be representable even when the returned quotient is 0.
            let mut fields = [0.0; 10];
            fields[match unit {
                Unit::Year => 0,
                Unit::Month => 1,
                Unit::Week => 2,
                Unit::Day => 3,
                _ => unreachable!(),
            }] = 1.0;
            self.zoned_add_record(zdt, DurationRecord::from_array(fields), true)?;
            return Ok(0.0);
        }
        let sign = (end - zdt.nanos).signum();
        let raw = self.zoned_difference_exact(zdt, end, unit)?;
        let index = match unit {
            Unit::Year => 0,
            Unit::Month => 1,
            Unit::Week => 2,
            Unit::Day => 3,
            _ => return Err(self.range_error("invalid duration total unit")),
        };
        let mut fields = [0.0; 10];
        let whole = raw.to_array()[index] as i128;
        fields[index] = whole as f64;
        let near = self.zoned_add_record(zdt, DurationRecord::from_array(fields), true)?;
        fields[index] = (whole + sign) as f64;
        let far = self.zoned_add_record(zdt, DurationRecord::from_array(fields), true)?;
        let span = (far - near) * sign;
        if span <= 0 {
            return Err(self.range_error("invalid calendar interval"));
        }
        // Form one exact rational before rounding to a Number, to avoid
        // losing precision in the integral part plus fractional part.
        Ok(ratio(whole * span + (end - near), span))
    }

    /// The number of `unit` in `record`, signed. A calendar unit counts whole
    /// units from `relative_to` and takes the fraction of the next one, so the
    /// fraction is exact before the one rounding to a Number.
    fn total_of(
        &mut self,
        record: DurationRecord,
        unit: Unit,
        relative_to: Option<CalendarDate>,
    ) -> Result<f64, JsError> {
        let sign = record.sign();
        if sign == 0 {
            return Ok(0.0);
        }
        let exact = record.exact();
        let time = record.time_nanos();
        let (years, months, weeks, days) = (exact[0], exact[1], exact[2], exact[3]);
        let has_calendar_units = years != 0 || months != 0 || weeks != 0;
        let calendar_unit = matches!(unit, Unit::Year | Unit::Month | Unit::Week);
        if !has_calendar_units && !calendar_unit {
            let total = days * NANOS_PER_DAY + time;
            return Ok(ratio(total, unit.nanos().unwrap_or(NANOS_PER_DAY)));
        }
        let Some(relative) = relative_to else {
            return Err(self.range_error(NEEDS_RELATIVE_TO));
        };
        let destination = calendar::add(
            relative,
            [years as i64, months as i64, weeks as i64, days as i64],
            true,
        )
        .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let origin = i128::from(epoch_days(relative.iso)) * NANOS_PER_DAY;
        let destination_nanos = i128::from(epoch_days(destination.iso)) * NANOS_PER_DAY + time;
        let normalized = destination_nanos - origin;
        if normalized.abs() >= (1_i128 << 53) * 1_000_000_000 {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        if calendar_unit
            && !(-100_000_001..=100_000_000).contains(&destination_nanos.div_euclid(NANOS_PER_DAY))
        {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        if !matches!(unit, Unit::Year | Unit::Month) {
            let unit_nanos = unit.nanos().unwrap_or(7 * NANOS_PER_DAY);
            return Ok(ratio(destination_nanos - origin, unit_nanos));
        }
        // Count the calendar units in the actual interval, not the supplied
        // duration fields: P548D and P1Y183D have the same endpoint here.
        // Whole time days also contribute, even if the input contains no dates.
        let target_day = destination_nanos.div_euclid(NANOS_PER_DAY);
        if !(-100_000_001..=100_000_000).contains(&target_day) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        let target_date = CalendarDate {
            iso: date_from_epoch_days(
                i64::try_from(target_day).map_err(|_| self.range_error(OUT_OF_RANGE))?,
            ),
            ..relative
        };
        let [whole_years, whole_months, _, _] = calendar::difference(relative, target_date, unit)
            .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let step = i64::from(sign as i8);
        let mut whole = if unit == Unit::Year {
            whole_years
        } else {
            whole_months
        };
        let anchor = |count: i64| {
            let (years, months) = if unit == Unit::Year {
                (count, 0)
            } else {
                (0, count)
            };
            calendar::add(relative, [years, months, 0, 0], true)
                .map(|date| i128::from(epoch_days(date.iso)) * NANOS_PER_DAY)
        };
        let mut start = anchor(whole).ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        if i128::from(step) * (start - destination_nanos) > 0 {
            whole -= step;
            start = anchor(whole).ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        }
        if start == destination_nanos {
            return Ok(whole as f64);
        }
        let end = anchor(whole + step).ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
        let span = (end - start).abs();
        // Combine the integral and fractional calendar units before converting
        // to Number, avoiding double rounding and preserving exact half ties.
        Ok(ratio(
            i128::from(whole) * span + (destination_nanos - start),
            span,
        ))
    }

    /// `CompareDurations`: -1, 0 or 1. Durations with calendar fields are
    /// compared from `relative_to`, which they then require.
    fn compare_durations(
        &mut self,
        one: DurationRecord,
        two: DurationRecord,
        relative_to: Option<CalendarDate>,
    ) -> Result<i8, JsError> {
        let has_calendar_units = |record: &DurationRecord| {
            record.years != 0.0 || record.months != 0.0 || record.weeks != 0.0
        };
        if !has_calendar_units(&one) && !has_calendar_units(&two) {
            let first = one.days as i128 * NANOS_PER_DAY + one.time_nanos();
            let second = two.days as i128 * NANOS_PER_DAY + two.time_nanos();
            return Ok(order(first, second));
        }
        let Some(relative) = relative_to else {
            return Err(self.range_error(NEEDS_RELATIVE_TO));
        };
        let origin = i128::from(epoch_days(relative.iso)) * NANOS_PER_DAY;
        let mut ends = [0_i128; 2];
        for (slot, record) in ends.iter_mut().zip([one, two]) {
            let exact = record.exact();
            let date = calendar::add(
                relative,
                [
                    exact[0] as i64,
                    exact[1] as i64,
                    exact[2] as i64,
                    exact[3] as i64,
                ],
                true,
            )
            .ok_or_else(|| self.range_error(OUT_OF_RANGE))?;
            *slot = i128::from(epoch_days(date.iso)) * NANOS_PER_DAY + record.time_nanos() - origin;
            if slot.abs() >= (1_i128 << 53) * 1_000_000_000 {
                return Err(self.range_error(OUT_OF_RANGE));
            }
        }
        Ok(order(ends[0], ends[1]))
    }

    /// `with(durationLike)`: the record with each named field replaced.
    fn partial_duration(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        record: DurationRecord,
    ) -> Result<DurationRecord, JsError> {
        let JsValue::Object(object) = item else {
            return Err(JsError::type_error(
                "with() requires a duration-like object",
            ));
        };
        let mut values = record.to_array();
        let mut any = false;
        for (name, index) in DURATION_FIELDS_IN_READ_ORDER {
            let value = self.get_member(dom, *object, name)?;
            if !matches!(value, JsValue::Undefined) {
                any = true;
                values[index] = self.to_integer_if_integral(dom, &value)? + 0.0;
            }
        }
        if !any {
            return Err(JsError::type_error(
                "with() requires at least one duration field",
            ));
        }
        if !is_valid(&values) {
            return Err(self.range_error(OUT_OF_RANGE));
        }
        Ok(DurationRecord::from_array(values))
    }

    /// `toString` and `toJSON`. The options are read in the specified order:
    /// `fractionalSecondDigits`, `roundingMode`, `smallestUnit`. Rounding acts
    /// on the time part, which is then balanced up to hours.
    fn duration_to_string(
        &mut self,
        dom: &mut Dom,
        record: DurationRecord,
        options: &JsValue,
    ) -> Result<String, JsError> {
        let options = Self::options_object(options)?;
        let digits = self.fractional_digits_option(dom, options)?;
        let mode = self.rounding_mode_option(dom, options, RoundingMode::Trunc)?;
        let smallest = self.unit_option(dom, options, "smallestUnit", false)?;
        // `toString` takes a second or a finer unit only.
        let precision = match (smallest, digits) {
            (Some(Unit::Second), _) => Precision::Digits(0),
            (Some(Unit::Millisecond), _) => Precision::Digits(3),
            (Some(Unit::Microsecond), _) => Precision::Digits(6),
            (Some(Unit::Nanosecond), _) => Precision::Digits(9),
            (Some(_), _) => return Err(self.range_error("smallestUnit is not a time unit")),
            (None, Some(count)) => Precision::Digits(count),
            (None, None) => Precision::Auto,
        };
        let mut exact = record.exact();
        if let Precision::Digits(count) = precision {
            // Preserve the original largest unit (never balance a seconds-
            // only duration into minutes). Calendar-bearing durations can
            // carry into days, but never into variable-length months/years.
            let largest = record.largest_unit().max(Unit::Day).min(Unit::Second);
            let rounded =
                round_to_increment(record.time_nanos(), 10_i128.pow(9 - u32::from(count)), mode);
            let normalized = exact[3] * NANOS_PER_DAY + rounded;
            if normalized.abs() >= (1_i128 << 53) * 1_000_000_000 {
                return Err(self.range_error(OUT_OF_RANGE));
            }
            let parts = balance_time(normalized, largest);
            exact[3..].copy_from_slice(&parts);
        }
        let negative = exact.iter().any(|value| *value < 0);
        Ok(duration_text(
            exact.map(i128::unsigned_abs),
            negative,
            precision,
        ))
    }

    /// The Duration methods and statics, dispatched by name.
    pub(super) fn duration_native(
        &mut self,
        dom: &mut Dom,
        method: TemporalMethod,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let first = argument(arguments, 0);
        match method {
            TemporalMethod::From => {
                let record = self.to_temporal_duration(dom, &first)?;
                self.duration_value(record)
            }
            TemporalMethod::Compare => {
                let one = self.to_temporal_duration(dom, &first)?;
                let two = self.to_temporal_duration(dom, &argument(arguments, 1))?;
                let options = Self::options_object(&argument(arguments, 2))?;
                let relative_to = self.relative_to_option(dom, options)?;
                let order = if one == two {
                    0
                } else if let Some(RelativeTo::Zoned(zdt)) = relative_to {
                    if one.largest_unit().is_time() && two.largest_unit().is_time() {
                        order(one.time_nanos(), two.time_nanos())
                    } else {
                        let first = self.zoned_add_record(zdt, one, true)?;
                        let second = self.zoned_add_record(zdt, two, true)?;
                        order(first, second)
                    }
                } else {
                    self.compare_durations(
                        one,
                        two,
                        relative_to.map(|relative| match relative {
                            RelativeTo::Plain(date) => date,
                            RelativeTo::Zoned(_) => unreachable!(),
                        }),
                    )?
                };
                Ok(JsValue::Number(f64::from(order)))
            }
            TemporalMethod::Add | TemporalMethod::Subtract => {
                let record = self.duration_of(receiver)?;
                let mut other = self.to_temporal_duration(dom, &first)?;
                if method == TemporalMethod::Subtract {
                    other = other.negated();
                }
                let sum = self.add_durations(record, other)?;
                self.duration_value(sum)
            }
            TemporalMethod::Negated => {
                let record = self.duration_of(receiver)?;
                self.duration_value(record.negated())
            }
            TemporalMethod::Abs => {
                let record = self.duration_of(receiver)?;
                self.duration_value(record.absolute())
            }
            TemporalMethod::With => {
                let record = self.duration_of(receiver)?;
                let fields = self.partial_duration(dom, &first, record)?;
                self.duration_value(fields)
            }
            TemporalMethod::Round => self.duration_round(dom, receiver, arguments),
            TemporalMethod::Total => self.duration_total(dom, receiver, arguments),
            TemporalMethod::ToString => {
                let record = self.duration_of(receiver)?;
                let text = self.duration_to_string(dom, record, &first)?;
                Ok(JsValue::String((text).into()))
            }
            // `toJSON` and `toLocaleString` take no options, so none are read.
            TemporalMethod::ToJSON => {
                let record = self.duration_of(receiver)?;
                let text = self.duration_to_string(dom, record, &JsValue::Undefined)?;
                Ok(JsValue::String((text).into()))
            }
            TemporalMethod::ToLocaleString => {
                let record = self.duration_of(receiver)?;
                self.intl_duration_to_locale_string(dom, record, arguments)
            }
            TemporalMethod::ValueOf => Err(JsError::type_error(
                "Temporal.Duration cannot be converted to a primitive; use compare() or toString()",
            )),
            other => self.duration_getter(receiver, other),
        }
    }

    /// The Duration getters, which read one field or the sign.
    fn duration_getter(
        &mut self,
        receiver: ObjectId,
        method: TemporalMethod,
    ) -> Result<JsValue, JsError> {
        let record = self.duration_of(receiver)?;
        let value = match method {
            TemporalMethod::Years => record.years,
            TemporalMethod::Months => record.months,
            TemporalMethod::Weeks => record.weeks,
            TemporalMethod::Days => record.days,
            TemporalMethod::Hours => record.hours,
            TemporalMethod::Minutes => record.minutes,
            TemporalMethod::Seconds => record.seconds,
            TemporalMethod::Milliseconds => record.milliseconds,
            TemporalMethod::Microseconds => record.microseconds,
            TemporalMethod::Nanoseconds => record.nanoseconds,
            TemporalMethod::Sign => record.sign() as f64,
            TemporalMethod::Blank => return Ok(JsValue::Boolean(record.sign() == 0)),
            _ => return Err(JsError::type_error("unsupported Temporal.Duration member")),
        };
        Ok(JsValue::Number(value))
    }
}

/// The members of `Temporal.Duration` and its prototype.
pub(super) const SURFACE: Surface = Surface {
    constructor_length: Some(0),
    statics: &[
        member("from", TemporalMethod::From, 1),
        member("compare", TemporalMethod::Compare, 2),
    ],
    methods: &[
        member("with", TemporalMethod::With, 1),
        member("negated", TemporalMethod::Negated, 0),
        member("abs", TemporalMethod::Abs, 0),
        member("add", TemporalMethod::Add, 1),
        member("subtract", TemporalMethod::Subtract, 1),
        member("round", TemporalMethod::Round, 1),
        member("total", TemporalMethod::Total, 1),
        member("toString", TemporalMethod::ToString, 0),
        member("toJSON", TemporalMethod::ToJSON, 0),
        member("toLocaleString", TemporalMethod::ToLocaleString, 0),
        member("valueOf", TemporalMethod::ValueOf, 0),
    ],
    getters: &[
        ("years", TemporalMethod::Years),
        ("months", TemporalMethod::Months),
        ("weeks", TemporalMethod::Weeks),
        ("days", TemporalMethod::Days),
        ("hours", TemporalMethod::Hours),
        ("minutes", TemporalMethod::Minutes),
        ("seconds", TemporalMethod::Seconds),
        ("milliseconds", TemporalMethod::Milliseconds),
        ("microseconds", TemporalMethod::Microseconds),
        ("nanoseconds", TemporalMethod::Nanoseconds),
        ("sign", TemporalMethod::Sign),
        ("blank", TemporalMethod::Blank),
    ],
};
