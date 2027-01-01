//! Calendar-bearing Temporal.PlainMonthDay, storing an ISO reference date.
use super::calendar::{self, CalendarDate, CalendarId};
use super::format::date_text;
use super::iso::{date_within_limits, regulate_date};
use super::options::CalendarDisplay;
use super::plain_date::{CalendarBag, DateBag};
use super::{Surface, TemporalKind, TemporalMethod, TemporalValue, argument, member};
use crate::runtime::JsRuntime;
use crate::value::ObjectHost;
use crate::{JsError, JsValue, ObjectId};
use render_dom::Dom;

const DEFAULT_REFERENCE_YEAR: i32 = 1972;

impl JsRuntime {
    fn month_day_of(&self, receiver: ObjectId) -> Result<CalendarDate, JsError> {
        match self.temporal_host(receiver) {
            Some(TemporalValue::PlainMonthDay(date)) => Ok(date),
            _ => Err(JsError::type_error(
                "receiver is not a Temporal.PlainMonthDay",
            )),
        }
    }

    pub(super) fn month_day_value(&mut self, date: CalendarDate) -> Result<JsValue, JsError> {
        self.temporal_instance(
            TemporalKind::PlainMonthDay,
            TemporalValue::PlainMonthDay(date),
        )
    }

    fn to_temporal_month_day(
        &mut self,
        dom: &mut Dom,
        item: &JsValue,
        options: &JsValue,
    ) -> Result<CalendarDate, JsError> {
        match item {
            JsValue::Object(object) => {
                if let Some(value) = self.temporal_host(*object) {
                    let constrain = self.overflow_option(dom, Self::options_object(options)?)?;
                    let date = match value {
                        TemporalValue::PlainMonthDay(date) => return Ok(date),
                        TemporalValue::PlainDate(date) => date,
                        TemporalValue::PlainDateTime(dt) => CalendarDate {
                            iso: dt.date,
                            calendar: dt.calendar,
                        },
                        TemporalValue::ZonedDateTime(zoned) => zoned
                            .calendar_date()
                            .ok_or_else(|| self.range_error("invalid zoned date-time"))?,
                        _ => {
                            return Err(JsError::type_error("expected a Temporal date-like value"));
                        }
                    };
                    return calendar::month_day_reference(date, constrain)
                        .ok_or_else(|| self.range_error("month-day reference outside range"));
                }
                let calendar = self.get_member(dom, *object, "calendar")?;
                let calendar = self.temporal_calendar_identifier(&calendar)?;
                let bag = self.read_month_day_bag(dom, *object, calendar)?;
                let constrain = self.overflow_option(dom, Self::options_object(options)?)?;
                self.month_day_from_bag(calendar, bag, constrain)
            }
            JsValue::String(text) => {
                let text = text.to_lossy();
                let parsed = super::parse::parse_month_day(&text)
                    .ok_or_else(|| self.range_error("invalid ISO month-day string"))?;
                let calendar = match parsed.calendar.as_deref() {
                    None => CalendarId::Iso,
                    Some(id) => CalendarId::parse(id)
                        .ok_or_else(|| self.range_error("unsupported calendar"))?,
                };
                if parsed.utc
                    || (calendar != CalendarId::Iso
                        && super::parse::parse_date_time(&text).is_none())
                {
                    return Err(self.range_error("invalid month-day reference date"));
                }
                self.overflow_option(dom, Self::options_object(options)?)?;
                let year = if calendar == CalendarId::Iso {
                    DEFAULT_REFERENCE_YEAR
                } else {
                    parsed.date.year
                };
                let iso = regulate_date(
                    year,
                    i64::from(parsed.date.month),
                    i64::from(parsed.date.day),
                    false,
                )
                .ok_or_else(|| self.range_error("month-day string is out of range"))?;
                if calendar != CalendarId::Iso && !date_within_limits(iso) {
                    return Err(self.range_error("month-day string is out of range"));
                }
                calendar::month_day_reference(CalendarDate { iso, calendar }, true)
                    .ok_or_else(|| self.range_error("month-day reference outside range"))
            }
            _ => Err(JsError::type_error(
                "expected a Temporal.PlainMonthDay, object or ISO string",
            )),
        }
    }

    fn read_month_day_bag(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        calendar: CalendarId,
    ) -> Result<CalendarBag, JsError> {
        let day = self.read_integer_field(dom, object, "day")?;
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
                day,
                month,
                month_code,
                year,
            },
            era,
            era_year,
        })
    }

    fn month_day_from_bag(
        &mut self,
        calendar: CalendarId,
        mut bag: CalendarBag,
        constrain: bool,
    ) -> Result<CalendarDate, JsError> {
        if calendar == CalendarId::Iso {
            // The ISO year affects overflow (February length) only; the stored
            // reference year is 1972. Any finite year is equivalent in one
            // 400-year Gregorian leap cycle, including out-of-range years.
            let year = bag.date.year.unwrap_or(f64::from(DEFAULT_REFERENCE_YEAR));
            if !year.is_finite() {
                return Err(self.range_error("invalid ISO year"));
            }
            bag.date.year = Some(2000.0 + year.rem_euclid(400.0));
        }
        if bag.date.year.is_some() || bag.era.is_some() || bag.era_year.is_some() {
            let date = self.calendar_date_from_bag(calendar, &bag, constrain)?;
            return calendar::month_day_reference(date, constrain)
                .ok_or_else(|| self.range_error("month-day reference outside range"));
        }
        if bag.date.month.is_some() {
            return Err(JsError::type_error("a non-ISO ordinal month needs a year"));
        }
        let code = bag
            .date
            .month_code
            .ok_or_else(|| JsError::type_error("monthCode required"))?;
        let day = bag
            .date
            .day
            .ok_or_else(|| JsError::type_error("day required"))?;
        if !day.is_finite() || day < 1.0 || (!constrain && day > 255.0) {
            return Err(self.range_error("day outside range"));
        }
        let date = calendar::month_day_from_code(calendar, &code, day.min(255.0) as u8, constrain)
            .ok_or_else(|| self.range_error("month-day reference outside range"))?;
        Ok(date)
    }

    pub(super) fn plain_month_day_construct(
        &mut self,
        dom: &mut Dom,
        new_target: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let month = self.to_integer_with_truncation(dom, &argument(arguments, 0))?;
        let day = self.to_integer_with_truncation(dom, &argument(arguments, 1))?;
        let calendar = self.constructor_calendar_identifier(&argument(arguments, 2))?;
        let reference = match argument(arguments, 3) {
            JsValue::Undefined => f64::from(DEFAULT_REFERENCE_YEAR),
            value => self.to_integer_with_truncation(dom, &value)?,
        };
        if ![month, day, reference]
            .iter()
            .all(|v| (-1e6..=1e6).contains(v))
        {
            return Err(self.range_error("month-day fields are out of range"));
        }
        let iso = regulate_date(reference as i32, month as i64, day as i64, false)
            .filter(|date| date_within_limits(*date))
            .ok_or_else(|| self.range_error("month-day fields are out of range"))?;
        let prototype =
            self.temporal_prototype_for(dom, TemporalKind::PlainMonthDay, new_target)?;
        self.ensure_heap_capacity(1)?;
        Ok(JsValue::Object(self.realm.allocate_host(
            Some(prototype),
            ObjectHost::Temporal(Box::new(TemporalValue::PlainMonthDay(CalendarDate {
                iso,
                calendar,
            }))),
        )))
    }

    fn month_day_to_string(
        &mut self,
        dom: &mut Dom,
        date: CalendarDate,
        options: &JsValue,
    ) -> Result<String, JsError> {
        let options = Self::options_object(options)?;
        let display = self.calendar_name_option(dom, options)?;
        Ok(month_day_text(date, display))
    }

    pub(super) fn plain_month_day_native(
        &mut self,
        dom: &mut Dom,
        method: TemporalMethod,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let first = argument(arguments, 0);
        match method {
            TemporalMethod::From => {
                let date = self.to_temporal_month_day(dom, &first, &argument(arguments, 1))?;
                self.month_day_value(date)
            }
            TemporalMethod::With => {
                let date = self.month_day_of(receiver)?;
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
                let mut bag = self.read_month_day_bag(dom, object, date.calendar)?;
                if bag.date.day.is_none()
                    && bag.date.month.is_none()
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
                    .ok_or_else(|| self.range_error("calendar fields unavailable"))?;
                if bag.date.day.is_none() {
                    bag.date.day = Some(f64::from(fields.day));
                }
                if bag.date.month.is_none() && bag.date.month_code.is_none() {
                    bag.date.month_code = Some(fields.month_code);
                }
                let result = self.month_day_from_bag(date.calendar, bag, constrain)?;
                self.month_day_value(result)
            }
            TemporalMethod::Equals => {
                let date = self.month_day_of(receiver)?;
                let other = self.to_temporal_month_day(dom, &first, &JsValue::Undefined)?;
                Ok(JsValue::Boolean(date == other))
            }
            TemporalMethod::ToString => {
                let date = self.month_day_of(receiver)?;
                Ok(JsValue::String(
                    self.month_day_to_string(dom, date, &first)?.into(),
                ))
            }
            TemporalMethod::ToJSON => Ok(JsValue::String(
                month_day_text(self.month_day_of(receiver)?, CalendarDisplay::Auto).into(),
            )),
            TemporalMethod::ToLocaleString => {
                let date = self.month_day_of(receiver)?;
                self.intl_temporal_to_locale_string(
                    dom,
                    TemporalValue::PlainMonthDay(date),
                    arguments,
                )
            }
            TemporalMethod::ValueOf => Err(JsError::type_error(
                "Temporal.PlainMonthDay cannot be converted to a primitive",
            )),
            TemporalMethod::ToPlainDate => {
                let date = self.month_day_of(receiver)?;
                let JsValue::Object(object) = first else {
                    return Err(JsError::type_error(
                        "toPlainDate() requires an object with a year",
                    ));
                };
                let (era, era_year) = self.read_year_era(dom, object, date.calendar)?;
                let year = self.read_integer_field(dom, object, "year")?;
                let fields = date
                    .fields()
                    .ok_or_else(|| self.range_error("calendar fields unavailable"))?;
                let bag = CalendarBag {
                    date: DateBag {
                        year,
                        day: Some(f64::from(fields.day)),
                        month_code: Some(fields.month_code),
                        month: None,
                    },
                    era,
                    era_year,
                };
                let full = self.calendar_date_from_bag(date.calendar, &bag, true)?;
                self.calendar_date_value(full)
            }
            other => {
                let date = self.month_day_of(receiver)?;
                self.calendar_date_getter_value(date, other)
            }
        }
    }
}

fn month_day_text(date: CalendarDate, display: CalendarDisplay) -> String {
    if date.calendar == CalendarId::Iso
        && matches!(display, CalendarDisplay::Auto | CalendarDisplay::Never)
    {
        format!("{:02}-{:02}", date.iso.month, date.iso.day)
    } else {
        format!(
            "{}{}",
            date_text(date.iso),
            calendar::annotation(date.calendar, display)
        )
    }
}

/// The members of `Temporal.PlainMonthDay` and its prototype.
pub(super) const SURFACE: Surface = Surface {
    constructor_length: Some(2),
    statics: &[member("from", TemporalMethod::From, 1)],
    methods: &[
        member("with", TemporalMethod::With, 1),
        member("equals", TemporalMethod::Equals, 1),
        member("toString", TemporalMethod::ToString, 0),
        member("toJSON", TemporalMethod::ToJSON, 0),
        member("toLocaleString", TemporalMethod::ToLocaleString, 0),
        member("valueOf", TemporalMethod::ValueOf, 0),
        member("toPlainDate", TemporalMethod::ToPlainDate, 1),
    ],
    getters: &[
        ("calendarId", TemporalMethod::CalendarId),
        ("monthCode", TemporalMethod::MonthCode),
        ("day", TemporalMethod::Day),
    ],
};
