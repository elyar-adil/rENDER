//! `Intl` (ECMA-402): `Collator`, `DateTimeFormat`, `NumberFormat`,
//! `PluralRules`, `RelativeTimeFormat` and `Segmenter`, plus `Intl.getCanonicalLocales`.
//!
//! **Locale model.** Each service resolves against actual locale data and
//! reports its real fallback. Number, unit, relative time, duration,
//! display-name, list, plural and collation data are versioned Unicode/CLDR
//! sources. Locale coverage differs by service.
//!
//! **Numbers.** Decimal, currency, percent and unit formatting with exact
//! mathematical input, decimal rounding, localized numbering/grouping,
//! scientific, engineering and compact notation, and number ranges.
//! **Plurals.** CLDR cardinal/ordinal rules and plural-range mappings;
//! decimal digit options and real locale-specific compact exponents.
//!
//! **Dates.** `en-US` field order and names. The engine has no time-zone
//! database (its `Date` treats local time as UTC), so `timeZone` accepts only
//! `UTC`/`Etc/UTC`/`GMT`; any other zone is a `RangeError`. `dateStyle` and
//! `timeStyle` are expanded to their en-US field sets. `era`, `dayPeriod` and
//! `fractionalSecondDigits` are not implemented and are rejected loudly.
//!
//! **Segmentation.** Unicode UAX #29 grapheme, word and sentence boundaries
//! use ICU4X's pinned Unicode data and actual dictionary segmentation for
//! complex scripts. Original JavaScript UTF-16, including lone surrogates,
//! is preserved and all indices are UTF-16 code-unit offsets.
//!
//! **Collation.** `Intl.Collator` uses ICU4X versioned Unicode/CLDR collation
//! data and locale tailoring, with numeric, sensitivity, case-first, search
//! and punctuation options.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::ref_option,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use std::rc::Rc;

use icu_segmenter::options::{SentenceBreakOptions, WordBreakOptions};
use icu_segmenter::{GraphemeClusterSegmenter, SentenceSegmenter, WordSegmenter};

use crate::runtime::JsRuntime;
use crate::utf16::JsString;
use crate::value::{NativeFunction, ObjectHost};
use crate::{JsError, JsValue, ObjectId, PropertyDescriptor, Realm};
use render_dom::Dom;

use super::object::{PartialDescriptor, PropertyName};
mod collator;
use collator::{CollatorInstance, RequestedOptions as CollatorRequestedOptions};
mod date_format;
mod date_locale_data;
mod date_pattern;
use super::temporal::{
    TemporalValue,
    calendar::CalendarId,
    iso::{IsoDate, IsoDateTime, IsoTime, MIDNIGHT, datetime_epoch_nanos},
};
use date_format::{DateTimeFormatOptions, Input as DateTimeInput, TemporalFormatKind};
use date_pattern::{Field as DateField, Kind as DateFieldKind};
mod display_names;
use display_names::{DisplayKind, DisplayOptions, DisplayStyle};
mod duration_format;
use duration_format::{
    BaseStyle as DurationBaseStyle, DurationOptions, UnitOption as DurationUnitOption,
    UnitStyle as DurationUnitStyle,
};
mod number_patterns;
mod number_range;
mod number_rounding;
mod plural_rules;
use number_rounding::{Digits as NumberDigits, Mode as RoundingMode, Priority as RoundingPriority};
mod unit_format;
use unit_format::{Decimal as UnitDecimal, Grouping, NumberPartsOptions, UnitWidth};
mod list_format;
mod locale;
use list_format::{ListOptions, ListStyle, ListType};
mod locale_aliases;
mod locale_info;
mod locale_info_data;
mod relative_time;
use locale::LocaleTag;
use relative_time::{RelativeLocale, RelativeOptions, RelativeStyle, RelativeUnit};

/// `DateTimeFormat` and Date locale methods have distinct ECMA-402
/// required/default field groups. The public constructor accepts any fields
/// but defaults to date components, while Date.toLocaleString defaults to all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DateTimeDefaults {
    Constructor,
    Date,
    Time,
    All,
    Zoned(super::temporal::time_zone::DateTimeZone),
}

impl DateTimeDefaults {
    fn satisfies(self, field: DateField) -> bool {
        let date = matches!(
            field.kind(),
            Some(
                DateFieldKind::Weekday
                    | DateFieldKind::Year
                    | DateFieldKind::Month
                    | DateFieldKind::Day
            )
        );
        let time = matches!(
            field.kind(),
            Some(
                DateFieldKind::DayPeriod
                    | DateFieldKind::Hour
                    | DateFieldKind::Minute
                    | DateFieldKind::Second
                    | DateFieldKind::Fraction
            )
        );
        match self {
            Self::Date => date,
            Self::Time => time,
            Self::Constructor | Self::All | Self::Zoned(_) => date || time,
        }
    }
}

/// `ToDateTimeFormattable` preserves intrinsic Temporal slots, and converts
/// every other input with the observable `ToNumber` operation.
#[derive(Clone, Copy)]
enum DateTimeFormattable {
    Number(f64),
    Temporal(TemporalValue),
}

impl DateTimeFormattable {
    fn calendar(self) -> Option<CalendarId> {
        match self {
            Self::Temporal(TemporalValue::PlainDate(date)) => Some(date.calendar),
            Self::Temporal(TemporalValue::PlainDateTime(datetime)) => Some(datetime.calendar),
            Self::Temporal(
                TemporalValue::PlainYearMonth(date) | TemporalValue::PlainMonthDay(date),
            ) => Some(date.calendar),
            _ => None,
        }
    }

    fn same_type(self, other: Self) -> bool {
        match (self, other) {
            (Self::Number(_), Self::Number(_)) => true,
            (Self::Temporal(a), Self::Temporal(b)) => {
                std::mem::discriminant(&a) == std::mem::discriminant(&b)
            }
            _ => false,
        }
    }
}

/// The `Intl` classes that carry a constructor, plus the two internal
/// prototype objects a `Segments` iterable needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IntlKind {
    Collator,
    Locale,
    ListFormat,
    DisplayNames,
    DurationFormat,
    DateTimeFormat,
    NumberFormat,
    PluralRules,
    RelativeTimeFormat,
    Segmenter,
    /// `%Intl.Segmenter.prototype.segment%`'s result object.
    Segments,
    /// The iterator of a `Segments` object.
    SegmentIterator,
}

impl IntlKind {
    pub(crate) const CLASSES: [Self; 10] = [
        Self::Collator,
        Self::Locale,
        Self::ListFormat,
        Self::DisplayNames,
        Self::DurationFormat,
        Self::DateTimeFormat,
        Self::NumberFormat,
        Self::PluralRules,
        Self::RelativeTimeFormat,
        Self::Segmenter,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Collator => "Collator",
            Self::Locale => "Locale",
            Self::ListFormat => "ListFormat",
            Self::DisplayNames => "DisplayNames",
            Self::DurationFormat => "DurationFormat",
            Self::DateTimeFormat => "DateTimeFormat",
            Self::NumberFormat => "NumberFormat",
            Self::PluralRules => "PluralRules",
            Self::RelativeTimeFormat => "RelativeTimeFormat",
            Self::Segmenter => "Segmenter",
            Self::Segments => "Segments",
            Self::SegmentIterator => "Segment Iterator",
        }
    }
}

/// The methods and accessors that dispatch to `dispatch_intl_native`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IntlOp {
    GetCanonicalLocales,
    SupportedValuesOf,
    LocaleGetter(&'static str),
    LocaleInfo(&'static str),
    LocaleToString,
    ListSupportedLocalesOf,
    ListFormat,
    ListFormatToParts,
    ListResolvedOptions,
    DisplaySupportedLocalesOf,
    DisplayOf,
    DisplayResolvedOptions,
    DurationSupportedLocalesOf,
    DurationFormat,
    DurationFormatToParts,
    DurationResolvedOptions,
    LocaleMaximize,
    LocaleMinimize,
    SupportedLocalesOf,
    NumberSupportedLocalesOf,
    DateSupportedLocalesOf,
    RelativeSupportedLocalesOf,
    RelativeResolvedOptions,
    RelativeFormat,
    RelativeFormatToParts,
    ResolvedOptions,
    /// The `format`/`compare` accessors, which return a bound callable.
    NumberFormatFormat,
    NumberFormatResolvedOptions,
    NumberFormatBoundFormat,
    NumberFormatFormatToParts,
    NumberFormatRange,
    NumberFormatRangeToParts,
    DateTimeFormatFormat,
    DateTimeFormatResolvedOptions,
    DateTimeFormatBoundFormat,
    DateTimeFormatFormatToParts,
    DateTimeFormatRange,
    DateTimeFormatRangeToParts,
    CollatorResolvedOptions,
    CollatorSupportedLocalesOf,
    CollatorCompare,
    CollatorBoundCompare,
    PluralRulesSelect,
    PluralRulesSelectRange,
    PluralRulesSupportedLocalesOf,
    PluralRulesResolvedOptions,
    SegmenterSegment,
    SegmentsContaining,
    SegmentsToArray,
    SegmentsIterator,
    SegmentIteratorNext,
    /// `%SegmentsIteratorPrototype%[@@iterator]`: the iterator is its own
    /// iterator.
    SegmentIteratorSelf,
}

/// One `Intl` instance's internal slots.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum IntlValue {
    Collator {
        options: CollatorInstance,
        bound_compare: Option<ObjectId>,
    },
    Locale(LocaleTag),
    ListFormat(ListOptions),
    DisplayNames(DisplayOptions),
    DurationFormat(DurationOptions),
    NumberFormat {
        options: NumberFormatOptions,
        bound_format: Option<ObjectId>,
    },
    DateTimeFormat {
        options: DateTimeFormatOptions,
        bound_format: Option<ObjectId>,
    },
    PluralRules(PluralRulesOptions),
    RelativeTimeFormat(RelativeOptions),
    Segmenter(SegmenterOptions),
    Segments {
        input: JsString,
        entries: Rc<Vec<IntlSegment>>,
    },
    SegmentIterator {
        input: JsString,
        entries: Rc<Vec<IntlSegment>>,
        index: usize,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NumberFormatOptions {
    pub(crate) locale: String,
    pub(crate) numbering: String,
    pub(crate) style: NumberStyle,
    pub(crate) notation: NumberNotation,
    pub(crate) use_grouping: Grouping,
    pub(crate) digits: NumberDigits,
    pub(crate) currency_display: CurrencyDisplay,
    pub(crate) currency_accounting: bool,
    pub(crate) long_compact: bool,
    pub(crate) sign_display: SignDisplay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NumberNotation {
    Standard,
    Compact,
    Scientific,
    Engineering,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum NumberStyle {
    Decimal,
    Percent,
    Currency(String),
    Unit(String, UnitWidth),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CurrencyDisplay {
    Symbol,
    Code,
    NarrowSymbol,
    Name,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignDisplay {
    Auto,
    Never,
    Always,
    ExceptZero,
    Negative,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluralRulesOptions {
    locale: String,
    ordinal: bool,
    notation: NumberNotation,
    long_compact: bool,
    digits: NumberDigits,
}

#[derive(Clone, Debug)]
pub(crate) struct SegmenterOptions {
    pub(crate) locale: String,
    pub(crate) granularity: Granularity,
    provider: SegmenterProvider,
}

#[derive(Clone, Debug)]
enum SegmenterProvider {
    Grapheme,
    Word(Rc<WordSegmenter>),
    Sentence(Rc<SentenceSegmenter>),
}

impl PartialEq for SegmenterOptions {
    fn eq(&self, other: &Self) -> bool {
        self.locale == other.locale && self.granularity == other.granularity
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Granularity {
    Grapheme,
    Word,
    Sentence,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IntlSegment {
    pub(crate) segment: JsString,
    /// UTF-16 code-unit offset, the index ECMAScript observes.
    pub(crate) index: usize,
    /// `Some` only for word granularity.
    pub(crate) word_like: Option<bool>,
}

impl IntlSegment {
    fn end(&self) -> usize {
        self.index + self.segment.len()
    }
}

impl JsRuntime {
    /// Route one `NativeFunction::Intl` operation.
    pub(in crate::runtime) fn dispatch_intl_native(
        &mut self,
        dom: &mut Dom,
        operation: IntlOp,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match operation {
            IntlOp::CollatorSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                self.intl_relative_validate_matcher(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| collator::match_locale(locale).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::ListSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                self.intl_relative_validate_matcher(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| list_format::match_locale(locale).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::ListFormat | IntlOp::ListFormatToParts => {
                let IntlValue::ListFormat(options) = self.intl_receiver(receiver)? else {
                    return Err(JsError::type_error("Illegal invocation"));
                };
                let strings = self.intl_list_strings(dom, arguments.first())?;
                let parts = list_format::format_parts(&options, strings)
                    .ok_or_else(|| self.range_error("List formatting data unavailable"))?;
                if operation == IntlOp::ListFormat {
                    let units = parts
                        .iter()
                        .flat_map(|(_, s)| s.units().iter().copied())
                        .collect();
                    Ok(JsValue::String(JsString::from_unit_vec(units)))
                } else {
                    self.ensure_heap_capacity(parts.len().saturating_add(1))?;
                    let mut result = Vec::with_capacity(parts.len());
                    self.with_transient_roots(&[], |runtime| {
                        for (kind, text) in parts {
                            let object = runtime.realm.create_ordinary_object();
                            runtime.realm.set_property(
                                object,
                                "type".to_owned(),
                                JsValue::String(kind.into()),
                            );
                            runtime.realm.set_property(
                                object,
                                "value".to_owned(),
                                JsValue::String(text),
                            );
                            runtime.transient_roots.push(object);
                            result.push(JsValue::Object(object));
                        }
                        Ok(JsValue::Object(runtime.create_array_from_values(&result)?))
                    })
                }
            }
            IntlOp::CollatorResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(value, IntlValue::Collator { .. }) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::ListResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(value, IntlValue::ListFormat(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::DurationSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| unit_format::match_locale(locale, lookup).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::DurationResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(&value, IntlValue::DurationFormat(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::DurationFormat | IntlOp::DurationFormatToParts => {
                let IntlValue::DurationFormat(options) = self.intl_receiver(receiver)? else {
                    return Err(JsError::type_error("Illegal invocation"));
                };
                let record = self
                    .to_temporal_duration(dom, arguments.first().unwrap_or(&JsValue::Undefined))?;
                let parts = options
                    .parts(record)
                    .ok_or_else(|| self.range_error("Duration formatting data unavailable"))?;
                if operation == IntlOp::DurationFormat {
                    Ok(JsValue::String(
                        parts
                            .iter()
                            .map(|(_, value, _)| value.as_str())
                            .collect::<String>()
                            .into(),
                    ))
                } else {
                    self.ensure_heap_capacity(parts.len().saturating_add(1))?;
                    self.with_transient_roots(&[], |runtime| {
                        let mut result = Vec::with_capacity(parts.len());
                        for (kind, value, unit) in parts {
                            let object = runtime.realm.create_ordinary_object();
                            runtime.realm.set_property(
                                object,
                                "type".to_owned(),
                                JsValue::String(kind.into()),
                            );
                            runtime.realm.set_property(
                                object,
                                "value".to_owned(),
                                JsValue::String(value.into()),
                            );
                            if let Some(unit) = unit {
                                runtime.realm.set_property(
                                    object,
                                    "unit".to_owned(),
                                    JsValue::String(unit.into()),
                                );
                            }
                            runtime.transient_roots.push(object);
                            result.push(JsValue::Object(object));
                        }
                        Ok(JsValue::Object(runtime.create_array_from_values(&result)?))
                    })
                }
            }
            IntlOp::DisplaySupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = Self::intl_options_object(arguments.get(1))?;
                self.intl_relative_validate_matcher(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| display_names::match_locale(locale).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::DisplayOf => {
                let IntlValue::DisplayNames(options) = self.intl_receiver(receiver)? else {
                    return Err(JsError::type_error("Illegal invocation"));
                };
                let code = self.intl_to_string(dom, arguments.first())?.to_lossy();
                let result = display_names::display_name(&options, &code)
                    .map_err(|()| self.range_error("Invalid display name code"))?;
                Ok(result.map_or(JsValue::Undefined, |name| JsValue::String(name.into())))
            }
            IntlOp::DisplayResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(&value, IntlValue::DisplayNames(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::LocaleGetter(name) => self.intl_locale_getter(receiver, name),
            IntlOp::LocaleInfo(name) => self.intl_locale_info(receiver, name),
            IntlOp::LocaleToString | IntlOp::LocaleMaximize | IntlOp::LocaleMinimize => {
                let IntlValue::Locale(mut tag) = self.intl_receiver(receiver)? else {
                    return Err(JsError::type_error("Illegal invocation"));
                };
                if operation == IntlOp::LocaleToString {
                    return Ok(JsValue::String(tag.to_string().into()));
                }
                if operation == IntlOp::LocaleMaximize {
                    tag.maximize();
                } else {
                    tag.minimize();
                }
                self.ensure_heap_capacity(1)?;
                let prototype = self.realm.intl_prototype(IntlKind::Locale);
                Ok(JsValue::Object(self.realm.allocate_host(
                    Some(prototype),
                    ObjectHost::Intl(Box::new(IntlValue::Locale(tag))),
                )))
            }
            IntlOp::SupportedValuesOf => {
                let key = self.intl_to_string(dom, arguments.first())?.to_lossy();
                // Report the engine's actual available data/formatting
                // capabilities, not the many calendar and IANA zone names
                // known to CLDR but not yet implemented in DateTimeFormat.
                let values = match key.as_str() {
                    "calendar" => CalendarId::SUPPORTED_NAMES.to_vec(),
                    "collation" => collator::available_collations().to_vec(),
                    "currency" => {
                        let display = DisplayOptions {
                            locale: "en".to_owned(),
                            style: DisplayStyle::Long,
                            kind: DisplayKind::Currency,
                            fallback_code: false,
                            dialect: true,
                        };
                        unit_format::currency_codes()
                            .into_iter()
                            .filter(|code| {
                                display_names::display_name(&display, code)
                                    .ok()
                                    .flatten()
                                    .is_some()
                            })
                            .collect()
                    }
                    "numberingSystem" => unit_format::numbering_systems(),
                    "timeZone" => {
                        super::temporal::time_zone::DateTimeZone::available_primary_names()
                    }
                    "unit" => unit_format::SIMPLE_UNITS.to_vec(),
                    _ => return Err(self.range_error("Invalid Intl.supportedValuesOf key")),
                };
                let values: Vec<_> = values
                    .into_iter()
                    .map(|value| JsValue::String(value.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::GetCanonicalLocales => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let values: Vec<JsValue> = locales
                    .into_iter()
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                let array = self.create_array_from_values(&values)?;
                Ok(JsValue::Object(array))
            }
            IntlOp::SupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
                let values: Vec<JsValue> = locales
                    .into_iter()
                    .filter(|locale| date_locale_data::match_locale(locale, lookup).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                let array = self.create_array_from_values(&values)?;
                Ok(JsValue::Object(array))
            }
            IntlOp::DateSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| date_locale_data::match_locale(locale, lookup).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::NumberSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| unit_format::match_locale(locale, lookup).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::PluralRulesSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                self.intl_relative_validate_matcher(dom, &options)?;
                let values: Vec<_> = locales
                    .into_iter()
                    .filter(|locale| plural_rules::match_locale(locale).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::RelativeSupportedLocalesOf => {
                let locales = self.intl_canonicalize_locale_list(dom, arguments.first())?;
                let options = self.intl_relative_options_object(arguments.get(1))?;
                self.intl_relative_validate_matcher(dom, &options)?;
                let values: Vec<JsValue> = locales
                    .into_iter()
                    .filter(|locale| RelativeLocale::from_request(locale).is_some())
                    .map(|locale| JsValue::String(locale.into()))
                    .collect();
                Ok(JsValue::Object(self.create_array_from_values(&values)?))
            }
            IntlOp::RelativeResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(value, IntlValue::RelativeTimeFormat(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::RelativeFormat | IntlOp::RelativeFormatToParts => {
                let IntlValue::RelativeTimeFormat(options) = self.intl_receiver(receiver)? else {
                    return Err(JsError::type_error("Illegal invocation"));
                };
                let value = self.intl_to_number(dom, arguments.first())?;
                let unit_text = self.intl_to_string(dom, arguments.get(1))?.to_lossy();
                if !value.is_finite() {
                    return Err(self.range_error("Relative time must be finite"));
                }
                let unit = RelativeUnit::parse(&unit_text)
                    .ok_or_else(|| self.range_error("Invalid relative time unit"))?;
                let parts = relative_time::parts(&options, value, unit);
                if operation == IntlOp::RelativeFormat {
                    Ok(JsValue::String(
                        parts
                            .into_iter()
                            .map(|(_, value)| value)
                            .collect::<String>()
                            .into(),
                    ))
                } else {
                    self.ensure_heap_capacity(parts.len().saturating_add(1))?;
                    let mut values = Vec::with_capacity(parts.len());
                    for (kind, value) in parts {
                        let object = self.realm.create_ordinary_object();
                        let numeric = kind != "literal";
                        self.realm.set_property(
                            object,
                            "type".to_owned(),
                            JsValue::String(kind.into()),
                        );
                        self.realm.set_property(
                            object,
                            "value".to_owned(),
                            JsValue::String(value.into()),
                        );
                        if numeric {
                            self.realm.set_property(
                                object,
                                "unit".to_owned(),
                                JsValue::String(unit.name().into()),
                            );
                        }
                        values.push(JsValue::Object(object));
                    }
                    Ok(JsValue::Object(self.create_array_from_values(&values)?))
                }
            }
            IntlOp::ResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if matches!(value, IntlValue::RelativeTimeFormat(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::NumberFormatResolvedOptions | IntlOp::DateTimeFormatResolvedOptions => {
                let kind = if operation == IntlOp::NumberFormatResolvedOptions {
                    IntlKind::NumberFormat
                } else {
                    IntlKind::DateTimeFormat
                };
                let formatter = self.intl_unwrap_formatter(dom, receiver, kind)?;
                let value = self.intl_receiver(formatter)?;
                self.intl_resolved_options(&value)
            }
            IntlOp::NumberFormatFormat => {
                self.intl_bound_formatter(dom, receiver, IntlKind::NumberFormat)
            }
            IntlOp::NumberFormatBoundFormat => {
                let options = self.intl_number_format_receiver(receiver)?;
                let parts =
                    self.intl_number_parts_from_argument(dom, &options, arguments.first())?;
                Ok(JsValue::String(
                    parts
                        .into_iter()
                        .map(|(_, value)| value)
                        .collect::<String>()
                        .into(),
                ))
            }
            IntlOp::NumberFormatFormatToParts => {
                let options = self.intl_number_format_receiver(receiver)?;
                let parts =
                    self.intl_number_parts_from_argument(dom, &options, arguments.first())?;
                self.intl_parts_array(parts)
            }
            IntlOp::NumberFormatRange | IntlOp::NumberFormatRangeToParts => {
                let parts = self.intl_number_range(dom, receiver, arguments)?;
                if operation == IntlOp::NumberFormatRange {
                    Ok(JsValue::String(
                        parts
                            .into_iter()
                            .map(|(_, value, _)| value)
                            .collect::<String>()
                            .into(),
                    ))
                } else {
                    self.intl_range_parts_array(parts)
                }
            }
            IntlOp::DateTimeFormatFormat => {
                self.intl_bound_formatter(dom, receiver, IntlKind::DateTimeFormat)
            }
            IntlOp::DateTimeFormatBoundFormat => {
                let options = self.intl_date_time_format_receiver(receiver)?;
                let value = self.date_time_formattable(dom, arguments.first(), true)?;
                let (options, input) = self.date_time_format_record(&options, value)?;
                let parts = self.date_time_format_parts(&options, input)?;
                Ok(JsValue::String(
                    parts
                        .into_iter()
                        .map(|(_, value)| value)
                        .collect::<String>()
                        .into(),
                ))
            }
            IntlOp::DateTimeFormatFormatToParts => {
                let options = self.intl_date_time_format_receiver(receiver)?;
                let value = self.date_time_formattable(dom, arguments.first(), true)?;
                let (options, input) = self.date_time_format_record(&options, value)?;
                let parts = self.date_time_format_parts(&options, input)?;
                self.intl_parts_array(parts)
            }
            IntlOp::DateTimeFormatRange | IntlOp::DateTimeFormatRangeToParts => {
                let options = self.intl_date_time_format_receiver(receiver)?;
                if matches!(arguments.first(), None | Some(JsValue::Undefined))
                    || matches!(arguments.get(1), None | Some(JsValue::Undefined))
                {
                    return Err(JsError::type_error("Date range endpoints are required"));
                }
                // Convert both in order before comparing argument types.
                let start = self.date_time_formattable(dom, arguments.first(), false)?;
                let end = self.date_time_formattable(dom, arguments.get(1), false)?;
                if !start.same_type(end) {
                    return Err(JsError::type_error(
                        "Date range endpoints have different types",
                    ));
                }
                if start.calendar() != end.calendar() {
                    return Err(self.range_error("Date range endpoints use different calendars"));
                }
                let (options, first) = self.date_time_format_record(&options, start)?;
                let (_, second) = self.date_time_format_record(&options, end)?;
                let parts = date_format::range(&options, first, second)
                    .ok_or_else(|| self.range_error("Invalid time value"))?;
                if operation == IntlOp::DateTimeFormatRange {
                    Ok(JsValue::String(
                        parts
                            .into_iter()
                            .map(|(_, value, _)| value)
                            .collect::<String>()
                            .into(),
                    ))
                } else {
                    self.intl_range_parts_array(parts)
                }
            }
            IntlOp::CollatorCompare => self.intl_collator_bound_compare(receiver),
            IntlOp::CollatorBoundCompare => {
                let options = self.intl_collator_receiver(receiver)?;
                let left = self.intl_to_string(dom, arguments.first())?;
                let right = self.intl_to_string(dom, arguments.get(1))?;
                let ordering = options.compare(&left, &right);
                Ok(JsValue::Number(match ordering {
                    std::cmp::Ordering::Less => -1.0,
                    std::cmp::Ordering::Equal => 0.0,
                    std::cmp::Ordering::Greater => 1.0,
                }))
            }
            IntlOp::PluralRulesSelect => {
                let options = self.intl_plural_rules_receiver(receiver)?;
                let number = self.intl_mathematical_value(dom, arguments.first())?;
                Ok(JsValue::String(
                    plural_rules::select(&options, &number).into(),
                ))
            }
            IntlOp::PluralRulesSelectRange => {
                let options = self.intl_plural_rules_receiver(receiver)?;
                let start = arguments
                    .first()
                    .filter(|v| !matches!(v, JsValue::Undefined))
                    .ok_or_else(|| {
                        JsError::type_error("Intl.PluralRules range requires both endpoints")
                    })?;
                let end = arguments
                    .get(1)
                    .filter(|v| !matches!(v, JsValue::Undefined))
                    .ok_or_else(|| {
                        JsError::type_error("Intl.PluralRules range requires both endpoints")
                    })?;
                // The two observable conversions precede the NaN rejection.
                let start = self.intl_mathematical_value(dom, Some(start))?;
                let end = self.intl_mathematical_value(dom, Some(end))?;
                if start.is_nan() || end.is_nan() {
                    return Err(self.range_error("Intl.PluralRules range endpoint is NaN"));
                }
                Ok(JsValue::String(
                    plural_rules::select_range(&options, &start, &end).into(),
                ))
            }
            IntlOp::PluralRulesResolvedOptions => {
                let value = self.intl_receiver(receiver)?;
                if !matches!(value, IntlValue::PluralRules(_)) {
                    return Err(JsError::type_error("Illegal invocation"));
                }
                self.intl_resolved_options(&value)
            }
            IntlOp::SegmenterSegment => {
                let options = self.intl_segmenter_receiver(receiver)?;
                // ECMA-402 coerces to an ECMAScript String, not USVString.
                // Keep its exact code units and slice them at UTF-16 breaks.
                let input = self.intl_to_string(dom, arguments.first())?;
                let entries = Rc::new(segment_string(&input, &options.provider));
                let prototype = self.realm.intl_prototype(IntlKind::Segments);
                self.ensure_heap_capacity(1)?;
                let object = self.realm.allocate_host(
                    Some(prototype),
                    ObjectHost::Intl(Box::new(IntlValue::Segments { input, entries })),
                );
                Ok(JsValue::Object(object))
            }
            IntlOp::SegmentsContaining => self.intl_segments_containing(dom, receiver, arguments),
            IntlOp::SegmentsToArray => self.intl_segments_to_array(receiver),
            IntlOp::SegmentsIterator => self.intl_segments_iterator(receiver),
            IntlOp::SegmentIteratorNext => self.intl_segment_iterator_next(receiver),
            IntlOp::SegmentIteratorSelf => match self.intl_receiver(receiver)? {
                IntlValue::SegmentIterator { .. } => Ok(JsValue::Object(receiver)),
                _ => Err(JsError::type_error("Illegal invocation")),
            },
        }
    }

    /// A fresh object with `prototype` and the parsed `Intl` slots.
    pub(in crate::runtime) fn intl_construct(
        &mut self,
        dom: &mut Dom,
        kind: IntlKind,
        constructor: ObjectId,
        new_target: Option<&JsValue>,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = match new_target {
            Some(JsValue::Object(target)) => *target,
            _ => constructor,
        };
        let prototype =
            if let JsValue::Object(prototype) = self.get_member(dom, target, "prototype")? {
                prototype
            } else {
                let realm = self.function_realm(target)?;
                let previous = self.realm.enter_realm(realm);
                let prototype = self.realm.intl_prototype(kind);
                self.realm.enter_realm(previous);
                prototype
            };
        self.with_transient_roots(&[prototype], |runtime| {
            let locales = arguments.first();
            let options = arguments.get(1);
            let value = match kind {
                IntlKind::ListFormat => {
                    IntlValue::ListFormat(runtime.intl_list_options(dom, locales, options)?)
                }
                IntlKind::DisplayNames => {
                    IntlValue::DisplayNames(runtime.intl_display_options(dom, locales, options)?)
                }
                IntlKind::DurationFormat => {
                    IntlValue::DurationFormat(runtime.intl_duration_options(dom, locales, options)?)
                }
                IntlKind::Locale => {
                    IntlValue::Locale(runtime.intl_locale_tag(dom, locales, options)?)
                }
                IntlKind::Collator => runtime.intl_collator_options(dom, locales, options)?,
                IntlKind::DateTimeFormat => IntlValue::DateTimeFormat {
                    options: runtime.intl_date_time_format_options(dom, locales, options)?,
                    bound_format: None,
                },
                IntlKind::NumberFormat => IntlValue::NumberFormat {
                    options: runtime.intl_number_format_options(dom, locales, options)?,
                    bound_format: None,
                },
                IntlKind::PluralRules => IntlValue::PluralRules(
                    runtime.intl_plural_rules_options(dom, locales, options)?,
                ),
                IntlKind::RelativeTimeFormat => IntlValue::RelativeTimeFormat(
                    runtime.intl_relative_options(dom, locales, options)?,
                ),
                IntlKind::Segmenter => {
                    IntlValue::Segmenter(runtime.intl_segmenter_options(dom, locales, options)?)
                }
                IntlKind::Segments | IntlKind::SegmentIterator => {
                    return Err(JsError::type_error("Illegal constructor"));
                }
            };
            runtime.ensure_heap_capacity(1)?;
            let object = runtime
                .realm
                .allocate_host(Some(prototype), ObjectHost::Intl(Box::new(value)));
            Ok(JsValue::Object(object))
        })
    }

    /// Function-call path. The normative optional `ChainNumberFormat` and
    /// `ChainDateTimeFormat` apply only when there is no `NewTarget`, and use a
    /// genuine realm-specific fallback symbol with a frozen own descriptor.
    pub(in crate::runtime) fn intl_call(
        &mut self,
        dom: &mut Dom,
        kind: IntlKind,
        constructor: ObjectId,
        receiver: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let formatter = self.intl_construct(dom, kind, constructor, None, arguments)?;
        if !matches!(kind, IntlKind::NumberFormat | IntlKind::DateTimeFormat) {
            return Ok(formatter);
        }
        let JsValue::Object(receiver_id) = receiver else {
            return Ok(formatter);
        };
        let JsValue::Object(formatter_id) = formatter else {
            unreachable!("Intl constructor result");
        };
        self.with_transient_roots(&[*receiver_id, formatter_id], |runtime| {
            let intrinsic = runtime.realm.intl_legacy_constructors[&kind];
            if !runtime.ordinary_has_instance(dom, &JsValue::Object(intrinsic), receiver)? {
                return Ok(JsValue::Object(formatter_id));
            }
            let symbol = runtime.intl_fallback_symbol();
            let descriptor = PartialDescriptor {
                value: Some(JsValue::Object(formatter_id)),
                writable: Some(false),
                enumerable: Some(false),
                configurable: Some(false),
                ..PartialDescriptor::default()
            };
            if !runtime.define_own_property(
                dom,
                *receiver_id,
                &PropertyName::Symbol(symbol),
                descriptor,
            )? {
                return Err(JsError::type_error(
                    "Cannot define Intl legacy fallback property",
                ));
            }
            Ok(JsValue::Object(*receiver_id))
        })
    }

    fn intl_fallback_symbol(&mut self) -> crate::JsSymbol {
        if let Some(symbol) = self.realm.intl_fallback_symbol.clone() {
            return symbol;
        }
        let symbol = self.create_symbol(Some("IntlLegacyConstructedSymbol".into()));
        self.realm.intl_fallback_symbol = Some(symbol.clone());
        symbol
    }

    fn has_formatter_slot(&self, receiver: ObjectId, kind: IntlKind) -> bool {
        matches!(self.realm.host_ref(receiver),Some(ObjectHost::Intl(value)) if matches!((kind,value.as_ref()),
            (IntlKind::NumberFormat,IntlValue::NumberFormat{..}) |
            (IntlKind::DateTimeFormat,IntlValue::DateTimeFormat{..})
        ))
    }

    /// Only format and resolvedOptions use the optional legacy unwrapping.
    /// formatToParts and range operations always require the actual slot.
    fn intl_unwrap_formatter(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        kind: IntlKind,
    ) -> Result<ObjectId, JsError> {
        self.with_transient_roots(&[receiver], |runtime| {
            if runtime.has_formatter_slot(receiver, kind) {
                return Ok(receiver);
            }
            let intrinsic = runtime.realm.intl_legacy_constructors[&kind];
            if runtime.ordinary_has_instance(
                dom,
                &JsValue::Object(intrinsic),
                &JsValue::Object(receiver),
            )? {
                let symbol = runtime.intl_fallback_symbol();
                // This must be an actual observable [[Get]], notably for a
                // proxy which forwards the realm-specific symbol property.
                if let JsValue::Object(formatter) =
                    runtime.get_symbol_value(dom, receiver, &symbol)?
                    && runtime.has_formatter_slot(formatter, kind)
                {
                    return Ok(formatter);
                }
            }
            Err(JsError::type_error("Illegal invocation"))
        })
    }

    fn intl_bound_formatter(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        kind: IntlKind,
    ) -> Result<JsValue, JsError> {
        let formatter = self.intl_unwrap_formatter(dom, receiver, kind)?;
        let cached = match self.realm.host_ref(formatter) {
            Some(ObjectHost::Intl(instance)) => match instance.as_ref() {
                IntlValue::NumberFormat { bound_format, .. }
                | IntlValue::DateTimeFormat { bound_format, .. } => *bound_format,
                _ => unreachable!("validated formatter"),
            },
            _ => unreachable!("validated formatter"),
        };
        if let Some(function) = cached {
            return Ok(JsValue::Object(function));
        }
        self.with_transient_roots(&[formatter], |runtime| {
            let operation = if kind == IntlKind::NumberFormat {
                IntlOp::NumberFormatBoundFormat
            } else {
                IntlOp::DateTimeFormatBoundFormat
            };
            let value = runtime.intl_bound_function(formatter, operation, "", 1)?;
            if let (JsValue::Object(function), Some(ObjectHost::Intl(instance))) =
                (&value, runtime.realm.host_mut(formatter))
            {
                match instance.as_mut() {
                    IntlValue::NumberFormat { bound_format, .. }
                    | IntlValue::DateTimeFormat { bound_format, .. } => {
                        *bound_format = Some(*function);
                    }
                    _ => unreachable!("validated formatter"),
                }
            }
            Ok(value)
        })
    }

    fn intl_receiver(&self, receiver: ObjectId) -> Result<IntlValue, JsError> {
        match self.realm.host(receiver) {
            Some(ObjectHost::Intl(value)) => Ok(value.as_ref().clone()),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_number_format_receiver(
        &self,
        receiver: ObjectId,
    ) -> Result<NumberFormatOptions, JsError> {
        match self.intl_receiver(receiver)? {
            IntlValue::NumberFormat { options, .. } => Ok(options),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_date_time_format_receiver(
        &self,
        receiver: ObjectId,
    ) -> Result<DateTimeFormatOptions, JsError> {
        match self.intl_receiver(receiver)? {
            IntlValue::DateTimeFormat { options, .. } => Ok(options),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_collator_receiver(&self, receiver: ObjectId) -> Result<CollatorInstance, JsError> {
        match self.intl_receiver(receiver)? {
            IntlValue::Collator { options, .. } => Ok(options),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_collator_bound_compare(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let IntlValue::Collator { bound_compare, .. } = self.intl_receiver(receiver)? else {
            return Err(JsError::type_error("Illegal invocation"));
        };
        if let Some(function) = bound_compare {
            return Ok(JsValue::Object(function));
        }
        self.with_transient_roots(&[receiver], |runtime| {
            let function =
                runtime.intl_bound_function(receiver, IntlOp::CollatorBoundCompare, "", 2)?;
            if let (JsValue::Object(function), Some(ObjectHost::Intl(value))) =
                (&function, runtime.realm.host_mut(receiver))
                && let IntlValue::Collator { bound_compare, .. } = value.as_mut()
            {
                *bound_compare = Some(*function);
            }
            Ok(function)
        })
    }

    fn intl_plural_rules_receiver(
        &self,
        receiver: ObjectId,
    ) -> Result<PluralRulesOptions, JsError> {
        match self.intl_receiver(receiver)? {
            IntlValue::PluralRules(options) => Ok(options),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_segmenter_receiver(&self, receiver: ObjectId) -> Result<SegmenterOptions, JsError> {
        match self.intl_receiver(receiver)? {
            IntlValue::Segmenter(options) => Ok(options),
            _ => Err(JsError::type_error("Illegal invocation")),
        }
    }

    fn intl_mathematical_value(
        &mut self,
        dom: &mut Dom,
        value: Option<&JsValue>,
    ) -> Result<IntlMathematicalValue, JsError> {
        let primitive = self.to_primitive_with_hint(
            dom,
            value.cloned().unwrap_or(JsValue::Undefined),
            crate::runtime::eval::PrimitiveHint::Number,
        )?;
        if let JsValue::BigInt(value) = &primitive {
            return Ok(IntlMathematicalValue::Exact(UnitDecimal::from_bigint_text(
                value.to_string_radix(10),
            )));
        }
        // ToIntlMathematicalValue classifies string overflow and underflow
        // using RoundMVResult, but retains the original exact finite value.
        // ToNumber here is used only for classification of a primitive,
        // never to replace a valid finite decimal or radix-string value.
        let number = self.to_number_value(dom, &primitive)?;
        if let JsValue::String(value) = &primitive
            && number.is_finite()
            && number != 0.0
        {
            let text = value.to_lossy();
            let text = text.trim_matches(super::string::is_js_whitespace);
            let radix = match text.get(..2) {
                Some("0x" | "0X") => Some(16),
                Some("0o" | "0O") => Some(8),
                Some("0b" | "0B") => Some(2),
                _ => None,
            };
            let exact = if let Some(radix) = radix {
                let digits = text[2..].trim_start_matches('0');
                crate::JsBigInt::parse_digits(digits, radix)
                    .map(|n| UnitDecimal::from_bigint_text(n.to_string_radix(10)))
            } else {
                UnitDecimal::parse(text)
            }
            .ok_or_else(|| {
                JsError::resource("Intl decimal coefficient exceeds the numeric resource budget")
            })?;
            return Ok(IntlMathematicalValue::Exact(exact));
        }
        Ok(IntlMathematicalValue::Number(number))
    }

    fn intl_number_parts_from_argument(
        &mut self,
        dom: &mut Dom,
        options: &NumberFormatOptions,
        value: Option<&JsValue>,
    ) -> Result<Vec<(String, String)>, JsError> {
        Ok(self.intl_mathematical_value(dom, value)?.parts(options))
    }

    fn intl_number_range(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<Vec<number_range::RangePart>, JsError> {
        let options = self.intl_number_format_receiver(receiver)?;
        let start = arguments
            .first()
            .filter(|v| !matches!(v, JsValue::Undefined))
            .ok_or_else(|| {
                JsError::type_error("Intl.NumberFormat range requires both endpoints")
            })?;
        let end = arguments
            .get(1)
            .filter(|v| !matches!(v, JsValue::Undefined))
            .ok_or_else(|| {
                JsError::type_error("Intl.NumberFormat range requires both endpoints")
            })?;
        // Both conversions occur before rejecting NaN, including observable
        // ToPrimitive on the second endpoint if the first evaluates to NaN.
        let start = self.intl_mathematical_value(dom, Some(start))?;
        let end = self.intl_mathematical_value(dom, Some(end))?;
        if start.is_nan() || end.is_nan() {
            return Err(self.range_error("Intl.NumberFormat range endpoint is NaN"));
        }
        Ok(format_number_range(&options, &start, &end))
    }

    pub(super) fn intl_number_to_locale_string(
        &mut self,
        dom: &mut Dom,
        number: f64,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let options = self.intl_number_format_options(dom, arguments.first(), arguments.get(1))?;
        let parts = number_format_parts(&options, number);
        Ok(JsValue::String(
            parts
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>()
                .into(),
        ))
    }

    /// ECMA-402 locale numeric formatting for a validated `BigInt` receiver.
    /// Keep the full mathematical integer through the same resolved options
    /// and decimal formatting pipeline as `NumberFormat`.
    pub(super) fn intl_bigint_to_locale_string(
        &mut self,
        dom: &mut Dom,
        number: &crate::JsBigInt,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let options = self.intl_number_format_options(dom, arguments.first(), arguments.get(1))?;
        let exact = UnitDecimal::from_bigint_text(number.to_string_radix(10));
        let parts = localized_number_parts(&options, exact);
        Ok(JsValue::String(number_range::text(&parts).into()))
    }

    fn intl_to_number(&mut self, dom: &mut Dom, value: Option<&JsValue>) -> Result<f64, JsError> {
        let value = value.cloned().unwrap_or(JsValue::Undefined);
        self.to_number_value(dom, &value)
    }

    fn intl_to_string(
        &mut self,
        dom: &mut Dom,
        value: Option<&JsValue>,
    ) -> Result<JsString, JsError> {
        let value = value.cloned().unwrap_or(JsValue::Undefined);
        self.to_string_value(dom, &value)
    }

    fn intl_relative_options_object(
        &mut self,
        value: Option<&JsValue>,
    ) -> Result<Option<JsValue>, JsError> {
        match value {
            None | Some(JsValue::Undefined) => Ok(None),
            Some(value) => Ok(Some(JsValue::Object(self.to_object(value)?))),
        }
    }

    fn intl_relative_validate_matcher(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
    ) -> Result<(), JsError> {
        self.intl_locale_matcher_lookup(dom, options).map(|_| ())
    }

    fn intl_locale_matcher_lookup(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
    ) -> Result<bool, JsError> {
        match self
            .intl_string_option(dom, options, "localeMatcher")?
            .as_deref()
        {
            Some("lookup") => Ok(true),
            None | Some("best fit") => Ok(false),
            _ => Err(self.range_error("Invalid localeMatcher")),
        }
    }

    fn intl_relative_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<RelativeOptions, JsError> {
        let locales = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = self.intl_relative_options_object(options)?;
        self.intl_relative_validate_matcher(dom, &options)?;
        let numbering_option = self.intl_string_option(dom, &options, "numberingSystem")?;
        if numbering_option.as_ref().is_some_and(|numbering| {
            !numbering.split('-').all(|part| {
                (3..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        }) {
            return Err(self.range_error("Invalid numberingSystem"));
        }
        let (locale, mut resolved_locale, requested_numbering) = locales
            .iter()
            .find_map(|requested| {
                RelativeLocale::from_request(requested).map(|(locale, base)| {
                    (locale, base, relative_time::requested_numbering(requested))
                })
            })
            .unwrap_or_else(|| (RelativeLocale::default_locale(), "en-US".to_owned(), None));
        let extension_numbering =
            requested_numbering.filter(|n| relative_time::numbering_digits(n).is_some());
        let supported_option = numbering_option
            .as_deref()
            .filter(|n| relative_time::numbering_digits(n).is_some());
        let numbering = supported_option
            .or(extension_numbering)
            .unwrap_or_else(|| locale.default_numbering())
            .to_owned();
        if extension_numbering.is_some_and(|n| n == numbering) {
            resolved_locale.push_str("-u-nu-");
            resolved_locale.push_str(&numbering);
        }
        let style = match self.intl_string_option(dom, &options, "style")?.as_deref() {
            None | Some("long") => RelativeStyle::Long,
            Some("short") => RelativeStyle::Short,
            Some("narrow") => RelativeStyle::Narrow,
            _ => return Err(self.range_error("Invalid relative time style")),
        };
        let auto = match self
            .intl_string_option(dom, &options, "numeric")?
            .as_deref()
        {
            None | Some("always") => false,
            Some("auto") => true,
            _ => return Err(self.range_error("Invalid relative time numeric")),
        };
        Ok(RelativeOptions {
            locale,
            resolved_locale,
            style,
            auto,
            numbering,
        })
    }

    /// Case conversion validates the entire requested locale list, but uses
    /// only the first locale (not the first supported formatter locale).
    pub(super) fn intl_case_mapping_locale(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
    ) -> Result<icu_locale::LanguageIdentifier, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let name = requested.first().map_or_else(
            || "en-US".to_owned(),
            |locale| {
                LocaleTag::parse(locale).map_or_else(|| "und".to_owned(), |tag| tag.base_name())
            },
        );
        // ICU uses the locale's language-specific casing data where present
        // and the Unicode default mapping for other valid language tags.
        Ok(name
            .parse()
            .unwrap_or(icu_locale::LanguageIdentifier::UNKNOWN))
    }

    fn intl_canonicalize_locale_list(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
    ) -> Result<Vec<String>, JsError> {
        let mut result = Vec::new();
        let Some(locales) = locales else {
            return Ok(result);
        };
        match locales {
            JsValue::Undefined => {}
            JsValue::String(text) => self.intl_append_locale(&mut result, &text.to_lossy())?,
            other => {
                if let JsValue::Object(object) = other
                    && let Some(ObjectHost::Intl(value)) = self.realm.host(*object)
                    && let IntlValue::Locale(tag) = value.as_ref()
                {
                    return Ok(vec![tag.to_string()]);
                }
                let object = self.to_object(other)?;
                let length_value = self.get_member(dom, object, "length")?;
                let length = self.to_number_value(dom, &length_value)?;
                if length.is_nan() || length <= 0.0 {
                    return Ok(result);
                }
                if !length.is_finite() || length > 4_096.0 {
                    return Err(self.range_error("locales is too long"));
                }
                for index in 0..length.trunc() as usize {
                    let name = index.to_string();
                    if !self.has_property_value(dom, object, &PropertyName::String(name.clone()))? {
                        continue;
                    }
                    let value = self.get_member(dom, object, &name)?;
                    if !matches!(value, JsValue::String(_) | JsValue::Object(_)) {
                        return Err(JsError::type_error(
                            "Intl locale entries must be strings or objects",
                        ));
                    }
                    let text = if let JsValue::Object(object) = &value {
                        match self.realm.host(*object) {
                            Some(ObjectHost::Intl(value))
                                if matches!(value.as_ref(), IntlValue::Locale(_)) =>
                            {
                                let IntlValue::Locale(tag) = value.as_ref() else {
                                    unreachable!()
                                };
                                JsString::from(tag.to_string())
                            }
                            _ => self.to_string_value(dom, &value)?,
                        }
                    } else {
                        self.to_string_value(dom, &value)?
                    };
                    // Canonicalize each entry immediately; a malformed tag must
                    // throw before reading a later array-like property.
                    self.intl_append_locale(&mut result, &text.to_lossy())?;
                }
            }
        }
        Ok(result)
    }

    fn intl_append_locale(&mut self, locales: &mut Vec<String>, raw: &str) -> Result<(), JsError> {
        let Some(canonical) = canonicalize_locale(raw) else {
            return Err(self.range_error(&format!("Invalid language tag: {raw}")));
        };
        if !locales.contains(&canonical) {
            locales.push(canonical);
        }
        Ok(())
    }

    fn intl_duration_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<DurationOptions, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = Self::intl_options_object(options)?;
        let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
        let numbering = self.intl_string_option(dom, &options, "numberingSystem")?;
        if numbering.as_ref().is_some_and(|n| !locale::valid_type(n)) {
            return Err(self.range_error("Invalid numberingSystem"));
        }
        let request = requested.iter().find_map(|request| {
            unit_format::match_locale(request, lookup).map(|base| (request, base))
        });
        let mut locale = request
            .as_ref()
            .map_or_else(|| "en-US".to_owned(), |(_, base)| base.clone());
        let extension = request
            .as_ref()
            .and_then(|(request, _)| relative_time::requested_numbering(request))
            .filter(|n| unit_format::numbering_digits(n).is_some());
        let numbering = numbering
            .as_deref()
            .filter(|n| unit_format::numbering_digits(n).is_some())
            .or(extension)
            .unwrap_or_else(|| unit_format::default_numbering(&locale))
            .to_owned();
        if extension.is_some_and(|n| n == numbering) {
            locale.push_str("-u-nu-");
            locale.push_str(&numbering);
        }
        let style = match self.intl_string_option(dom, &options, "style")? {
            None => DurationBaseStyle::Short,
            Some(value) => DurationBaseStyle::parse(&value)
                .ok_or_else(|| self.range_error("Invalid DurationFormat style"))?,
        };
        let (_, _, two_digit_hours) = unit_format::digital_format(&locale, &numbering);
        let mut units = [DurationUnitOption::default(); 10];
        let mut previous = None;
        for (index, name) in duration_format::UNIT_NAMES.iter().enumerate() {
            let requested = self
                .intl_string_option(dom, &options, name)?
                .map(|value| {
                    DurationUnitStyle::parse(&value, index)
                        .ok_or_else(|| self.range_error(&format!("Invalid {name} style")))
                })
                .transpose()?;
            let mut unit =
                duration_format::unit_default(index, requested, style, previous, two_digit_hours);
            if let Some(value) =
                self.intl_string_option(dom, &options, &format!("{name}Display"))?
            {
                unit.always = match value.as_str() {
                    "always" => true,
                    "auto" => false,
                    _ => return Err(self.range_error(&format!("Invalid {name} display"))),
                };
            }
            if !duration_format::valid_option(unit, previous) {
                return Err(self.range_error(&format!("Incompatible {name} duration style")));
            }
            units[index] = unit;
            if (4..=8).contains(&index) {
                previous = Some(unit.style);
            }
        }
        let fractional_digits =
            self.intl_integer_option(dom, &options, "fractionalDigits", 0, 9)?;
        Ok(DurationOptions {
            locale,
            numbering,
            style,
            units,
            fractional_digits,
        })
    }

    fn intl_display_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<DisplayOptions, JsError> {
        let locales = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = Self::intl_options_object(options)?;
        self.intl_relative_validate_matcher(dom, &options)?;
        let style = match self.intl_string_option(dom, &options, "style")? {
            None => DisplayStyle::Long,
            Some(v) => DisplayStyle::parse(&v)
                .ok_or_else(|| self.range_error("Invalid DisplayNames style"))?,
        };
        let kind = match self.intl_string_option(dom, &options, "type")? {
            None => return Err(JsError::type_error("DisplayNames type is required")),
            Some(v) => DisplayKind::parse(&v)
                .ok_or_else(|| self.range_error("Invalid DisplayNames type"))?,
        };
        let fallback_code = match self
            .intl_string_option(dom, &options, "fallback")?
            .as_deref()
        {
            None | Some("code") => true,
            Some("none") => false,
            _ => return Err(self.range_error("Invalid DisplayNames fallback")),
        };
        let dialect = match self
            .intl_string_option(dom, &options, "languageDisplay")?
            .as_deref()
        {
            None | Some("dialect") => true,
            Some("standard") => false,
            _ => return Err(self.range_error("Invalid DisplayNames languageDisplay")),
        };
        let locale = locales
            .iter()
            .find_map(|locale| display_names::match_locale(locale))
            .unwrap_or_else(|| "en-US".to_owned());
        Ok(DisplayOptions {
            locale,
            style,
            kind,
            fallback_code,
            dialect,
        })
    }

    fn intl_list_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<ListOptions, JsError> {
        let locales = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = Self::intl_options_object(options)?;
        self.intl_relative_validate_matcher(dom, &options)?;
        let kind = match self.intl_string_option(dom, &options, "type")? {
            None => ListType::Conjunction,
            Some(v) => {
                ListType::parse(&v).ok_or_else(|| self.range_error("Invalid ListFormat type"))?
            }
        };
        let style = match self.intl_string_option(dom, &options, "style")? {
            None => ListStyle::Long,
            Some(v) => {
                ListStyle::parse(&v).ok_or_else(|| self.range_error("Invalid ListFormat style"))?
            }
        };
        let locale = locales
            .iter()
            .find_map(|loc| list_format::match_locale(loc))
            .unwrap_or_else(|| "en-US".to_owned());
        Ok(ListOptions {
            locale,
            kind,
            style,
        })
    }

    fn intl_list_strings(
        &mut self,
        dom: &mut Dom,
        input: Option<&JsValue>,
    ) -> Result<Vec<JsString>, JsError> {
        let Some(input) = input.filter(|v| !matches!(v, JsValue::Undefined)) else {
            return Ok(Vec::new());
        };
        let target = self.to_object(input)?;
        self.with_transient_roots(&[target], |runtime| {
            let symbol = crate::JsSymbol::well_known("@@iterator");
            let method = runtime.get_symbol_value(dom, target, &symbol)?;
            let JsValue::Object(method) = method else {
                return Err(JsError::type_error("ListFormat input is not iterable"));
            };
            let result = runtime.call_with_this(dom, method, &[], input.clone())?;
            let JsValue::Object(iterator) = result else {
                return Err(JsError::type_error("Iterator result is not an object"));
            };
            runtime.with_transient_roots(&[iterator], |runtime| {
                let next = runtime.get_member(dom, iterator, "next")?;
                let JsValue::Object(next) = next else {
                    return Err(JsError::type_error("Iterator next is not callable"));
                };
                runtime.with_transient_roots(&[next], |runtime| {
                    let mut strings = Vec::new();
                    let mut code_units = 0usize;
                    while let Some(item) = runtime.iterator_next(dom, iterator, next)? {
                        let JsValue::String(item) = item else {
                            return runtime.iterator_close(
                                dom,
                                iterator,
                                Err(JsError::type_error(
                                    "ListFormat iterable yielded a non-string",
                                )),
                            );
                        };
                        code_units = code_units.saturating_add(item.units().len());
                        if strings.len() >= runtime.limits.max_heap_objects
                            || code_units > runtime.limits.max_source_bytes
                        {
                            return runtime.iterator_close(
                                dom,
                                iterator,
                                Err(JsError::resource("ListFormat input exceeds runtime limits")),
                            );
                        }
                        strings.push(item);
                    }
                    Ok(strings)
                })
            })
        })
    }

    fn intl_locale_tag(
        &mut self,
        dom: &mut Dom,
        input: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<LocaleTag, JsError> {
        let input = input
            .filter(|v| matches!(v, JsValue::String(_) | JsValue::Object(_)))
            .ok_or_else(|| JsError::type_error("Intl.Locale requires a string or object tag"))?;
        let internal_tag = if let JsValue::Object(object) = input {
            match self.realm.host(*object) {
                Some(ObjectHost::Intl(value)) => match value.as_ref() {
                    IntlValue::Locale(tag) => Some(tag.clone()),
                    _ => None,
                },
                _ => None,
            }
        } else {
            None
        };
        let mut tag = if let Some(tag) = internal_tag {
            tag
        } else {
            let text = self.to_string_value(dom, input)?.to_lossy();
            let mut tag = LocaleTag::parse(&text)
                .ok_or_else(|| self.range_error("Invalid locale identifier"))?;
            tag.canonicalize_base();
            tag
        };
        let options = self.intl_relative_options_object(options)?;
        if let Some(language) = self.intl_string_option(dom, &options, "language")? {
            if !locale::valid_language(&language) {
                return Err(self.range_error("Invalid locale language"));
            }
            tag.language = language.to_ascii_lowercase();
        }
        if let Some(script) = self.intl_string_option(dom, &options, "script")? {
            if !locale::valid_script(&script) {
                return Err(self.range_error("Invalid locale script"));
            }
            tag.script = Some(title_case(&script));
        }
        if let Some(region) = self.intl_string_option(dom, &options, "region")? {
            if !locale::valid_region(&region) {
                return Err(self.range_error("Invalid locale region"));
            }
            tag.region = Some(region.to_ascii_uppercase());
        }
        if let Some(variants) = self.intl_string_option(dom, &options, "variants")? {
            let mut parsed = Vec::new();
            for variant in variants.split('-') {
                let variant = variant.to_ascii_lowercase();
                if !is_variant(&variant) || parsed.contains(&variant) {
                    return Err(self.range_error("Invalid locale variants"));
                }
                parsed.push(variant);
            }
            parsed.sort_unstable();
            tag.variants = parsed;
        }
        for (name, key) in [
            ("calendar", "ca"),
            ("collation", "co"),
            ("firstDayOfWeek", "fw"),
            ("hourCycle", "hc"),
            ("caseFirst", "kf"),
            ("numeric", "kn"),
            ("numberingSystem", "nu"),
        ] {
            let Some(value) = self.intl_get_option(dom, &options, name)? else {
                continue;
            };
            let mut text = if name == "numeric" {
                if value.is_truthy() {
                    "true".to_owned()
                } else {
                    "false".to_owned()
                }
            } else {
                self.to_string_value(dom, &value)?.to_lossy()
            };
            if name == "firstDayOfWeek" {
                text = match text.as_str() {
                    "1" => "mon".to_owned(),
                    "2" => "tue".to_owned(),
                    "3" => "wed".to_owned(),
                    "4" => "thu".to_owned(),
                    "5" => "fri".to_owned(),
                    "6" => "sat".to_owned(),
                    "0" | "7" => "sun".to_owned(),
                    _ => text,
                };
            }
            let valid = match name {
                "hourCycle" => matches!(text.as_str(), "h11" | "h12" | "h23" | "h24"),
                "caseFirst" => matches!(text.as_str(), "upper" | "lower" | "false"),
                _ => locale::valid_type(&text),
            };
            if !valid {
                return Err(self.range_error("Invalid locale extension option"));
            }
            tag.set_keyword(key, &text);
        }
        tag.canonicalize_base();
        Ok(tag)
    }

    fn intl_locale_getter(&self, receiver: ObjectId, name: &str) -> Result<JsValue, JsError> {
        let IntlValue::Locale(tag) = self.intl_receiver(receiver)? else {
            return Err(JsError::type_error("Illegal invocation"));
        };
        let value = match name {
            "baseName" => Some(tag.base_name()),
            "language" => Some(tag.language.clone()),
            "script" => tag.script,
            "region" => tag.region,
            "variants" => (!tag.variants.is_empty()).then(|| tag.variants.join("-")),
            "calendar" => tag.keyword("ca"),
            "collation" => tag.keyword("co"),
            "firstDayOfWeek" => tag.keyword("fw"),
            "hourCycle" => tag.keyword("hc"),
            "caseFirst" => tag.keyword("kf"),
            "numberingSystem" => tag.keyword("nu"),
            "numeric" => {
                return Ok(JsValue::Boolean(
                    tag.keyword("kn").is_some_and(|s| s.is_empty()),
                ));
            }
            _ => None,
        };
        Ok(value.map_or(JsValue::Undefined, |text| JsValue::String(text.into())))
    }

    fn intl_locale_info(&mut self, receiver: ObjectId, name: &str) -> Result<JsValue, JsError> {
        let IntlValue::Locale(tag) = self.intl_receiver(receiver)? else {
            return Err(JsError::type_error("Illegal invocation"));
        };
        let list = match name {
            "getCalendars" => locale_info::calendars(&tag),
            "getCollations" => locale_info::collations(&tag),
            "getHourCycles" => locale_info::hour_cycles(&tag),
            "getNumberingSystems" => locale_info::numbering_systems(&tag),
            "getTimeZones" => {
                let Some(zones) = locale_info::time_zones(&tag) else {
                    return Ok(JsValue::Undefined);
                };
                zones
            }
            "getTextInfo" => {
                self.ensure_heap_capacity(1)?;
                let object = self.realm.create_ordinary_object();
                self.realm.set_property(
                    object,
                    "direction".into(),
                    JsValue::String(locale_info::text_direction(&tag).into()),
                );
                return Ok(JsValue::Object(object));
            }
            "getWeekInfo" => {
                let (first_day, weekend) = locale_info::week_info(&tag);
                let values = weekend
                    .into_iter()
                    .map(|day| JsValue::Number(f64::from(day)))
                    .collect::<Vec<_>>();
                self.ensure_heap_capacity(2)?;
                let array = self.create_array_from_values(&values)?;
                let object = self.realm.create_ordinary_object();
                self.realm.set_property(
                    object,
                    "firstDay".into(),
                    JsValue::Number(f64::from(first_day)),
                );
                self.realm
                    .set_property(object, "weekend".into(), JsValue::Object(array));
                return Ok(JsValue::Object(object));
            }
            _ => unreachable!("internal Intl.Locale info method"),
        };
        let values = list
            .into_iter()
            .map(|v| JsValue::String(v.into()))
            .collect::<Vec<_>>();
        Ok(JsValue::Object(self.create_array_from_values(&values)?))
    }

    fn intl_options_object(value: Option<&JsValue>) -> Result<Option<JsValue>, JsError> {
        match value {
            None | Some(JsValue::Undefined) => Ok(None),
            Some(JsValue::Object(_)) => Ok(value.cloned()),
            _ => Err(JsError::type_error("Intl options must be an object")),
        }
    }

    fn intl_get_option(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
        name: &str,
    ) -> Result<Option<JsValue>, JsError> {
        let Some(JsValue::Object(object)) = options else {
            return Ok(None);
        };
        let value = self.get_member(dom, *object, name)?;
        if matches!(value, JsValue::Undefined) {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }

    fn intl_string_option(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
        name: &str,
    ) -> Result<Option<String>, JsError> {
        match self.intl_get_option(dom, options, name)? {
            Some(value) => Ok(Some(self.to_string_value(dom, &value)?.to_lossy())),
            None => Ok(None),
        }
    }

    fn intl_boolean_option(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
        name: &str,
    ) -> Result<Option<bool>, JsError> {
        let Some(value) = self.intl_get_option(dom, options, name)? else {
            return Ok(None);
        };
        Ok(Some(value.is_truthy()))
    }

    fn intl_integer_option(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
        name: &str,
        minimum: u8,
        maximum: u8,
    ) -> Result<Option<u8>, JsError> {
        let Some(value) = self.intl_get_option(dom, options, name)? else {
            return Ok(None);
        };
        let number = self.to_number_value(dom, &value)?;
        if !number.is_finite() {
            return Err(self.range_error(&format!("{name} is not finite")));
        }
        if number < f64::from(minimum) || number > f64::from(maximum) {
            return Err(self.range_error(&format!("{name} is out of range")));
        }
        Ok(Some(number.floor() as u8))
    }

    pub(super) fn intl_compare_strings(
        &mut self,
        dom: &mut Dom,
        left: &JsString,
        right: &JsString,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<JsValue, JsError> {
        let IntlValue::Collator { options, .. } =
            self.intl_collator_options(dom, locales, options)?
        else {
            unreachable!()
        };
        Ok(JsValue::Number(match options.compare(left, right) {
            std::cmp::Ordering::Less => -1.0,
            std::cmp::Ordering::Equal => 0.0,
            std::cmp::Ordering::Greater => 1.0,
        }))
    }

    fn intl_collator_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<IntlValue, JsError> {
        let locales = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = self.intl_relative_options_object(options)?;
        let usage = self
            .intl_string_option(dom, &options, "usage")?
            .unwrap_or_else(|| "sort".into());
        if !matches!(usage.as_str(), "sort" | "search") {
            return Err(self.range_error("Invalid Collator usage"));
        }
        self.intl_relative_validate_matcher(dom, &options)?;
        let collation = self.intl_string_option(dom, &options, "collation")?;
        if collation
            .as_ref()
            .is_some_and(|value| !locale::valid_type(value))
        {
            return Err(self.range_error("Invalid collation type"));
        }
        let collation = collation.and_then(|value| {
            let mut tag = LocaleTag::parse("und")?;
            tag.set_keyword("co", &value);
            tag.keyword("co")
        });
        let numeric = self.intl_boolean_option(dom, &options, "numeric")?;
        let case_first = self.intl_string_option(dom, &options, "caseFirst")?;
        if case_first
            .as_deref()
            .is_some_and(|value| !matches!(value, "upper" | "lower" | "false"))
        {
            return Err(self.range_error("Invalid caseFirst"));
        }
        let sensitivity = self.intl_string_option(dom, &options, "sensitivity")?;
        if sensitivity
            .as_deref()
            .is_some_and(|value| !matches!(value, "base" | "accent" | "case" | "variant"))
        {
            return Err(self.range_error("Invalid sensitivity"));
        }
        let ignore_punctuation = self.intl_boolean_option(dom, &options, "ignorePunctuation")?;
        let options = CollatorInstance::new(
            &locales,
            CollatorRequestedOptions {
                usage,
                collation,
                numeric,
                case_first,
                sensitivity,
                ignore_punctuation,
            },
        )
        .ok_or_else(|| self.range_error("Collation data unavailable"))?;
        Ok(IntlValue::Collator {
            options,
            bound_compare: None,
        })
    }

    fn intl_number_format_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<NumberFormatOptions, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = self.intl_relative_options_object(options)?;
        let roots: Vec<_> = options
            .iter()
            .filter_map(|value| match value {
                JsValue::Object(id) => Some(*id),
                _ => None,
            })
            .collect();
        self.with_transient_roots(&roots, |runtime| {
            runtime.intl_number_format_options_inner(dom, &requested, &options)
        })
    }

    fn intl_number_format_options_inner(
        &mut self,
        dom: &mut Dom,
        requested: &[String],
        options: &Option<JsValue>,
    ) -> Result<NumberFormatOptions, JsError> {
        let lookup = self.intl_locale_matcher_lookup(dom, options)?;
        let numbering_option = self.intl_string_option(dom, options, "numberingSystem")?;
        if numbering_option
            .as_ref()
            .is_some_and(|numbering| !locale::valid_type(numbering))
        {
            return Err(self.range_error("Invalid numberingSystem"));
        }
        // SetNumberFormatUnitOptions: validate and read each property in the
        // specified order, including options not applicable to the chosen style.
        let style_name = self
            .intl_string_option(dom, options, "style")?
            .unwrap_or_else(|| "decimal".to_owned());
        if !matches!(
            style_name.as_str(),
            "decimal" | "percent" | "currency" | "unit"
        ) {
            return Err(self.range_error("Invalid number format style"));
        }
        let currency = self.intl_string_option(dom, options, "currency")?;
        if currency.is_none() && style_name == "currency" {
            return Err(JsError::type_error(
                "currency is required with style 'currency'",
            ));
        }
        if currency
            .as_ref()
            .is_some_and(|code| code.len() != 3 || !code.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            return Err(self.range_error("Invalid currency code"));
        }
        let currency_display_name = self
            .intl_string_option(dom, options, "currencyDisplay")?
            .unwrap_or_else(|| "symbol".to_owned());
        if !matches!(
            currency_display_name.as_str(),
            "symbol" | "code" | "name" | "narrowSymbol"
        ) {
            return Err(self.range_error("Invalid currencyDisplay"));
        }
        let currency_sign = self
            .intl_string_option(dom, options, "currencySign")?
            .unwrap_or_else(|| "standard".to_owned());
        if !matches!(currency_sign.as_str(), "standard" | "accounting") {
            return Err(self.range_error("Invalid currencySign"));
        }
        let unit = self.intl_string_option(dom, options, "unit")?;
        if unit.is_none() && style_name == "unit" {
            return Err(JsError::type_error("unit is required with style 'unit'"));
        }
        if unit
            .as_deref()
            .is_some_and(|unit| !unit_format::valid_unit(unit))
        {
            return Err(self.range_error("Invalid unit identifier"));
        }
        let unit_width = match self.intl_string_option(dom, options, "unitDisplay")? {
            None => UnitWidth::Short,
            Some(value) => {
                UnitWidth::parse(&value).ok_or_else(|| self.range_error("Invalid unitDisplay"))?
            }
        };
        let style = match style_name.as_str() {
            "decimal" => NumberStyle::Decimal,
            "percent" => NumberStyle::Percent,
            "currency" => {
                NumberStyle::Currency(currency.expect("required currency").to_ascii_uppercase())
            }
            "unit" => NumberStyle::Unit(unit.expect("required unit"), unit_width),
            _ => unreachable!(),
        };
        let currency_display = match currency_display_name.as_str() {
            "code" => CurrencyDisplay::Code,
            "symbol" => CurrencyDisplay::Symbol,
            "name" => CurrencyDisplay::Name,
            "narrowSymbol" => CurrencyDisplay::NarrowSymbol,
            _ => unreachable!(),
        };
        let currency_accounting = currency_sign == "accounting";
        let request = requested.iter().find_map(|request| {
            unit_format::match_locale(request, lookup).map(|base| (request, base))
        });
        let mut locale = request
            .as_ref()
            .map_or_else(|| "en-US".to_owned(), |(_, base)| base.clone());
        let extension = request
            .as_ref()
            .and_then(|(request, _)| relative_time::requested_numbering(request))
            .filter(|n| relative_time::numbering_digits(n).is_some());
        let numbering = numbering_option
            .as_deref()
            .filter(|n| relative_time::numbering_digits(n).is_some())
            .or(extension)
            .unwrap_or_else(|| unit_format::default_numbering(&locale))
            .to_owned();
        if extension.is_some_and(|n| n == numbering) {
            locale.push_str("-u-nu-");
            locale.push_str(&numbering);
        }

        let notation = match self
            .intl_string_option(dom, options, "notation")?
            .as_deref()
        {
            None | Some("standard") => NumberNotation::Standard,
            Some("compact") => NumberNotation::Compact,
            Some("scientific") => NumberNotation::Scientific,
            Some("engineering") => NumberNotation::Engineering,
            _ => return Err(self.range_error("Invalid NumberFormat notation")),
        };
        let (min_default, max_default) = match (&style, notation) {
            (NumberStyle::Currency(code), NumberNotation::Standard) => {
                let digits = currency_digits(code);
                (digits, digits)
            }
            (NumberStyle::Percent, _) => (0, 0),
            _ => (0, 3),
        };
        let digits =
            self.intl_number_digit_options(dom, options, min_default, max_default, notation)?;
        let compact_display = self
            .intl_string_option(dom, options, "compactDisplay")?
            .unwrap_or_else(|| "short".to_owned());
        if !matches!(compact_display.as_str(), "short" | "long") {
            return Err(self.range_error("Invalid compactDisplay"));
        }
        let long_compact = compact_display == "long";
        let default_grouping = if notation == NumberNotation::Compact {
            Grouping::Min2
        } else {
            Grouping::Auto
        };
        let use_grouping = match self.intl_get_option(dom, options, "useGrouping")? {
            None => default_grouping,
            Some(JsValue::Boolean(true)) => Grouping::Always,
            Some(value) if !value.is_truthy() => Grouping::Never,
            Some(value) => match self.to_string_value(dom, &value)?.to_lossy().as_str() {
                "true" | "false" => default_grouping,
                "auto" => Grouping::Auto,
                "always" => Grouping::Always,
                "min2" => Grouping::Min2,
                _ => return Err(self.range_error("Invalid useGrouping value")),
            },
        };
        let sign_display = match self
            .intl_string_option(dom, options, "signDisplay")?
            .as_deref()
        {
            None | Some("auto") => SignDisplay::Auto,
            Some("never") => SignDisplay::Never,
            Some("always") => SignDisplay::Always,
            Some("exceptZero") => SignDisplay::ExceptZero,
            Some("negative") => SignDisplay::Negative,
            _ => return Err(self.range_error("Invalid signDisplay")),
        };
        Ok(NumberFormatOptions {
            locale,
            numbering,
            style,
            notation,
            use_grouping,
            digits,
            currency_display,
            currency_accounting,
            long_compact,
            sign_display,
        })
    }

    fn intl_raw_number_option(
        &mut self,
        dom: &mut Dom,
        name: &str,
        value: &Option<JsValue>,
        minimum: u16,
        maximum: u16,
    ) -> Result<Option<u16>, JsError> {
        let Some(value) = value else {
            return Ok(None);
        };
        let number = self.to_number_value(dom, value)?;
        if !number.is_finite() || number < f64::from(minimum) || number > f64::from(maximum) {
            return Err(self.range_error(&format!("{name} is out of range")));
        }
        Ok(Some(number.floor() as u16))
    }

    /// ECMA-402 `SetNumberFormatDigitOptions`. Raw fraction/significant values
    /// are obtained before the remaining getters and converted only when
    /// needed by the selected rounding strategy. Their objects are pinned
    /// until the outer constructor's transient-root scope exits.
    fn intl_number_digit_options(
        &mut self,
        dom: &mut Dom,
        options: &Option<JsValue>,
        min_default: u8,
        mut max_default: u8,
        notation: NumberNotation,
    ) -> Result<NumberDigits, JsError> {
        let minimum_integer = self
            .intl_integer_option(dom, options, "minimumIntegerDigits", 1, 21)?
            .unwrap_or(1);
        let mut get_raw = |runtime: &mut Self, name| -> Result<Option<JsValue>, JsError> {
            let value = runtime.intl_get_option(dom, options, name)?;
            if let Some(JsValue::Object(id)) = value.as_ref() {
                runtime.transient_roots.push(*id);
            }
            Ok(value)
        };
        let min_fraction_input = get_raw(self, "minimumFractionDigits")?;
        let max_fraction_input = get_raw(self, "maximumFractionDigits")?;
        let min_significant_input = get_raw(self, "minimumSignificantDigits")?;
        let max_significant_input = get_raw(self, "maximumSignificantDigits")?;
        let increment_value = self.intl_get_option(dom, options, "roundingIncrement")?;
        let increment = self
            .intl_raw_number_option(dom, "roundingIncrement", &increment_value, 1, 5000)?
            .unwrap_or(1);
        if !matches!(
            increment,
            1 | 2 | 5 | 10 | 20 | 25 | 50 | 100 | 200 | 250 | 500 | 1000 | 2000 | 2500 | 5000
        ) {
            return Err(self.range_error("Invalid roundingIncrement"));
        }
        let mode = match self.intl_string_option(dom, options, "roundingMode")? {
            None => RoundingMode::HalfExpand,
            Some(value) => RoundingMode::parse(&value)
                .ok_or_else(|| self.range_error("Invalid roundingMode"))?,
        };
        let mut priority = match self.intl_string_option(dom, options, "roundingPriority")? {
            None => RoundingPriority::Auto,
            Some(value) => RoundingPriority::parse(&value)
                .ok_or_else(|| self.range_error("Invalid roundingPriority"))?,
        };
        let strip_if_integer = match self
            .intl_string_option(dom, options, "trailingZeroDisplay")?
            .as_deref()
        {
            None | Some("auto") => false,
            Some("stripIfInteger") => true,
            _ => return Err(self.range_error("Invalid trailingZeroDisplay")),
        };
        if increment != 1 {
            max_default = min_default;
        }
        let has_significant = min_significant_input.is_some() || max_significant_input.is_some();
        let has_fraction = min_fraction_input.is_some() || max_fraction_input.is_some();
        let (need_significant, need_fraction) = if priority == RoundingPriority::Auto {
            (
                has_significant,
                !(has_significant || notation == NumberNotation::Compact && !has_fraction),
            )
        } else {
            (true, true)
        };
        let mut significant = if need_significant {
            let min = self
                .intl_raw_number_option(
                    dom,
                    "minimumSignificantDigits",
                    &min_significant_input,
                    1,
                    21,
                )?
                .unwrap_or(1);
            let max = self
                .intl_raw_number_option(
                    dom,
                    "maximumSignificantDigits",
                    &max_significant_input,
                    min,
                    21,
                )?
                .unwrap_or(21);
            Some((min as u8, max as u8))
        } else {
            None
        };
        let mut fraction = if need_fraction {
            let min = self
                .intl_raw_number_option(dom, "minimumFractionDigits", &min_fraction_input, 0, 100)?
                .map(|v| v as u8);
            let max = self
                .intl_raw_number_option(dom, "maximumFractionDigits", &max_fraction_input, 0, 100)?
                .map(|v| v as u8);
            Some(match (min, max) {
                (None, None) => (min_default, max_default),
                (Some(min), None) => (min, max_default.max(min)),
                (None, Some(max)) => (min_default.min(max), max),
                (Some(min), Some(max)) if min <= max => (min, max),
                _ => {
                    return Err(
                        self.range_error("minimumFractionDigits exceeds maximumFractionDigits")
                    );
                }
            })
        } else {
            None
        };
        if !need_significant && !need_fraction {
            fraction = Some((0, 0));
            significant = Some((1, 2));
            priority = RoundingPriority::More;
        }
        if increment != 1 {
            if significant.is_some() || priority != RoundingPriority::Auto {
                return Err(JsError::type_error(
                    "roundingIncrement requires fraction-only rounding",
                ));
            }
            if fraction.is_some_and(|(min, max)| min != max) {
                return Err(
                    self.range_error("roundingIncrement requires equal fraction digit bounds")
                );
            }
        }
        Ok(NumberDigits {
            minimum_integer,
            fraction,
            significant,
            increment,
            mode,
            priority,
            strip_if_integer,
        })
    }

    fn intl_date_time_format_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<DateTimeFormatOptions, JsError> {
        self.intl_date_time_options_with_defaults(
            dom,
            locales,
            options,
            DateTimeDefaults::Constructor,
        )
    }

    fn intl_date_time_options_with_defaults(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
        defaults: DateTimeDefaults,
    ) -> Result<DateTimeFormatOptions, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = self.intl_relative_options_object(options)?;
        let roots: Vec<_> = options
            .iter()
            .filter_map(|value| match value {
                JsValue::Object(id) => Some(*id),
                _ => None,
            })
            .collect();
        self.with_transient_roots(&roots, |runtime| {
            runtime.intl_date_time_format_options_object(dom, &requested, &options, defaults)
        })
    }

    fn intl_date_time_format_options_object(
        &mut self,
        dom: &mut Dom,
        requested: &[String],
        options: &Option<JsValue>,
        defaults: DateTimeDefaults,
    ) -> Result<DateTimeFormatOptions, JsError> {
        use crate::runtime::builtins::temporal::time_zone::DateTimeZone;
        let lookup = self.intl_locale_matcher_lookup(dom, options)?;
        let calendar_option = self.intl_string_option(dom, options, "calendar")?;
        if calendar_option
            .as_deref()
            .is_some_and(|v| !locale::valid_type(v))
        {
            return Err(self.range_error("Invalid calendar"));
        }
        let numbering_option = self.intl_string_option(dom, options, "numberingSystem")?;
        if numbering_option
            .as_deref()
            .is_some_and(|v| !locale::valid_type(v))
        {
            return Err(self.range_error("Invalid numberingSystem"));
        }
        let hour12 = self.intl_boolean_option(dom, options, "hour12")?;
        let cycle_option = self.intl_string_option(dom, options, "hourCycle")?;
        if cycle_option
            .as_deref()
            .is_some_and(|v| date_format::hour_symbol(v).is_none())
        {
            return Err(self.range_error("Invalid hourCycle"));
        }
        let request = requested.iter().find_map(|request| {
            date_locale_data::match_locale(request, lookup).map(|base| (request, base))
        });
        let mut locale = request
            .as_ref()
            .map_or_else(|| "en-US".to_owned(), |(_, base)| base.clone());
        let extension = request
            .as_ref()
            .and_then(|(locale, _)| LocaleTag::parse(locale));
        let cal_extension = extension
            .as_ref()
            .and_then(|tag| tag.keyword("ca"))
            .and_then(|value| CalendarId::parse(&value))
            .map(CalendarId::name);
        let candidate = calendar_option
            .as_deref()
            .and_then(CalendarId::parse)
            .map(CalendarId::name)
            .or(cal_extension)
            .unwrap_or_else(|| date_locale_data::default_calendar(&locale));
        // Do not expose a calendar without actual language/calendar data.
        // ResolveLocale falls back to the locale default for unknown options.
        let (calendar, data) =
            if let Some(data) = date_locale_data::locale_calendar_data(&locale, candidate) {
                (candidate, data)
            } else {
                let default = date_locale_data::default_calendar(&locale);
                date_locale_data::locale_calendar_data(&locale, default)
                    .map(|data| (default, data))
                    .or_else(|| {
                        date_locale_data::locale_calendar_data(&locale, "gregory")
                            .map(|data| ("gregory", data))
                    })
                    .ok_or_else(|| self.range_error("Date locale data unavailable"))?
            };
        let nu_extension = extension
            .as_ref()
            .and_then(|tag| tag.keyword("nu"))
            .filter(|v| unit_format::numbering_digits(v).is_some());
        let numbering = numbering_option
            .as_deref()
            .filter(|v| unit_format::numbering_digits(v).is_some())
            .or(nu_extension.as_deref())
            .unwrap_or_else(|| date_locale_data::default_numbering(&locale))
            .to_owned();
        let hc_extension = extension
            .as_ref()
            .and_then(|tag| tag.keyword("hc"))
            .filter(|v| date_format::hour_symbol(v).is_some());
        let preferred = date_locale_data::preferred_hour_symbol(&locale);
        let hour_symbol = match hour12 {
            Some(true) => {
                if preferred == 'K' || locale.split('-').next() == Some("ja") {
                    'K'
                } else {
                    'h'
                }
            }
            Some(false) => {
                if preferred == 'k' {
                    'k'
                } else {
                    'H'
                }
            }
            None => cycle_option
                .as_deref()
                .or(hc_extension.as_deref())
                .and_then(date_format::hour_symbol)
                .unwrap_or(preferred),
        };
        let mut keys = Vec::new();
        if cal_extension == Some(calendar) {
            keys.push(("ca", calendar));
        }
        if hour12.is_none() && hc_extension.as_deref() == Some(date_format::hour_cycle(hour_symbol))
        {
            keys.push(("hc", date_format::hour_cycle(hour_symbol)));
        }
        if nu_extension.as_deref() == Some(numbering.as_str()) {
            keys.push(("nu", numbering.as_str()));
        }
        if !keys.is_empty() {
            locale.push_str("-u");
            for (key, value) in keys {
                locale.push('-');
                locale.push_str(key);
                locale.push('-');
                locale.push_str(value);
            }
        }
        let zone = if let DateTimeDefaults::Zoned(zone) = defaults {
            if self.intl_get_option(dom, options, "timeZone")?.is_some() {
                return Err(JsError::type_error(
                    "ZonedDateTime.toLocaleString does not accept a timeZone option",
                ));
            }
            zone
        } else {
            let time_zone = self
                .intl_string_option(dom, options, "timeZone")?
                .unwrap_or_else(|| "UTC".to_owned());
            DateTimeZone::parse(&time_zone).ok_or_else(|| self.range_error("Invalid timeZone"))?
        };
        let mut fields = Vec::new();
        for (name, symbol, values) in [
            ("weekday", 'E', &["short", "long", "narrow"][..]),
            ("era", 'G', &["short", "long", "narrow"][..]),
            ("year", 'y', &["numeric", "2-digit"][..]),
            (
                "month",
                'M',
                &["numeric", "2-digit", "short", "long", "narrow"][..],
            ),
            ("day", 'd', &["numeric", "2-digit"][..]),
            ("dayPeriod", 'B', &["short", "long", "narrow"][..]),
            ("hour", hour_symbol, &["numeric", "2-digit"][..]),
            ("minute", 'm', &["numeric", "2-digit"][..]),
            ("second", 's', &["numeric", "2-digit"][..]),
        ] {
            if let Some(value) = self.intl_string_option(dom, options, name)? {
                if !values.contains(&value.as_str()) {
                    return Err(self.range_error(&format!("Invalid {name}")));
                }
                let width = match value.as_str() {
                    "numeric" => 1,
                    "2-digit" => 2,
                    "short" => 3,
                    "long" => 4,
                    "narrow" => 5,
                    _ => unreachable!(),
                };
                fields.push(DateField { symbol, width });
            }
        }
        if let Some(width) =
            self.intl_integer_option(dom, options, "fractionalSecondDigits", 1, 3)?
        {
            fields.push(DateField { symbol: 'S', width });
        }
        if let Some(value) = self.intl_string_option(dom, options, "timeZoneName")? {
            let (symbol, width) = match value.as_str() {
                "short" => ('z', 1),
                "long" => ('z', 4),
                "shortOffset" => ('O', 1),
                "longOffset" => ('O', 4),
                "shortGeneric" => ('v', 1),
                "longGeneric" => ('v', 4),
                _ => return Err(self.range_error("Invalid timeZoneName")),
            };
            fields.push(DateField { symbol, width });
        }
        if self
            .intl_string_option(dom, options, "formatMatcher")?
            .is_some_and(|v| !matches!(v.as_str(), "basic" | "best fit"))
        {
            return Err(self.range_error("Invalid formatMatcher"));
        }
        let date_style = self.intl_string_option(dom, options, "dateStyle")?;
        if date_style
            .as_deref()
            .is_some_and(|v| !matches!(v, "full" | "long" | "medium" | "short"))
        {
            return Err(self.range_error("Invalid dateStyle"));
        }
        let time_style = self.intl_string_option(dom, options, "timeStyle")?;
        if time_style
            .as_deref()
            .is_some_and(|v| !matches!(v, "full" | "long" | "medium" | "short"))
        {
            return Err(self.range_error("Invalid timeStyle"));
        }
        if (defaults == DateTimeDefaults::Date && time_style.is_some())
            || (defaults == DateTimeDefaults::Time && date_style.is_some())
        {
            return Err(JsError::type_error(
                "Date method does not accept this style",
            ));
        }
        if !fields.is_empty() && (date_style.is_some() || time_style.is_some()) {
            return Err(JsError::type_error(
                "Cannot combine dateStyle or timeStyle with explicit components",
            ));
        }
        // Calendars without an era ignore era for their available formats, but
        // option validation above has already performed observable reads.
        if matches!(calendar, "dangi" | "chinese") {
            fields.retain(|f| f.kind() != Some(DateFieldKind::Era));
        }
        let decimal = date_locale_data::decimal_symbol(&locale, &numbering);
        if fields
            .iter()
            .any(|field| field.kind() == Some(DateFieldKind::Hour))
            && !date_pattern::hour_family(hour_symbol)
        {
            fields.retain(|field| field.kind() != Some(DateFieldKind::DayPeriod));
        }
        let requested_fields = std::sync::Arc::from(fields.clone());
        let pattern = if date_style.is_some() || time_style.is_some() {
            let date_tokens = date_style.as_deref().map_or_else(Vec::new, |style| {
                date_pattern::date_style(&data, calendar, style)
            });
            let time = time_style
                .as_deref()
                .and_then(|style| data.style("time", style))
                .map_or_else(Vec::new, date_pattern::parse);
            let old_fields = date_pattern::fields(&time);
            let mut desired = old_fields.clone();
            if let Some(field) = desired
                .iter_mut()
                .find(|f| f.kind() == Some(DateFieldKind::Hour))
            {
                let change_family = date_pattern::hour_family(field.symbol)
                    != date_pattern::hour_family(hour_symbol);
                field.symbol = hour_symbol;
                let time = if change_family {
                    date_pattern::components(&data, &desired, decimal)
                } else {
                    date_pattern::adapt(time, &old_fields, &desired)
                };
                if date_tokens.is_empty() {
                    time
                } else if time.is_empty() {
                    date_tokens
                } else {
                    date_pattern::join(
                        &data,
                        date_tokens,
                        time,
                        date_style.as_deref().unwrap_or("short"),
                    )
                }
            } else if date_tokens.is_empty() {
                time
            } else {
                date_tokens
            }
        } else {
            // Era and zone alone do not satisfy the required field group.
            // Add only the method's default fields, keeping expressly requested
            // components (e.g. time in Date.toLocaleDateString) intact.
            if !fields
                .iter()
                .copied()
                .any(|field| defaults.satisfies(field))
            {
                let mut symbols = Vec::with_capacity(6);
                if defaults != DateTimeDefaults::Time {
                    symbols.extend(['y', 'M', 'd']);
                }
                if matches!(
                    defaults,
                    DateTimeDefaults::Time | DateTimeDefaults::All | DateTimeDefaults::Zoned(_)
                ) {
                    symbols.extend([hour_symbol, 'm', 's']);
                }
                if matches!(defaults, DateTimeDefaults::Zoned(_)) {
                    symbols.push('z');
                }
                for symbol in symbols {
                    let field = DateField { symbol, width: 1 };
                    if !fields.iter().any(|old| old.kind() == field.kind()) {
                        fields.push(field);
                    }
                }
            }
            date_pattern::components_for_calendar(&data, calendar, &fields, decimal)
        };
        Ok(DateTimeFormatOptions {
            locale,
            calendar,
            numbering,
            zone,
            pattern: pattern.into(),
            data,
            date_style,
            time_style,
            requested_fields,
            hour_symbol,
        })
    }

    fn intl_plural_rules_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<PluralRulesOptions, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = self.intl_relative_options_object(options)?;
        let roots: Vec<_> = options
            .iter()
            .filter_map(|value| match value {
                JsValue::Object(id) => Some(*id),
                _ => None,
            })
            .collect();
        self.with_transient_roots(&roots, |runtime| {
            runtime.intl_relative_validate_matcher(dom, &options)?;
            let locale = requested
                .iter()
                .find_map(|locale| plural_rules::match_locale(locale))
                .unwrap_or_else(|| "en-US".to_owned());
            let ordinal = match runtime
                .intl_string_option(dom, &options, "type")?
                .as_deref()
            {
                None | Some("cardinal") => false,
                Some("ordinal") => true,
                _ => return Err(runtime.range_error("Invalid plural rules type")),
            };
            let notation = match runtime
                .intl_string_option(dom, &options, "notation")?
                .as_deref()
            {
                None | Some("standard") => NumberNotation::Standard,
                Some("compact") => NumberNotation::Compact,
                Some("scientific") => NumberNotation::Scientific,
                Some("engineering") => NumberNotation::Engineering,
                _ => return Err(runtime.range_error("Invalid PluralRules notation")),
            };
            // Unlike NumberFormat, PluralRules reads compactDisplay before
            // SetNumberFormatDigitOptions, even if notation is not compact.
            let long_compact = match runtime
                .intl_string_option(dom, &options, "compactDisplay")?
                .as_deref()
            {
                None | Some("short") => false,
                Some("long") => true,
                _ => return Err(runtime.range_error("Invalid compactDisplay")),
            };
            let digits = runtime.intl_number_digit_options(dom, &options, 0, 3, notation)?;
            Ok(PluralRulesOptions {
                locale,
                ordinal,
                notation,
                long_compact,
                digits,
            })
        })
    }

    fn intl_segmenter_options(
        &mut self,
        dom: &mut Dom,
        locales: Option<&JsValue>,
        options: Option<&JsValue>,
    ) -> Result<SegmenterOptions, JsError> {
        let requested = self.intl_canonicalize_locale_list(dom, locales)?;
        let options = Self::intl_options_object(options)?;
        let lookup = self.intl_locale_matcher_lookup(dom, &options)?;
        let locale = requested
            .iter()
            .find_map(|locale| date_locale_data::match_locale(locale, lookup))
            .unwrap_or_else(|| "en-US".to_owned());
        let granularity = match self
            .intl_string_option(dom, &options, "granularity")?
            .as_deref()
        {
            None | Some("grapheme") => Granularity::Grapheme,
            Some("word") => Granularity::Word,
            Some("sentence") => Granularity::Sentence,
            Some(_) => return Err(self.range_error("Invalid segmentation granularity")),
        };
        let content_locale = locale
            .parse::<icu_locale::LanguageIdentifier>()
            .map_err(|_| self.range_error("Invalid segmenter locale"))?;
        let provider = match granularity {
            Granularity::Grapheme => SegmenterProvider::Grapheme,
            Granularity::Word => {
                let mut options = WordBreakOptions::default();
                options.content_locale = Some(&content_locale);
                SegmenterProvider::Word(Rc::new(
                    WordSegmenter::try_new_dictionary(options)
                        .map_err(|_| self.range_error("Word segmentation data unavailable"))?,
                ))
            }
            Granularity::Sentence => {
                let mut options = SentenceBreakOptions::default();
                options.content_locale = Some(&content_locale);
                SegmenterProvider::Sentence(Rc::new(
                    SentenceSegmenter::try_new(options)
                        .map_err(|_| self.range_error("Sentence segmentation data unavailable"))?,
                ))
            }
        };
        Ok(SegmenterOptions {
            locale,
            granularity,
            provider,
        })
    }

    fn intl_resolved_options(&mut self, value: &IntlValue) -> Result<JsValue, JsError> {
        let object = self.realm.create_ordinary_object();
        macro_rules! set {
            ($name:expr, $value:expr $(,)?) => {
                self.realm.set_property(object, $name.to_owned(), $value)
            };
        }
        match value {
            IntlValue::DurationFormat(options) => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!(
                    "numberingSystem",
                    JsValue::String(options.numbering.clone().into())
                );
                set!("style", JsValue::String(options.style.name().into()));
                for (index, name) in duration_format::UNIT_NAMES.iter().enumerate() {
                    let unit = options.units[index];
                    set!(*name, JsValue::String(unit.style.name().into()));
                    set!(
                        &format!("{name}Display"),
                        JsValue::String(if unit.always { "always" } else { "auto" }.into())
                    );
                }
                if let Some(digits) = options.fractional_digits {
                    set!("fractionalDigits", JsValue::Number(f64::from(digits)));
                }
            }
            IntlValue::ListFormat(options) => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!("type", JsValue::String(options.kind.name().into()));
                set!("style", JsValue::String(options.style.name().into()));
            }
            IntlValue::DisplayNames(options) => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!("style", JsValue::String(options.style.name().into()));
                set!("type", JsValue::String(options.kind.name().into()));
                set!(
                    "fallback",
                    JsValue::String(
                        if options.fallback_code {
                            "code"
                        } else {
                            "none"
                        }
                        .into()
                    )
                );
                if options.kind == DisplayKind::Language {
                    set!(
                        "languageDisplay",
                        JsValue::String(
                            if options.dialect {
                                "dialect"
                            } else {
                                "standard"
                            }
                            .into()
                        )
                    );
                }
            }
            IntlValue::Collator { options, .. } => {
                let options = &options.resolved;
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!("usage", JsValue::String(options.usage.clone().into()));
                set!(
                    "sensitivity",
                    JsValue::String(options.sensitivity.clone().into())
                );
                set!(
                    "ignorePunctuation",
                    JsValue::Boolean(options.ignore_punctuation)
                );
                set!(
                    "collation",
                    JsValue::String(options.collation.clone().into())
                );
                set!("numeric", JsValue::Boolean(options.numeric));
                set!(
                    "caseFirst",
                    JsValue::String(options.case_first.clone().into())
                );
            }
            IntlValue::NumberFormat { options, .. } => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!(
                    "numberingSystem",
                    JsValue::String(options.numbering.clone().into())
                );
                let style = match &options.style {
                    NumberStyle::Decimal => "decimal",
                    NumberStyle::Percent => "percent",
                    NumberStyle::Currency(_) => "currency",
                    NumberStyle::Unit(..) => "unit",
                };
                set!("style", JsValue::String(style.into()));
                if let NumberStyle::Currency(code) = &options.style {
                    set!("currency", JsValue::String(code.clone().into()));
                    set!(
                        "currencyDisplay",
                        JsValue::String(match options.currency_display {
                            CurrencyDisplay::Symbol => "symbol".into(),
                            CurrencyDisplay::Code => "code".into(),
                            CurrencyDisplay::Name => "name".into(),
                            CurrencyDisplay::NarrowSymbol => "narrowSymbol".into(),
                        }),
                    );
                    set!(
                        "currencySign",
                        JsValue::String(
                            if options.currency_accounting {
                                "accounting"
                            } else {
                                "standard"
                            }
                            .into()
                        )
                    );
                }
                if let NumberStyle::Unit(unit, width) = &options.style {
                    set!("unit", JsValue::String(unit.clone().into()));
                    set!("unitDisplay", JsValue::String(width.name().into()));
                }
                set!(
                    "minimumIntegerDigits",
                    JsValue::Number(f64::from(options.digits.minimum_integer)),
                );
                if let Some((min, max)) = options.digits.fraction {
                    set!("minimumFractionDigits", JsValue::Number(f64::from(min)));
                    set!("maximumFractionDigits", JsValue::Number(f64::from(max)));
                }
                if let Some((min, max)) = options.digits.significant {
                    set!("minimumSignificantDigits", JsValue::Number(f64::from(min)));
                    set!("maximumSignificantDigits", JsValue::Number(f64::from(max)));
                }
                set!(
                    "useGrouping",
                    options
                        .use_grouping
                        .name()
                        .map_or(JsValue::Boolean(false), |name| JsValue::String(name.into()))
                );
                set!(
                    "notation",
                    JsValue::String(
                        match options.notation {
                            NumberNotation::Standard => "standard",
                            NumberNotation::Compact => "compact",
                            NumberNotation::Scientific => "scientific",
                            NumberNotation::Engineering => "engineering",
                        }
                        .into(),
                    ),
                );
                if options.notation == NumberNotation::Compact {
                    set!(
                        "compactDisplay",
                        JsValue::String(
                            if options.long_compact {
                                "long"
                            } else {
                                "short"
                            }
                            .into()
                        )
                    );
                }
                let sign_display = match options.sign_display {
                    SignDisplay::Auto => "auto",
                    SignDisplay::Never => "never",
                    SignDisplay::Always => "always",
                    SignDisplay::ExceptZero => "exceptZero",
                    SignDisplay::Negative => "negative",
                };
                set!("signDisplay", JsValue::String(sign_display.into()));
                set!(
                    "roundingIncrement",
                    JsValue::Number(f64::from(options.digits.increment))
                );
                set!(
                    "roundingMode",
                    JsValue::String(options.digits.mode.name().into())
                );
                set!(
                    "roundingPriority",
                    JsValue::String(options.digits.priority.name().into())
                );
                set!(
                    "trailingZeroDisplay",
                    JsValue::String(
                        if options.digits.strip_if_integer {
                            "stripIfInteger"
                        } else {
                            "auto"
                        }
                        .into()
                    )
                );
            }
            IntlValue::DateTimeFormat { options, .. } => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!("calendar", JsValue::String(options.calendar.into()));
                set!(
                    "numberingSystem",
                    JsValue::String(options.numbering.clone().into())
                );
                set!(
                    "timeZone",
                    JsValue::String(
                        options
                            .zone
                            .name()
                            .expect("resolved IANA or offset timezone")
                            .into()
                    )
                );
                let fields = date_pattern::fields(&options.pattern);
                if let Some(hour) = fields
                    .iter()
                    .find(|f| f.kind() == Some(DateFieldKind::Hour))
                {
                    set!(
                        "hourCycle",
                        JsValue::String(date_format::hour_cycle(hour.symbol).into())
                    );
                    set!(
                        "hour12",
                        JsValue::Boolean(date_pattern::hour_family(hour.symbol))
                    );
                }
                if options.date_style.is_none() && options.time_style.is_none() {
                    for kind in [
                        DateFieldKind::Weekday,
                        DateFieldKind::Era,
                        DateFieldKind::Year,
                        DateFieldKind::Month,
                        DateFieldKind::Day,
                        DateFieldKind::DayPeriod,
                        DateFieldKind::Hour,
                        DateFieldKind::Minute,
                        DateFieldKind::Second,
                        DateFieldKind::Fraction,
                        DateFieldKind::Zone,
                    ] {
                        if let Some(field) = fields.iter().find(|field| field.kind() == Some(kind))
                        {
                            if kind == DateFieldKind::Fraction {
                                set!(
                                    "fractionalSecondDigits",
                                    JsValue::Number(f64::from(field.width))
                                );
                            } else if let Some((name, value)) = date_format::field_style(*field) {
                                set!(name, JsValue::String(value.into()));
                            }
                        }
                    }
                }
                if let Some(style) = &options.date_style {
                    set!("dateStyle", JsValue::String(style.clone().into()));
                }
                if let Some(style) = &options.time_style {
                    set!("timeStyle", JsValue::String(style.clone().into()));
                }
            }
            IntlValue::PluralRules(options) => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!(
                    "type",
                    JsValue::String(
                        if options.ordinal {
                            "ordinal"
                        } else {
                            "cardinal"
                        }
                        .into()
                    )
                );
                set!(
                    "notation",
                    JsValue::String(
                        match options.notation {
                            NumberNotation::Standard => "standard",
                            NumberNotation::Compact => "compact",
                            NumberNotation::Scientific => "scientific",
                            NumberNotation::Engineering => "engineering",
                        }
                        .into()
                    )
                );
                if options.notation == NumberNotation::Compact {
                    set!(
                        "compactDisplay",
                        JsValue::String(
                            if options.long_compact {
                                "long"
                            } else {
                                "short"
                            }
                            .into()
                        )
                    );
                }
                set!(
                    "minimumIntegerDigits",
                    JsValue::Number(f64::from(options.digits.minimum_integer))
                );
                if let Some((minimum, maximum)) = options.digits.fraction {
                    set!("minimumFractionDigits", JsValue::Number(f64::from(minimum)));
                    set!("maximumFractionDigits", JsValue::Number(f64::from(maximum)));
                }
                if let Some((minimum, maximum)) = options.digits.significant {
                    set!(
                        "minimumSignificantDigits",
                        JsValue::Number(f64::from(minimum))
                    );
                    set!(
                        "maximumSignificantDigits",
                        JsValue::Number(f64::from(maximum))
                    );
                }
                let categories: Vec<_> = plural_rules::categories(&options.locale, options.ordinal)
                    .into_iter()
                    .map(|category| JsValue::String(category.into()))
                    .collect();
                let array = self.with_transient_roots(&[object], |runtime| {
                    runtime.create_array_from_values(&categories)
                })?;
                set!("pluralCategories", JsValue::Object(array));
                set!(
                    "roundingIncrement",
                    JsValue::Number(f64::from(options.digits.increment))
                );
                set!(
                    "roundingMode",
                    JsValue::String(options.digits.mode.name().into())
                );
                set!(
                    "roundingPriority",
                    JsValue::String(options.digits.priority.name().into())
                );
                set!(
                    "trailingZeroDisplay",
                    JsValue::String(
                        if options.digits.strip_if_integer {
                            "stripIfInteger"
                        } else {
                            "auto"
                        }
                        .into()
                    )
                );
            }
            IntlValue::RelativeTimeFormat(options) => {
                set!(
                    "locale",
                    JsValue::String(options.resolved_locale.clone().into())
                );
                set!("style", JsValue::String(options.style.name().into()));
                set!(
                    "numeric",
                    JsValue::String(if options.auto { "auto" } else { "always" }.into())
                );
                set!(
                    "numberingSystem",
                    JsValue::String(options.numbering.clone().into())
                );
            }
            IntlValue::Segmenter(options) => {
                set!("locale", JsValue::String(options.locale.clone().into()));
                set!(
                    "granularity",
                    JsValue::String(
                        match options.granularity {
                            Granularity::Grapheme => "grapheme",
                            Granularity::Word => "word",
                            Granularity::Sentence => "sentence",
                        }
                        .into(),
                    ),
                );
            }
            IntlValue::Locale(_)
            | IntlValue::Segments { .. }
            | IntlValue::SegmentIterator { .. } => {
                return Err(JsError::type_error("Illegal invocation"));
            }
        }
        Ok(JsValue::Object(object))
    }

    /// The callable an accessor such as `format` or `compare` returns: its
    /// receiver is captured now, so extracting the method keeps working.
    fn intl_bound_function(
        &mut self,
        receiver: ObjectId,
        operation: IntlOp,
        name: &str,
        arity: usize,
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let function_prototype = self.realm.function_prototype();
        let function = self.realm.allocate_host(
            Some(function_prototype),
            ObjectHost::BoundFunction {
                function: NativeFunction::Intl(operation),
                receiver,
            },
        );
        self.realm.install_function_metadata(function, name, arity);
        Ok(JsValue::Object(function))
    }

    fn intl_range_parts_array(
        &mut self,
        parts: Vec<number_range::RangePart>,
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(parts.len().saturating_add(1))?;
        self.with_transient_roots(&[], |runtime| {
            let mut values = Vec::with_capacity(parts.len());
            for (kind, value, source) in parts {
                let object = runtime.realm.create_ordinary_object();
                runtime.transient_roots.push(object);
                for (key, text) in [
                    ("type", kind),
                    ("value", value),
                    ("source", source.to_owned()),
                ] {
                    runtime.realm.set_property(
                        object,
                        key.to_owned(),
                        JsValue::String(text.into()),
                    );
                }
                values.push(JsValue::Object(object));
            }
            Ok(JsValue::Object(runtime.create_array_from_values(&values)?))
        })
    }

    fn intl_parts_array(&mut self, parts: Vec<(String, String)>) -> Result<JsValue, JsError> {
        // All part allocation and property writes below are infallible realm
        // operations, so no collection occurs until the array is allocated.
        self.ensure_heap_capacity(parts.len().saturating_add(1))?;
        let mut values = Vec::with_capacity(parts.len());
        for (kind, value) in parts {
            let object = self.realm.create_ordinary_object();
            self.realm
                .set_property(object, "type".to_owned(), JsValue::String(kind.into()));
            self.realm
                .set_property(object, "value".to_owned(), JsValue::String(value.into()));
            values.push(JsValue::Object(object));
        }
        let array = self.create_array_from_values(&values)?;
        Ok(JsValue::Object(array))
    }

    fn intl_segment_data(&mut self, input: &JsString, entry: &IntlSegment) -> ObjectId {
        let object = self.realm.create_ordinary_object();
        self.realm.set_property(
            object,
            "segment".to_owned(),
            JsValue::String(entry.segment.clone()),
        );
        self.realm.set_property(
            object,
            "index".to_owned(),
            JsValue::Number(entry.index as f64),
        );
        self.realm
            .set_property(object, "input".to_owned(), JsValue::String(input.clone()));
        if let Some(word_like) = entry.word_like {
            self.realm
                .set_property(object, "isWordLike".to_owned(), JsValue::Boolean(word_like));
        }
        object
    }

    fn intl_segments_iterator(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let (input, entries) = match self.intl_receiver(receiver)? {
            IntlValue::Segments { input, entries } => (input, entries),
            _ => return Err(JsError::type_error("Illegal invocation")),
        };
        let prototype = self.realm.intl_prototype(IntlKind::SegmentIterator);
        self.ensure_heap_capacity(1)?;
        let object = self.realm.allocate_host(
            Some(prototype),
            ObjectHost::Intl(Box::new(IntlValue::SegmentIterator {
                input,
                entries,
                index: 0,
            })),
        );
        Ok(JsValue::Object(object))
    }

    fn intl_segment_iterator_next(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity_with_values(2, &[JsValue::Object(receiver)])?;
        let (input, entry) = match self.realm.host_mut(receiver) {
            Some(ObjectHost::Intl(value)) => match value.as_mut() {
                IntlValue::SegmentIterator {
                    input,
                    entries,
                    index,
                } => {
                    if *index >= entries.len() {
                        return Ok(self.intl_iterator_result(JsValue::Undefined, true));
                    }
                    let entry = entries[*index].clone();
                    *index += 1;
                    (input.clone(), entry)
                }
                _ => return Err(JsError::type_error("Illegal invocation")),
            },
            _ => return Err(JsError::type_error("Illegal invocation")),
        };
        let data = self.intl_segment_data(&input, &entry);
        Ok(self.intl_iterator_result(JsValue::Object(data), false))
    }

    fn intl_iterator_result(&mut self, value: JsValue, done: bool) -> JsValue {
        let object = self.realm.create_ordinary_object();
        self.realm.set_property(object, "value".to_owned(), value);
        self.realm
            .set_property(object, "done".to_owned(), JsValue::Boolean(done));
        JsValue::Object(object)
    }

    fn intl_segments_to_array(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let (input, entries) = match self.intl_receiver(receiver)? {
            IntlValue::Segments { input, entries } => (input, entries),
            _ => return Err(JsError::type_error("Illegal invocation")),
        };
        self.ensure_heap_capacity(entries.len().saturating_add(1))?;
        let mut values = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            let object = self.intl_segment_data(&input, entry);
            values.push(JsValue::Object(object));
        }
        let array = self.create_array_from_values(&values)?;
        Ok(JsValue::Object(array))
    }

    fn intl_segments_containing(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let (input, entries) = match self.intl_receiver(receiver)? {
            IntlValue::Segments { input, entries } => (input, entries),
            _ => return Err(JsError::type_error("Illegal invocation")),
        };
        let number = self.intl_to_number(dom, arguments.first())?;
        // ToIntegerOrInfinity: NaN is +0, so `containing()` starts at index 0.
        let index = if number.is_nan() { 0.0 } else { number.trunc() };
        if index < 0.0 || index >= input.len() as f64 {
            return Ok(JsValue::Undefined);
        }
        let index = index as usize;
        let Some(entry) = entries
            .partition_point(|entry| entry.index <= index)
            .checked_sub(1)
            .and_then(|i| entries.get(i))
            .filter(|entry| index < entry.end())
        else {
            return Ok(JsValue::Undefined);
        };
        self.ensure_heap_capacity(1)?;
        let object = self.intl_segment_data(&input, entry);
        Ok(JsValue::Object(object))
    }

    /// Date's locale methods preserve the original epoch and use the actual
    /// timezone, locale and ECMA-402 default field group.
    pub(super) fn intl_date_to_locale_string(
        &mut self,
        dom: &mut Dom,
        milliseconds: f64,
        function: NativeFunction,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(input) = DateTimeInput::legacy(milliseconds) else {
            return Ok(JsValue::String("Invalid Date".into()));
        };
        let defaults = match function {
            NativeFunction::DateToLocaleDateString => DateTimeDefaults::Date,
            NativeFunction::DateToLocaleTimeString => DateTimeDefaults::Time,
            _ => DateTimeDefaults::All,
        };
        let options = self.intl_date_time_options_with_defaults(
            dom,
            arguments.first(),
            arguments.get(1),
            defaults,
        )?;
        let parts = self.date_time_format_parts(&options, input)?;
        Ok(JsValue::String(
            parts
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>()
                .into(),
        ))
    }

    /// `ZonedDateTime`'s locale method uses its own timezone (never one from the
    /// options bag). It formats the actual instant without converting to a
    /// plain wall time or losing fractional epoch precision.
    pub(super) fn intl_zoned_to_locale_string(
        &mut self,
        dom: &mut Dom,
        nanos: i128,
        calendar: CalendarId,
        zone: super::temporal::time_zone::DateTimeZone,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let options = self.intl_date_time_options_with_defaults(
            dom,
            arguments.first(),
            arguments.get(1),
            DateTimeDefaults::Zoned(zone),
        )?;
        if calendar != CalendarId::Iso && calendar.name() != options.calendar {
            return Err(self.range_error("Temporal and formatter calendars disagree"));
        }
        let parts = self.date_time_format_parts(
            &options,
            DateTimeInput {
                epoch_nanos: nanos,
                is_plain: false,
            },
        )?;
        Ok(JsValue::String(
            parts
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>()
                .into(),
        ))
    }

    /// Duration locale formatting uses the intrinsic `DurationFormat` data and
    /// the existing actual Duration record, never call a tainted global.
    pub(super) fn intl_duration_to_locale_string(
        &mut self,
        dom: &mut Dom,
        record: super::temporal::duration::DurationRecord,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let options = self.intl_duration_options(dom, arguments.first(), arguments.get(1))?;
        let parts = options
            .parts(record)
            .ok_or_else(|| self.range_error("Duration formatting data unavailable"))?;
        Ok(JsValue::String(
            parts
                .iter()
                .map(|(_, value, _)| value.as_str())
                .collect::<String>()
                .into(),
        ))
    }

    /// Temporal locale methods use the intrinsic `DateTimeFormat` pipeline,
    /// preserving validated calendar slots and observable option reads.
    pub(super) fn intl_temporal_to_locale_string(
        &mut self,
        dom: &mut Dom,
        value: TemporalValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let defaults = match value {
            TemporalValue::Instant(_) => DateTimeDefaults::All,
            TemporalValue::PlainTime(_) => DateTimeDefaults::Time,
            _ => DateTimeDefaults::Constructor,
        };
        let options = self.intl_date_time_options_with_defaults(
            dom,
            arguments.first(),
            arguments.get(1),
            defaults,
        )?;
        // The Temporal date-only locale methods use date-only required fields. In
        // contrast, a general DateTimeFormat may ignore an inapplicable time
        // style when formatting these values with a date style.
        if options.time_style.is_some()
            && matches!(
                value,
                TemporalValue::PlainDate(_)
                    | TemporalValue::PlainYearMonth(_)
                    | TemporalValue::PlainMonthDay(_)
            )
        {
            return Err(JsError::type_error(
                "timeStyle is invalid for this Temporal date type",
            ));
        }
        let (options, input) = if let TemporalValue::Instant(nanos) = value {
            // Instant.toLocaleString has the same field/default selection
            // as legacy Date.toLocaleString, but retain the real nanos and
            // the formatter's resolved timezone instead of converting Date.
            (
                options,
                DateTimeInput {
                    epoch_nanos: nanos,
                    is_plain: false,
                },
            )
        } else {
            self.date_time_format_record(&options, DateTimeFormattable::Temporal(value))?
        };
        let parts = self.date_time_format_parts(&options, input)?;
        Ok(JsValue::String(
            parts
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>()
                .into(),
        ))
    }

    fn date_time_formattable(
        &mut self,
        dom: &mut Dom,
        value: Option<&JsValue>,
        default_now: bool,
    ) -> Result<DateTimeFormattable, JsError> {
        if default_now && matches!(value, None | Some(JsValue::Undefined)) {
            return Ok(DateTimeFormattable::Number(Self::now_ms()));
        }
        if let Some(JsValue::Object(object)) = value
            && let Some(value) = self.temporal_host(*object)
            && !matches!(value, TemporalValue::Duration(_))
        {
            return Ok(DateTimeFormattable::Temporal(value));
        }
        Ok(DateTimeFormattable::Number(
            self.intl_to_number(dom, value)?,
        ))
    }

    /// `HandleDateTimeValue` derives a type-specific format and exact epoch
    /// nanoseconds. Plain wall values intentionally ignore the timezone and
    /// are never clipped to the legacy Date range.
    fn date_time_format_record(
        &mut self,
        options: &DateTimeFormatOptions,
        value: DateTimeFormattable,
    ) -> Result<(DateTimeFormatOptions, DateTimeInput), JsError> {
        let DateTimeFormattable::Temporal(temporal) = value else {
            let DateTimeFormattable::Number(number) = value else {
                unreachable!()
            };
            let input = DateTimeInput::legacy(number)
                .ok_or_else(|| self.range_error("Invalid time value"))?;
            return Ok((options.clone(), input));
        };
        let noon = IsoTime {
            hour: 12,
            ..MIDNIGHT
        };
        let (kind, epoch_nanos) = match temporal {
            TemporalValue::Instant(nanos) => (TemporalFormatKind::Instant, nanos),
            TemporalValue::PlainDate(date) => (
                TemporalFormatKind::Date,
                datetime_epoch_nanos(IsoDateTime {
                    date: date.iso,
                    time: noon,
                }),
            ),
            TemporalValue::PlainDateTime(datetime) => (
                TemporalFormatKind::DateTime,
                datetime_epoch_nanos(datetime.iso()),
            ),
            TemporalValue::PlainTime(time) => (
                TemporalFormatKind::Time,
                datetime_epoch_nanos(IsoDateTime {
                    date: IsoDate {
                        year: 1970,
                        month: 1,
                        day: 1,
                    },
                    time,
                }),
            ),
            TemporalValue::PlainYearMonth(date) => (
                TemporalFormatKind::YearMonth,
                datetime_epoch_nanos(IsoDateTime {
                    date: date.iso,
                    time: noon,
                }),
            ),
            TemporalValue::PlainMonthDay(date) => (
                TemporalFormatKind::MonthDay,
                datetime_epoch_nanos(IsoDateTime {
                    date: date.iso,
                    time: noon,
                }),
            ),
            _ => return Err(JsError::type_error("Unsupported Temporal format type")),
        };
        if let Some(calendar) = value.calendar() {
            let iso_compatible = calendar == CalendarId::Iso
                && matches!(
                    kind,
                    TemporalFormatKind::Date | TemporalFormatKind::DateTime
                );
            if calendar.name() != options.calendar && !iso_compatible {
                return Err(self.range_error("Temporal and formatter calendars disagree"));
            }
        }
        let options = date_format::temporal_options(options, kind)
            .ok_or_else(|| JsError::type_error("No format fields overlap this Temporal type"))?;
        Ok((
            options,
            DateTimeInput {
                epoch_nanos,
                is_plain: kind != TemporalFormatKind::Instant,
            },
        ))
    }

    fn date_time_format_parts(
        &mut self,
        options: &DateTimeFormatOptions,
        input: DateTimeInput,
    ) -> Result<Vec<(String, String)>, JsError> {
        date_format::parts(options, input).ok_or_else(|| self.range_error("Invalid time value"))
    }
}

impl Realm {
    /// Install the `Intl` namespace, its constructors and prototypes.
    pub(crate) fn install_intl(&mut self) {
        let object_prototype = self.object_prototype();
        let function_prototype = self.function_prototype();
        let namespace = self.create_object(Some(object_prototype));
        for kind in IntlKind::CLASSES {
            let prototype = self.create_object(Some(object_prototype));
            self.intl_prototypes.insert(kind, prototype);
            let constructor =
                self.allocate_host(Some(function_prototype), ObjectHost::IntlConstructor(kind));
            if matches!(kind, IntlKind::NumberFormat | IntlKind::DateTimeFormat) {
                self.intl_legacy_constructors.insert(kind, constructor);
            }
            self.install_function_metadata(
                constructor,
                kind.name(),
                match kind {
                    IntlKind::Locale => 1,
                    IntlKind::DisplayNames => 2,
                    _ => 0,
                },
            );
            self.define_property(
                constructor,
                "prototype",
                frozen_data(JsValue::Object(prototype)),
            );
            self.define_property(
                prototype,
                "constructor",
                builtin_data(JsValue::Object(constructor)),
            );
            let tag = format!("Intl.{}", kind.name());
            self.install_intl_tag(prototype, &tag);
            if kind != IntlKind::Locale {
                self.install_intl_static(
                    constructor,
                    if kind == IntlKind::RelativeTimeFormat {
                        IntlOp::RelativeSupportedLocalesOf
                    } else if kind == IntlKind::DurationFormat {
                        IntlOp::DurationSupportedLocalesOf
                    } else if kind == IntlKind::DisplayNames {
                        IntlOp::DisplaySupportedLocalesOf
                    } else if kind == IntlKind::ListFormat {
                        IntlOp::ListSupportedLocalesOf
                    } else if kind == IntlKind::Collator {
                        IntlOp::CollatorSupportedLocalesOf
                    } else if kind == IntlKind::DateTimeFormat {
                        IntlOp::DateSupportedLocalesOf
                    } else if kind == IntlKind::NumberFormat {
                        IntlOp::NumberSupportedLocalesOf
                    } else if kind == IntlKind::PluralRules {
                        IntlOp::PluralRulesSupportedLocalesOf
                    } else {
                        IntlOp::SupportedLocalesOf
                    },
                    "supportedLocalesOf",
                    1,
                );
            }
            self.install_intl_members(kind, prototype);
            self.define_property(
                namespace,
                kind.name(),
                builtin_data(JsValue::Object(constructor)),
            );
        }
        for kind in [IntlKind::Segments, IntlKind::SegmentIterator] {
            let prototype = self.create_object(Some(object_prototype));
            self.intl_prototypes.insert(kind, prototype);
            self.install_intl_members(kind, prototype);
        }
        self.install_intl_static(
            namespace,
            IntlOp::GetCanonicalLocales,
            "getCanonicalLocales",
            1,
        );
        self.install_intl_static(namespace, IntlOp::SupportedValuesOf, "supportedValuesOf", 1);
        self.install_intl_tag(namespace, "Intl");
        let global = self.global_object();
        self.define_property(global, "Intl", builtin_data(JsValue::Object(namespace)));
    }

    fn install_intl_members(&mut self, kind: IntlKind, prototype: ObjectId) {
        match kind {
            IntlKind::DurationFormat => {
                self.install_intl_method(prototype, IntlOp::DurationFormat, "format", 1);
                self.install_intl_method(
                    prototype,
                    IntlOp::DurationFormatToParts,
                    "formatToParts",
                    1,
                );
                self.install_intl_method(
                    prototype,
                    IntlOp::DurationResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::DisplayNames => {
                self.install_intl_method(prototype, IntlOp::DisplayOf, "of", 1);
                self.install_intl_method(
                    prototype,
                    IntlOp::DisplayResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::ListFormat => {
                self.install_intl_method(prototype, IntlOp::ListFormat, "format", 1);
                self.install_intl_method(prototype, IntlOp::ListFormatToParts, "formatToParts", 1);
                self.install_intl_method(
                    prototype,
                    IntlOp::ListResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::Locale => {
                for name in [
                    "baseName",
                    "language",
                    "script",
                    "region",
                    "variants",
                    "calendar",
                    "collation",
                    "firstDayOfWeek",
                    "hourCycle",
                    "caseFirst",
                    "numeric",
                    "numberingSystem",
                ] {
                    self.install_intl_getter(prototype, IntlOp::LocaleGetter(name), name);
                }
                for name in [
                    "getCalendars",
                    "getCollations",
                    "getHourCycles",
                    "getNumberingSystems",
                    "getTextInfo",
                    "getTimeZones",
                    "getWeekInfo",
                ] {
                    self.install_intl_method(prototype, IntlOp::LocaleInfo(name), name, 0);
                }
                self.install_intl_method(prototype, IntlOp::LocaleToString, "toString", 0);
                self.install_intl_method(prototype, IntlOp::LocaleMaximize, "maximize", 0);
                self.install_intl_method(prototype, IntlOp::LocaleMinimize, "minimize", 0);
            }
            IntlKind::Collator => {
                self.install_intl_getter(prototype, IntlOp::CollatorCompare, "compare");
                self.install_intl_method(
                    prototype,
                    IntlOp::CollatorResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::DateTimeFormat => {
                self.install_intl_getter(prototype, IntlOp::DateTimeFormatFormat, "format");
                self.install_intl_method(
                    prototype,
                    IntlOp::DateTimeFormatFormatToParts,
                    "formatToParts",
                    1,
                );
                self.install_intl_method(prototype, IntlOp::DateTimeFormatRange, "formatRange", 2);
                self.install_intl_method(
                    prototype,
                    IntlOp::DateTimeFormatRangeToParts,
                    "formatRangeToParts",
                    2,
                );
                self.install_intl_method(
                    prototype,
                    IntlOp::DateTimeFormatResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::NumberFormat => {
                self.install_intl_getter(prototype, IntlOp::NumberFormatFormat, "format");
                self.install_intl_method(
                    prototype,
                    IntlOp::NumberFormatFormatToParts,
                    "formatToParts",
                    1,
                );
                self.install_intl_method(prototype, IntlOp::NumberFormatRange, "formatRange", 2);
                self.install_intl_method(
                    prototype,
                    IntlOp::NumberFormatRangeToParts,
                    "formatRangeToParts",
                    2,
                );
                self.install_intl_method(
                    prototype,
                    IntlOp::NumberFormatResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::PluralRules => {
                self.install_intl_method(prototype, IntlOp::PluralRulesSelect, "select", 1);
                self.install_intl_method(
                    prototype,
                    IntlOp::PluralRulesSelectRange,
                    "selectRange",
                    2,
                );
                self.install_intl_method(
                    prototype,
                    IntlOp::PluralRulesResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::RelativeTimeFormat => {
                self.install_intl_method(prototype, IntlOp::RelativeFormat, "format", 2);
                self.install_intl_method(
                    prototype,
                    IntlOp::RelativeFormatToParts,
                    "formatToParts",
                    2,
                );
                self.install_intl_method(
                    prototype,
                    IntlOp::RelativeResolvedOptions,
                    "resolvedOptions",
                    0,
                );
            }
            IntlKind::Segmenter => {
                self.install_intl_method(prototype, IntlOp::SegmenterSegment, "segment", 1);
                self.install_intl_method(prototype, IntlOp::ResolvedOptions, "resolvedOptions", 0);
            }
            IntlKind::Segments => {
                self.install_intl_method(prototype, IntlOp::SegmentsContaining, "containing", 1);
                self.install_intl_method(prototype, IntlOp::SegmentsToArray, "toArray", 0);
                let symbol = crate::JsSymbol::well_known("@@iterator");
                self.install_intl_symbol_method(
                    prototype,
                    &symbol,
                    IntlOp::SegmentsIterator,
                    "[Symbol.iterator]",
                );
            }
            IntlKind::SegmentIterator => {
                self.install_intl_method(prototype, IntlOp::SegmentIteratorNext, "next", 0);
                let symbol = crate::JsSymbol::well_known("@@iterator");
                self.install_intl_symbol_method(
                    prototype,
                    &symbol,
                    IntlOp::SegmentIteratorSelf,
                    "[Symbol.iterator]",
                );
            }
        }
    }

    fn install_intl_method(
        &mut self,
        holder: ObjectId,
        operation: IntlOp,
        name: &str,
        arity: usize,
    ) {
        let function_prototype = self.function_prototype();
        let function = self.allocate_host(
            Some(function_prototype),
            ObjectHost::NativeFunction(NativeFunction::Intl(operation)),
        );
        self.install_function_metadata(function, name, arity);
        self.define_property(holder, name, builtin_data(JsValue::Object(function)));
    }

    fn install_intl_static(
        &mut self,
        holder: ObjectId,
        operation: IntlOp,
        name: &str,
        arity: usize,
    ) {
        self.install_intl_method(holder, operation, name, arity);
    }

    fn install_intl_getter(&mut self, holder: ObjectId, operation: IntlOp, name: &str) {
        let function_prototype = self.function_prototype();
        let getter = self.allocate_host(
            Some(function_prototype),
            ObjectHost::NativeFunction(NativeFunction::Intl(operation)),
        );
        self.install_function_metadata(getter, &format!("get {name}"), 0);
        self.define_property(
            holder,
            name,
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Undefined,
                writable: false,
                getter: Some(getter),
                setter: None,
                enumerable: false,
                configurable: true,
            },
        );
    }

    fn install_intl_symbol_method(
        &mut self,
        holder: ObjectId,
        symbol: &crate::JsSymbol,
        operation: IntlOp,
        name: &str,
    ) {
        let function_prototype = self.function_prototype();
        let function = self.allocate_host(
            Some(function_prototype),
            ObjectHost::NativeFunction(NativeFunction::Intl(operation)),
        );
        self.install_function_metadata(function, name, 0);
        self.define_symbol_property(
            holder,
            symbol,
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::Object(function),
                writable: true,
                getter: None,
                setter: None,
                enumerable: false,
                configurable: true,
            },
        );
    }

    fn install_intl_tag(&mut self, holder: ObjectId, tag: &str) {
        let symbol = crate::JsSymbol::well_known("@@toStringTag");
        self.define_symbol_property(
            holder,
            &symbol,
            PropertyDescriptor {
                empty_accessor: false,
                value: JsValue::String(tag.to_owned().into()),
                writable: false,
                getter: None,
                setter: None,
                enumerable: false,
                configurable: true,
            },
        );
    }

    /// `%Intl.<kind>.prototype%`, the prototype of that class's instances.
    pub(crate) fn intl_prototype(&self, kind: IntlKind) -> ObjectId {
        self.intl_prototypes
            .get(&kind)
            .copied()
            .unwrap_or_else(|| self.object_prototype())
    }
}

/// A writable, configurable, non-enumerable data property.
fn builtin_data(value: JsValue) -> PropertyDescriptor {
    PropertyDescriptor {
        empty_accessor: false,
        value,
        writable: true,
        getter: None,
        setter: None,
        enumerable: false,
        configurable: true,
    }
}

/// A read-only, non-configurable data property, such as a constructor's
/// `prototype`.
fn frozen_data(value: JsValue) -> PropertyDescriptor {
    PropertyDescriptor {
        empty_accessor: false,
        value,
        writable: false,
        getter: None,
        setter: None,
        enumerable: false,
        configurable: false,
    }
}

fn currency_digits(code: &str) -> u8 {
    unit_format::currency_digits(code)
}

fn compact_width(options: &NumberFormatOptions) -> &'static str {
    if matches!(options.style, NumberStyle::Currency(_))
        && options.currency_display != CurrencyDisplay::Name
    {
        "currency"
    } else if options.long_compact {
        "long"
    } else {
        "short"
    }
}

fn rounding_notation(
    options: &NumberFormatOptions,
    data: &number_patterns::LocaleData,
    number: &UnitDecimal,
) -> (UnitDecimal, i32, Option<number_patterns::Compact>) {
    let magnitude = number_rounding::decimal_exponent(number);
    match options.notation {
        NumberNotation::Standard => (options.digits.round(number), 0, None),
        NumberNotation::Scientific | NumberNotation::Engineering => {
            let step = if options.notation == NumberNotation::Scientific {
                1
            } else {
                3
            };
            let mut exponent = magnitude.div_euclid(step) * step;
            loop {
                let scaled = number_rounding::shift(number, -exponent);
                let rounded = options.digits.round(&scaled);
                if !rounded.zero() && number_rounding::decimal_exponent(&rounded) >= step {
                    exponent += step;
                } else {
                    return (rounded, exponent, None);
                }
            }
        }
        NumberNotation::Compact => {
            let width = compact_width(options);
            let mut magnitude = magnitude;
            let mut pattern = data.compact_pattern(
                &options.locale,
                &options.numbering,
                width,
                magnitude,
                "other",
            );
            // Rounding can cross a CLDR magnitude boundary (999.5K→1M).
            // Always re-round the original value at the new divisor.
            loop {
                let divisor = pattern.map_or(0, |p| p.divisor);
                let scaled = number_rounding::shift(number, -divisor);
                let rounded = options.digits.round(&scaled);
                let rounded_magnitude = if rounded.zero() {
                    0
                } else {
                    number_rounding::decimal_exponent(&rounded) + divisor
                };
                if rounded_magnitude > magnitude {
                    magnitude = rounded_magnitude;
                    let next = data.compact_pattern(
                        &options.locale,
                        &options.numbering,
                        width,
                        magnitude,
                        "other",
                    );
                    if next.map_or(0, |p| p.divisor) != divisor {
                        pattern = next;
                        continue;
                    }
                    pattern = next;
                }
                let category = number_patterns::plural(&options.locale, &rounded, divisor);
                let selected = data
                    .compact_pattern(
                        &options.locale,
                        &options.numbering,
                        width,
                        magnitude,
                        category,
                    )
                    .filter(|p| p.divisor == divisor)
                    .or(pattern);
                return (rounded, divisor, selected);
            }
        }
    }
}

fn pattern_sign(
    options: &NumberFormatOptions,
    parts: &mut Vec<(String, String)>,
    sign: number_patterns::VisibleSign,
) {
    if sign != number_patterns::VisibleSign::None {
        unit_format::append_sign(
            parts,
            &options.locale,
            &options.numbering,
            sign == number_patterns::VisibleSign::Minus,
        );
    }
}

fn pattern_options<'a>(
    options: &'a NumberFormatOptions,
    symbols: number_patterns::Symbols,
    sign: number_patterns::VisibleSign,
    compact: bool,
    currency: Option<&'a str>,
) -> number_patterns::Affix<'a> {
    number_patterns::Affix {
        locale: &options.locale,
        numbering: &options.numbering,
        currency,
        percent: symbols.percent,
        sign,
        compact,
    }
}

fn currency_pattern<'a>(
    options: &NumberFormatOptions,
    data: &'a number_patterns::LocaleData,
    currency: &str,
) -> &'a str {
    let kind = if options.currency_accounting {
        "accounting"
    } else {
        "standard"
    };
    let raw = data
        .pattern(&options.locale, &options.numbering, kind)
        .unwrap_or("¤#,##0.00");
    if number_patterns::alpha_spacing(raw, currency) {
        let alt = if options.currency_accounting {
            "accounting-alphaNextToNumber"
        } else {
            "standard-alphaNextToNumber"
        };
        data.pattern(&options.locale, &options.numbering, alt)
            .unwrap_or(raw)
    } else {
        raw
    }
}

fn decorate_number_style(
    options: &NumberFormatOptions,
    data: &number_patterns::LocaleData,
    symbols: number_patterns::Symbols,
    number_body: Vec<(String, String)>,
    sign: number_patterns::VisibleSign,
    category: &str,
    compact_notation: (Option<number_patterns::Compact>, i32),
) -> Vec<(String, String)> {
    use number_patterns::VisibleSign;
    let (compact, magnitude) = compact_notation;
    match &options.style {
        NumberStyle::Currency(code) => {
            let text = data.currency_text(code, options.currency_display, category);
            if options.currency_display == CurrencyDisplay::Name {
                let signed = if let Some(pattern) = compact {
                    number_patterns::apply(
                        pattern.raw,
                        number_body,
                        pattern_options(options, symbols, sign, true, None),
                    )
                } else {
                    let mut prefix = Vec::new();
                    pattern_sign(options, &mut prefix, sign);
                    prefix.extend(number_body);
                    prefix
                };
                number_patterns::apply_currency_name(
                    data.currency_unit_pattern(&options.locale, &options.numbering, category),
                    signed,
                    text,
                )
            } else if let Some(pattern) = compact {
                let raw = if number_patterns::alpha_spacing(pattern.raw, text) {
                    data.compact_pattern(
                        &options.locale,
                        &options.numbering,
                        "currency-alpha",
                        magnitude,
                        category,
                    )
                    .filter(|p| p.divisor == pattern.divisor)
                    .map_or(pattern.raw, |p| p.raw)
                } else {
                    pattern.raw
                };
                number_patterns::apply(
                    raw,
                    number_body,
                    pattern_options(options, symbols, sign, true, Some(text)),
                )
            } else {
                let raw = currency_pattern(options, data, text);
                number_patterns::apply(
                    raw,
                    number_body,
                    pattern_options(options, symbols, sign, false, Some(text)),
                )
            }
        }
        NumberStyle::Percent => {
            let number = if let Some(pattern) = compact {
                number_patterns::apply(
                    pattern.raw,
                    number_body,
                    pattern_options(options, symbols, VisibleSign::None, true, None),
                )
            } else {
                number_body
            };
            let raw = data
                .pattern(&options.locale, &options.numbering, "percent")
                .unwrap_or("#,##0%");
            number_patterns::apply(
                raw,
                number,
                pattern_options(options, symbols, sign, false, None),
            )
        }
        NumberStyle::Decimal | NumberStyle::Unit(..) => {
            let mut body = if let Some(pattern) = compact {
                number_patterns::apply(
                    pattern.raw,
                    number_body,
                    pattern_options(options, symbols, sign, true, None),
                )
            } else {
                let mut prefix = Vec::new();
                pattern_sign(options, &mut prefix, sign);
                prefix.extend(number_body);
                prefix
            };
            if let NumberStyle::Unit(unit, width) = &options.style {
                body = unit_format::decorate_unit(&options.locale, unit, *width, category, body);
            }
            body
        }
    }
}

fn localized_number_parts(
    options: &NumberFormatOptions,
    number: UnitDecimal,
) -> Vec<(String, String)> {
    // The overwhelmingly common standard decimal/unit path does not need
    // currency/compact pattern tables, so avoid even touching their lazy
    // per-locale cache. Preserve the exact rounding and direct unit renderer.
    if options.notation == NumberNotation::Standard
        && matches!(options.style, NumberStyle::Decimal | NumberStyle::Unit(..))
    {
        let rounded = options.digits.round(&number);
        return unit_format::rounded_decimal_parts(
            &NumberPartsOptions {
                locale: &options.locale,
                numbering: &options.numbering,
                grouping: options.use_grouping,
                min_integer: options.digits.minimum_integer,
                min_fraction: 0,
                max_fraction: 0,
                trunc: false,
                sign: options.sign_display,
                unit: if let NumberStyle::Unit(unit, width) = &options.style {
                    Some((unit, *width))
                } else {
                    None
                },
            },
            &rounded,
            None,
        );
    }
    let data = number_patterns::data(&options.locale);
    let symbols = data.symbols(&options.locale, &options.numbering);
    let number = if matches!(options.style, NumberStyle::Percent) {
        number_rounding::shift(&number, 2)
    } else {
        number
    };
    let (rounded, exponent, compact) = rounding_notation(options, &data, &number);
    let sign = number_patterns::sign(
        options.sign_display,
        rounded.negative,
        rounded.zero(),
        false,
    );
    let category =
        number_patterns::plural(&options.locale, &rounded, compact.map_or(0, |p| p.divisor));
    let grouping_override = if let NumberStyle::Currency(code) = &options.style
        && options.currency_display != CurrencyDisplay::Name
        && compact.is_none()
    {
        let currency = data.currency_text(code, options.currency_display, category);
        number_patterns::group_sizes(currency_pattern(options, &data, currency))
    } else {
        None
    };
    let mut body = unit_format::rounded_decimal_parts(
        &NumberPartsOptions {
            locale: &options.locale,
            numbering: &options.numbering,
            grouping: options.use_grouping,
            min_integer: options.digits.minimum_integer,
            min_fraction: 0,
            max_fraction: 0,
            trunc: false,
            sign: SignDisplay::Never,
            unit: None,
        },
        &rounded,
        grouping_override,
    );
    if matches!(options.style, NumberStyle::Currency(_)) {
        for (kind, value) in &mut body {
            if kind == "decimal" && !symbols.currency_decimal.is_empty() {
                symbols.currency_decimal.clone_into(value);
            }
            if kind == "group" && !symbols.currency_group.is_empty() {
                symbols.currency_group.clone_into(value);
            }
        }
    }
    if matches!(
        options.notation,
        NumberNotation::Scientific | NumberNotation::Engineering
    ) {
        body.push(("exponentSeparator".to_owned(), symbols.exponent.to_owned()));
        if exponent < 0 {
            let mut minus = Vec::new();
            unit_format::append_sign(&mut minus, &options.locale, &options.numbering, true);
            for (kind, value) in minus {
                body.push((
                    if kind == "minusSign" {
                        "exponentMinusSign".to_owned()
                    } else {
                        kind
                    },
                    value,
                ));
            }
        }
        unit_format::push_number(
            &mut body,
            "exponentInteger",
            &exponent.unsigned_abs().to_string(),
            &options.numbering,
        );
    }
    let magnitude = number_rounding::decimal_exponent(&rounded) + compact.map_or(0, |p| p.divisor);
    decorate_number_style(
        options,
        &data,
        symbols,
        body,
        sign,
        category,
        (compact, magnitude),
    )
}

fn number_format_parts(options: &NumberFormatOptions, value: f64) -> Vec<(String, String)> {
    if let Some(number) = UnitDecimal::from_number(value) {
        return localized_number_parts(options, number);
    }
    let data = number_patterns::data(&options.locale);
    let symbols = data.symbols(&options.locale, &options.numbering);
    let nan = value.is_nan();
    let negative = !nan && value.is_sign_negative();
    let sign = number_patterns::sign(options.sign_display, negative, false, nan);
    let body = if nan {
        vec![("nan".to_owned(), symbols.nan.to_owned())]
    } else {
        vec![("infinity".to_owned(), symbols.infinity.to_owned())]
    };
    decorate_number_style(options, &data, symbols, body, sign, "other", (None, 0))
}

/// A mathematical input retains an exact decimal for all valid finite strings
/// and `BigInt` values. Numeric primitives retain their f64 only until converted to
/// the same exact shortest decimal used by `NumberFormat`.
enum IntlMathematicalValue {
    Exact(UnitDecimal),
    Number(f64),
}

impl IntlMathematicalValue {
    fn parts(&self, options: &NumberFormatOptions) -> Vec<(String, String)> {
        match self {
            Self::Exact(value) => localized_number_parts(options, value.clone()),
            Self::Number(value) => number_format_parts(options, *value),
        }
    }

    fn is_nan(&self) -> bool {
        matches!(self,Self::Number(value) if value.is_nan())
    }

    fn category(
        &self,
        options: &NumberFormatOptions,
        data: &number_patterns::LocaleData,
    ) -> &'static str {
        let value = match self {
            Self::Exact(value) => Some(value.clone()),
            Self::Number(number) => UnitDecimal::from_number(*number),
        };
        if let Some(value) = value {
            let (rounded, _, compact) = rounding_notation(options, data, &value);
            number_patterns::plural(&options.locale, &rounded, compact.map_or(0, |p| p.divisor))
        } else {
            "other"
        }
    }
}

fn format_number_range(
    options: &NumberFormatOptions,
    start: &IntlMathematicalValue,
    end: &IntlMathematicalValue,
) -> Vec<number_range::RangePart> {
    let start_parts = start.parts(options);
    let end_parts = end.parts(options);
    let data = number_patterns::data(&options.locale);
    let range = data.range_pattern(&options.locale, &options.numbering);
    let approximately = data
        .symbols(&options.locale, &options.numbering)
        .approximately;
    if number_range::text(&start_parts) == number_range::text(&end_parts) {
        return number_range::partition(&start_parts, &end_parts, range, approximately);
    }

    // For a shared unit/currency name, pluralize the WHOLE range according to
    // the actual CLDR endpoint-category table. In particular, standalone
    // grammatical singular/dual unit patterns may omit the numeral; the range
    // must express both actual numeric endpoints before attaching one unit.
    if matches!(options.style, NumberStyle::Unit(..))
        || matches!(options.style, NumberStyle::Currency(_))
            && options.currency_display == CurrencyDisplay::Name
    {
        let category =
            data.range_category(start.category(options, &data), end.category(options, &data));
        let marker = vec![("rangeNumber".to_owned(), String::new())];
        let template = match &options.style {
            NumberStyle::Unit(unit, width) => {
                let template = unit_format::decorate_unit(
                    &options.locale,
                    unit,
                    *width,
                    category,
                    marker.clone(),
                );
                if template.iter().any(|(kind, _)| kind == "rangeNumber") {
                    template
                } else {
                    unit_format::decorate_unit(&options.locale, unit, *width, "other", marker)
                }
            }
            NumberStyle::Currency(code) => {
                let name = data.currency_text(code, CurrencyDisplay::Name, category);
                number_patterns::apply_currency_name(
                    data.currency_unit_pattern(&options.locale, &options.numbering, category),
                    marker,
                    name,
                )
            }
            _ => unreachable!(),
        };
        let mut bare = options.clone();
        bare.style = NumberStyle::Decimal;
        let body =
            number_range::partition(&start.parts(&bare), &end.parts(&bare), range, approximately);
        if let Some(parts) = number_range::wrap_shared(&template, body) {
            return parts;
        }
    }
    number_range::partition(&start_parts, &end_parts, range, approximately)
}

/// Word segmentation status can be absent at an ICU4X complex-script
/// dictionary boundary. A real word still contains Unicode letters or
/// numbers; attached marks alone are not enough to turn punctuation or
/// an isolated combining mark into a word. Keep all actual break positions.
fn segment_has_letter_or_number(units: &[u16]) -> bool {
    use icu_properties::CodePointMapData;
    use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

    if units.iter().all(|unit| *unit < 128) {
        return units
            .iter()
            .any(|unit| matches!(*unit, 48..=57 | 65..=90 | 97..=122));
    }
    let categories = CodePointMapData::<GeneralCategory>::new();
    char::decode_utf16(units.iter().copied())
        .filter_map(Result::ok)
        .any(|character| {
            let category = categories.get32(u32::from(character));
            GeneralCategoryGroup::Letter.contains(category)
                || matches!(
                    category,
                    GeneralCategory::DecimalNumber | GeneralCategory::LetterNumber
                )
        })
}

fn segment_string(input: &JsString, provider: &SegmenterProvider) -> Vec<IntlSegment> {
    let mut entries = Vec::new();
    let mut index = 0usize;
    let mut push = |end: usize, word_like: Option<bool>| {
        if end > index {
            let word_like = word_like
                .map(|known| known || segment_has_letter_or_number(&input.units()[index..end]));
            entries.push(IntlSegment {
                segment: input.substring(index, end),
                index,
                word_like,
            });
            index = end;
        }
    };
    match provider {
        SegmenterProvider::Grapheme => {
            for end in GraphemeClusterSegmenter::new().segment_utf16(input.units()) {
                push(end, None);
            }
        }
        SegmenterProvider::Word(segmenter) => {
            for (end, kind) in segmenter
                .as_borrowed()
                .segment_utf16(input.units())
                .iter_with_word_type()
            {
                push(end, Some(kind.is_word_like()));
            }
        }
        SegmenterProvider::Sentence(segmenter) => {
            for end in segmenter.as_borrowed().segment_utf16(input.units()) {
                push(end, None);
            }
        }
    }
    entries
}

/// Canonicalize and validate Unicode BCP47 identifiers using CLDR data.
fn canonicalize_locale(raw: &str) -> Option<String> {
    let mut tag = LocaleTag::parse(raw)?;
    tag.canonicalize_base();
    Some(tag.to_string())
}

fn is_variant(tag: &str) -> bool {
    ((5..=8).contains(&tag.len()) && tag.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        || (tag.len() == 4
            && tag.as_bytes()[0].is_ascii_digit()
            && tag.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn title_case(text: &str) -> String {
    let mut characters = text.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    let mut result = String::new();
    result.push(first.to_ascii_uppercase());
    result.extend(characters.map(|character| character.to_ascii_lowercase()));
    result
}

#[cfg(test)]
mod tests {
    use crate::runtime::JsRuntime;
    use render_html::parse_document;

    fn run(source: &str) -> Result<String, crate::JsError> {
        let mut parsed = parse_document("<!doctype html><html><body></body></html>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let outcome = runtime.execute(&mut parsed.dom, source)?;
        assert!(runtime.prelude_error().is_none());
        Ok(outcome.value.to_js_string().to_lossy())
    }

    fn ok(source: &str) -> String {
        run(source).unwrap_or_else(|error| panic!("{source}\n=> {error}"))
    }

    fn error_name(source: &str) -> String {
        ok(&format!(
            "try {{ {source}; 'no error' }} catch (e) {{ e.name }}"
        ))
    }

    #[test]
    fn date_time_format_actual_temporal_slots_and_wall_time() {
        assert_eq!(
            ok(r"
            const d=Temporal.PlainDateTime.from('2026-03-08T02:00:00');
            const same = new Intl.DateTimeFormat('en-US',{
                dateStyle:'short',timeStyle:'short',timeZone:'America/Los_Angeles'
            });
            const utc = new Intl.DateTimeFormat('en-US',{
                dateStyle:'short',timeStyle:'short',timeZone:'UTC'
            });
            const p = same.formatToParts(d);
            [same.format(d)===utc.format(d),p.find(x=>x.type==='hour').value,
            p.find(x=>x.type==='day').value].join('|')
            "),
            "true|2|8"
        );
        assert_eq!(
            ok(r"
            const min=new Temporal.PlainDate(-271821,4,19);
            const fmt=new Intl.DateTimeFormat('en-US',{calendar:'iso8601',
              year:'numeric',month:'numeric',day:'numeric',timeZone:'Pacific/Apia'});
            const p=fmt.formatToParts(min);
            p.some(x=>x.type==='year' && x.value.includes('271822'))+'|'+p.find(x=>x.type==='day').value
            "),
            "true|19"
        );
        assert_eq!(
            error_name(
                r"
            const a=Temporal.PlainDateTime.from('1976-11-18T14:23:30');
            const b=Temporal.PlainDateTime.from('2020-02-20T15:44:56').withCalendar('japanese');
            new Intl.DateTimeFormat().formatRange(a,b)
            "
            ),
            "RangeError"
        );
        assert_eq!(
            error_name(
                r"
            const a=Temporal.PlainDate.from('1976-11-18');
            const b=Temporal.PlainDate.from('2020-02-20').withCalendar('japanese');
            new Intl.DateTimeFormat().formatRangeToParts(a,b)
            "
            ),
            "RangeError"
        );
        assert_eq!(
            ok(r"
            let n=0;const bad={valueOf(){n++;return NaN}};
            try{new Intl.DateTimeFormat().formatRange(
              Temporal.PlainDate.from('2020-01-01'),bad)}catch(e){n+'|'+e.name}
            "),
            "1|TypeError"
        );
    }

    #[test]
    fn duration_format_actual_unit_digital_and_temporal_data() {
        assert_eq!(
            ok(
                "new Intl.DurationFormat('en',{style:'digital',fractionalDigits:9}).format({seconds:10000000,nanoseconds:1})"
            ),
            "0:00:10000000.000000001"
        );
        assert_eq!(
            ok("new Intl.DurationFormat('en',{style:'digital'}).format({hours:0,seconds:-1})"),
            "-0:00:01"
        );
        assert_eq!(
            ok(
                "new Intl.DurationFormat('en',{style:'short'}).format({hours:3,minutes:7,seconds:11})"
            ),
            "3 hr, 7 min, 11 sec"
        );
        assert_eq!(
            ok("new Intl.DurationFormat('en',{style:'digital'}).format('PT1H2M3.004005006S')"),
            "1:02:03.004005006"
        );
        assert_eq!(
            ok(
                "new Intl.DurationFormat('en',{style:'digital'}).format(new Temporal.Duration(0,0,0,0,1,2,3,4,5,6))"
            ),
            "1:02:03.004005006"
        );
        assert_eq!(
            ok(
                "new Intl.DurationFormat('en',{style:'digital'}).formatToParts({hours:1,minutes:2,seconds:3}).map(x=>x.type+':'+x.value+':'+(x.unit||'')).join('|')"
            ),
            "integer:1:hour|literal:::|integer:02:minute|literal:::|integer:03:second"
        );
        assert_eq!(error_name("Intl.DurationFormat()"), "TypeError");
        assert_eq!(
            error_name("new Intl.DurationFormat().format({hours:-1,minutes:1})"),
            "RangeError"
        );
    }

    #[test]
    fn real_unit_numbering_and_enumeration() {
        assert_eq!(
            ok(
                "let f=new Intl.NumberFormat('en-US-u-nu-arab',{useGrouping:false,minimumIntegerDigits:3,minimumFractionDigits:1,maximumFractionDigits:3}); f.format(-0)===f.format('-0')"
            ),
            "true"
        );
        assert_eq!(
            ok("[0].toLocaleString('en',{minimumFractionDigits:3})"),
            "0.000"
        );
        assert_eq!(
            ok("new Float64Array([0]).toLocaleString('en',{minimumFractionDigits:3})"),
            "0.000"
        );
        assert_eq!(
            ok(
                "[{toLocaleString(...args){return args.length+':'+args[0]}}].toLocaleString('en',{},'extra')"
            ),
            "2:en"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('de',{style:'unit',unit:'kilometer-per-hour',unitDisplay:'long'}).format(-0.125)"
            ),
            "-0,125 Kilometer pro Stunde"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en',{maximumFractionDigits:9,roundingMode:'trunc',useGrouping:false}).format('10000000.000000001')"
            ),
            "10000000.000000001"
        );
        assert_eq!(
            ok("(123).toLocaleString('en',{style:'unit',unit:'kilometer'})"),
            "123 km"
        );
        assert_eq!(
            ok("new Intl.DateTimeFormat('en',{numberingSystem:'deva',year:'numeric'}).format(0)"),
            "१९७०"
        );
        assert_eq!(
            ok(
                "Intl.supportedValuesOf('unit').includes('microsecond') && Intl.supportedValuesOf('numberingSystem').includes('tols') && Intl.supportedValuesOf('calendar').join(',')==='buddhist,chinese,coptic,dangi,ethioaa,ethiopic,gregory,hebrew,indian,islamic-civil,islamic-tbla,islamic-umalqura,iso8601,japanese,persian,roc' && Intl.supportedValuesOf('timeZone').includes('America/New_York') && !Intl.supportedValuesOf('timeZone').includes('US/Eastern') && !Intl.supportedValuesOf('timeZone').includes('+01:00')"
            ),
            "true"
        );
    }

    #[test]
    fn list_format_uses_cldr_and_preserves_elements() {
        assert_eq!(
            ok("new Intl.ListFormat('en').format(['a','b','c'])"),
            "a, b, and c"
        );
        assert_eq!(
            ok("new Intl.ListFormat('es').format(['x','iglesia'])"),
            "x e iglesia"
        );
        assert_eq!(
            ok("new Intl.ListFormat('zh').format(['甲','乙','丙'])"),
            "甲、乙和丙"
        );
        assert_eq!(
            ok("new Intl.ListFormat('en').formatToParts(['a','b']).map(x=>x.type).join(',')"),
            "element,literal,element"
        );
        assert_eq!(
            ok("new Intl.ListFormat('en').formatToParts(['\\uD800','b'])[0].value.charCodeAt(0)"),
            "55296"
        );
        assert_eq!(error_name("new Intl.ListFormat().format([1])"), "TypeError");
        assert_eq!(error_name("Intl.ListFormat()"), "TypeError");
        for options in ["null", "true", "7", "'short'", "Symbol()", "123n"] {
            assert_eq!(
                error_name(&format!("new Intl.ListFormat([], {options})")),
                "TypeError"
            );
        }
        assert_eq!(
            ok("Intl.ListFormat.supportedLocalesOf(['en','es','zh'], 7).join(',')"),
            "en,es,zh"
        );
    }

    #[test]
    fn display_names_real_locale_data_and_option_semantics() {
        assert_eq!(
            ok("new Intl.DisplayNames('zh-CN',{type:'region'}).of('US')"),
            "美国"
        );
        assert_eq!(
            ok("new Intl.DisplayNames('en',{type:'language'}).of('en-GB')"),
            "British English"
        );
        assert_eq!(
            ok(
                "new Intl.DisplayNames('en',{type:'language',languageDisplay:'standard'}).of('en-GB')"
            ),
            "English (United Kingdom)"
        );
        assert_eq!(
            ok(
                "new Intl.DisplayNames('fr',{type:'currency',fallback:'none'}).of('ZZZ') === undefined"
            ),
            "true"
        );
        assert_eq!(
            error_name("new Intl.DisplayNames('en',{type:'script'}).of('zz')"),
            "RangeError"
        );
        assert_eq!(
            error_name("Intl.DisplayNames('en',{type:'region'})"),
            "TypeError"
        );
        assert_eq!(
            error_name("Intl.DisplayNames.prototype.of.call({},'US')"),
            "TypeError"
        );
        assert_eq!(
            ok(
                "Reflect.ownKeys(new Intl.DisplayNames('en',{type:'region'}).resolvedOptions()).join(',')"
            ),
            "locale,style,type,fallback"
        );
        assert_eq!(
            ok("Intl.DisplayNames.supportedLocalesOf(['en-GB','zh-TW','zzzzz']).join(',')"),
            "en-GB,zh-TW"
        );
    }

    #[test]
    fn locale_canonicalization_and_identity() {
        assert_eq!(
            ok(
                "Intl.getCanonicalLocales(['CMN-hANS-cn','sl-rozaj-biske-1994','de-u-kn-yes','en-t-iw']).join(',')"
            ),
            "zh-Hans-CN,sl-1994-biske-rozaj,de-u-kn,en-t-he"
        );
        assert_eq!(
            error_name("Intl.getCanonicalLocales('abcd-US')"),
            "RangeError"
        );
        assert_eq!(
            error_name("Intl.getCanonicalLocales('en-t-de-1901-1901')"),
            "RangeError"
        );
        assert_eq!(
            error_name("Intl.getCanonicalLocales('en-u-x0-foo')"),
            "RangeError"
        );
        assert_eq!(error_name("Intl.Locale('en')"), "TypeError");
        assert_eq!(
            ok("new Intl.Locale('zh').maximize().toString()"),
            "zh-Hans-CN"
        );
        assert_eq!(
            ok("new Intl.Locale('zh-Hans-CN').minimize().toString()"),
            "zh"
        );
        assert_eq!(
            ok("new Intl.Locale(new Intl.Locale('en-US'),{region:'gb',numeric:true}).toString()"),
            "en-GB-u-kn"
        );
        assert_eq!(
            ok("new Intl.Locale('zh-u-ca-islamicc').calendar"),
            "islamic-civil"
        );
        assert_eq!(
            ok("Intl.getCanonicalLocales(new Intl.Locale('en-gb'))[0]"),
            "en-GB"
        );
    }

    #[test]
    fn locale_info_returns_independent_data_and_obeys_branding() {
        assert_eq!(
            ok(
                "let l = new Intl.Locale('fa-JP-u-rg-irzzzz-fw-tue'); let a = l.getWeekInfo(); a.weekend.push(1); a.firstDay = 7; let b = l.getWeekInfo(); [b.firstDay,b.weekend.join('-'),Reflect.ownKeys(b).join('-')].join(',')"
            ),
            "2,5,firstDay-weekend"
        );
        assert_eq!(
            ok("new Intl.Locale('fr-CA').getHourCycles().join(',')"),
            "h23,h12"
        );
        assert_eq!(
            ok("new Intl.Locale('en-Arab').getTextInfo().direction"),
            "rtl"
        );
        assert_eq!(
            ok("new Intl.Locale('en-u-rg-jpzzzz').getTimeZones() === undefined"),
            "true"
        );
        assert_eq!(
            ok("new Intl.Locale('ja-JP').getTimeZones().join(',')"),
            "Asia/Tokyo"
        );
        assert_eq!(
            error_name("Intl.Locale.prototype.getWeekInfo.call({})"),
            "TypeError"
        );
        // The genuine CLDR regional preferences are filtered to calendars
        // with actual formatter support, including the implemented Buddhist
        // calendar. Every advertised preference must be accepted.
        assert_eq!(
            ok("new Intl.Locale('th').getCalendars().join(',')"),
            "buddhist,gregory"
        );
        assert_eq!(
            ok(
                "new Intl.Locale('th').getCalendars().map(c=>new Intl.DateTimeFormat('th',{calendar:c}).resolvedOptions().calendar).join(',')"
            ),
            "buddhist,gregory"
        );
        assert_eq!(
            ok("new Intl.Locale('ar').getNumberingSystems().join(',')"),
            "latn"
        );
        // Collator now implements the locale's actual ICU-backed sort
        // collations. Match the pinned provider, and verify every advertised
        // value is genuinely accepted by Collator rather than merely listed.
        assert_eq!(
            ok(
                "let l = new Intl.Locale('en'); let a = l.getCollations(); let resolved = a.map(c => new Intl.Collator('en', { collation: c }).resolvedOptions().collation); a.push('invalid'); [l.getCollations().join(','), resolved.join(',')].join('|')"
            ),
            "emoji,eor|emoji,eor"
        );
        assert_eq!(
            ok("new Intl.Locale('qqqqq').maximize().toString()"),
            "qqqqq"
        );
    }

    #[test]
    fn date_and_segmenter_lookup_use_real_locale_ancestors() {
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('zh-IN',{localeMatcher:'lookup'}).resolvedOptions().locale"
            ),
            "zh"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('es-Hans-US',{localeMatcher:'lookup'}).resolvedOptions().locale"
            ),
            "es"
        );
        assert_eq!(
            ok(
                "Intl.DateTimeFormat.supportedLocalesOf(['zh-IN','es-Hans-US'],{localeMatcher:'lookup'}).join(',')"
            ),
            "zh-IN,es-Hans-US"
        );
        assert_eq!(
            ok("new Intl.Segmenter('zh-IN',{localeMatcher:'lookup'}).resolvedOptions().locale"),
            "zh"
        );
        assert_eq!(
            ok("Intl.Segmenter.supportedLocalesOf(['zh-IN'],{localeMatcher:'lookup'}).join(',')"),
            "zh-IN"
        );
    }

    #[test]
    fn number_locale_lookup_honors_explicit_script_and_real_ancestry() {
        assert_eq!(
            ok(
                "new Intl.NumberFormat('zh-Latn-TW',{localeMatcher:'lookup'}).resolvedOptions().locale"
            ),
            "zh"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('zh-Latn-TW',{style:'unit',unit:'day'}).format(2)"),
            "2天"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('zh-TW',{localeMatcher:'lookup'}).resolvedOptions().locale"),
            "zh-TW"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('zh-HK',{localeMatcher:'lookup'}).resolvedOptions().locale"),
            "zh"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('zh-HK',{localeMatcher:'best fit'}).resolvedOptions().locale"
            ),
            "zh-Hant"
        );
        assert_eq!(
            ok(
                "Intl.NumberFormat.supportedLocalesOf(['zh-Latn-TW','zh-HK'],{localeMatcher:'lookup'}).join(',')"
            ),
            "zh-Latn-TW,zh-HK"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('sr-ME',{style:'unit',unit:'day'}).format(2)"),
            "2 dana"
        );
    }

    #[test]
    fn relative_time_formats_supported_languages_and_styles() {
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('en').format(-1,'days')"),
            "1 day ago"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('en',{style:'narrow'}).format(-0,'seconds')"),
            "0s ago"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('en',{numeric:'auto'}).format(-1,'day')"),
            "yesterday"
        );
        // ECMA-402 PartitionRelativeTimePattern searches the raw value's
        // ToString key before formatting/rounding a numeric relative time.
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('en',{numeric:'auto'}).format(0.0004,'second')"),
            "in 0 seconds"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('zh-CN').format(-3,'minute')"),
            "3分钟前"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('zh-CN',{numeric:'auto'}).format(2,'day')"),
            "后天"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('zh-Hant',{numeric:'auto'}).format(-2,'day')"),
            "前天"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('zh-TW').format(1.5,'hour')"),
            "1.5 小時後"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat(['fr','zh-Hans']).resolvedOptions().locale"),
            "fr"
        );
        assert_eq!(
            ok(
                "Intl.RelativeTimeFormat.supportedLocalesOf(['fr','en-US','zh-CN','zh-TW']).join(',')"
            ),
            "fr,en-US,zh-CN,zh-TW"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('pl-PL').format(1000,'day')"),
            "za 1000 dni"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('pl-PL').format(-1234.5,'day')"),
            "1234,5 dnia temu"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('pl-PL').format(-12000,'day')"),
            "12\u{00a0}000 dni temu"
        );
        assert_eq!(
            ok(
                "new Intl.RelativeTimeFormat('ar').formatToParts(2,'day').map(p=>p.type+':'+p.value).join('|')"
            ),
            "literal:خلال يومين"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('de',{numeric:'auto'}).format(-2,'day')"),
            "vorgestern"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('ru',{style:'narrow'}).format(-2,'day')"),
            "-2 дн."
        );
    }

    #[test]
    fn relative_time_parts_numbering_and_brand_checks() {
        assert_eq!(
            ok(
                "new Intl.RelativeTimeFormat('en').formatToParts(-1234.5,'weeks').map(p=>p.type+':'+p.value+':'+(p.unit||'')).join('|')"
            ),
            "integer:1:week|group:,:week|integer:234:week|decimal:.:week|fraction:5:week|literal: weeks ago:"
        );
        assert_eq!(
            ok(
                "new Intl.RelativeTimeFormat('zh-CN',{numeric:'auto'}).formatToParts(0,'day').map(p=>p.type+':'+p.value+':'+(p.unit||'')).join('|')"
            ),
            "literal:今天:"
        );
        assert_eq!(
            ok("new Intl.RelativeTimeFormat('en-u-nu-arab').format(1234.5,'day')"),
            "in ١٬٢٣٤٫٥ days"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US-u-nu-arab').format(1234.5)"),
            "١٬٢٣٤٫٥"
        );
        assert_eq!(
            ok(
                "new Intl.RelativeTimeFormat('en-u-nu-deva',{numberingSystem:'latn'}).resolvedOptions().locale"
            ),
            "en"
        );
        assert_eq!(
            ok(
                "new Intl.RelativeTimeFormat('en-u-nu-arab',{numberingSystem:'invalid'}).resolvedOptions().numberingSystem"
            ),
            "arab"
        );
        assert_eq!(error_name("Intl.RelativeTimeFormat()"), "TypeError");
        assert_eq!(
            error_name("new Intl.RelativeTimeFormat().format(Infinity,'day')"),
            "RangeError"
        );
        assert_eq!(
            error_name("new Intl.RelativeTimeFormat().format(1,'DAY')"),
            "RangeError"
        );
        assert_eq!(
            error_name(
                "Intl.RelativeTimeFormat.prototype.resolvedOptions.call(new Intl.NumberFormat())"
            ),
            "TypeError"
        );
        assert_eq!(
            error_name("Intl.RelativeTimeFormat.prototype.format.call({},1,'year')"),
            "TypeError"
        );
    }

    #[test]
    fn relative_time_uses_new_target_prototype() {
        assert_eq!(
            ok(
                "function R(){}; Object.getPrototypeOf(Reflect.construct(Intl.RelativeTimeFormat, [], R)) === R.prototype"
            ),
            "true"
        );
        assert_eq!(
            error_name(
                "Intl.NumberFormat.prototype.resolvedOptions.call(new Intl.RelativeTimeFormat())"
            ),
            "TypeError"
        );
    }

    #[test]
    fn intl_canonical_locale_array_like_and_variant_errors() {
        assert_eq!(
            ok("Intl.getCanonicalLocales({0:'en',2:'zh-CN',length:3}).join(',')"),
            "en,zh-CN"
        );
        assert_eq!(ok("Intl.getCanonicalLocales(12).length"), "0");
        assert_eq!(error_name("Intl.getCanonicalLocales([null])"), "TypeError");
        assert_eq!(
            error_name("Intl.getCanonicalLocales('de-gregory-gregory')"),
            "RangeError"
        );
        assert_eq!(error_name("Intl.getCanonicalLocales(' en')"), "RangeError");
    }

    #[test]
    fn segmenter_preserves_raw_utf16_and_real_locale_options() {
        assert_eq!(
            ok(
                r"let log=[];let s=new Intl.Segmenter(['xyz','sr'],{get localeMatcher(){log.push('locale');return 'lookup'},get granularity(){log.push('granularity');return 'grapheme'}});
                let raw='\ud800a\udc00';let parts=Array.from(s.segment(raw));[s.resolvedOptions().locale,log.join(','),parts.map(x=>x.segment.charCodeAt(0)).join(','),parts.every(x=>x.input===raw),s.segment(raw).containing(2).segment.charCodeAt(0)].join('|')"
            ),
            "sr|locale,granularity|55296,97,56320|true|56320"
        );
        assert_eq!(
            ok(
                r"Intl.Segmenter.supportedLocalesOf(['sr','fr','xyz','zh-CN'],{localeMatcher:'lookup'}).join(',')"
            ),
            "sr,fr,zh-CN"
        );
        assert_eq!(
            error_name("Intl.Segmenter.supportedLocalesOf('en',null)"),
            "TypeError"
        );
    }

    #[test]
    fn segmenter_uses_actual_complex_script_dictionary() {
        assert_eq!(
            ok(
                r"let text='北京市朝阳区位于中国。';let p=Array.from(new Intl.Segmenter('zh-CN',{granularity:'word'}).segment(text));[p.map(x=>x.segment).join('')===text,p.some(x=>x.isWordLike&&x.segment.length>1),p.at(-1).isWordLike].join('|')"
            ),
            "true|true|false"
        );
    }

    #[test]
    fn segmenter_complex_word_status_uses_actual_unicode_categories() {
        assert_eq!(
            ok(
                r"const s=new Intl.Segmenter('xyz',{granularity:'word'});Array.from(s.segment('नमस्ते दुनिया a\u0301')).map(x=>x.isWordLike).join(',')"
            ),
            "true,false,true,false,true"
        );
        assert_eq!(
            ok(
                r"const s=new Intl.Segmenter('en',{granularity:'word'});Array.from(s.segment('。 😀 !')).every(x=>!x.isWordLike)"
            ),
            "true"
        );
        assert_eq!(
            ok(
                r"const s=new Intl.Segmenter('en',{granularity:'word'});[...s.segment('² ½ Ⅷ')].filter(x=>x.segment!==' ').map(x=>x.isWordLike).join(',')"
            ),
            "false,false,true"
        );
    }

    #[test]
    fn segmenter_word_boundaries_have_utf16_indexes_and_word_flags() {
        assert_eq!(
            ok(
                "new Intl.Segmenter('en',{granularity:'word'}).segment('a b').toArray().map(function(s){return s.segment+':'+s.index+':'+(s.isWordLike?1:0);}).join(',')"
            ),
            "a:0:1, :1:0,b:2:1"
        );
        assert_eq!(
            ok(
                "Array.from(new Intl.Segmenter('en',{granularity:'word'}).segment('hi, there!')).map(function(s){return s.segment;}).join('|')"
            ),
            "hi|,| |there|!"
        );
        // A lone surrogate is still one UTF-16 unit, so the index of the next
        // segment does not shift when the host string is made well formed.
        assert_eq!(
            ok(
                "new Intl.Segmenter('en',{granularity:'grapheme'}).segment('\\uD83D\\uDE00x').toArray()[1].index"
            ),
            "2"
        );
    }

    #[test]
    fn segmenter_supports_graphemes_sentences_and_containing() {
        assert_eq!(
            ok(
                "new Intl.Segmenter('en').segment('a\\u0301b').toArray().map(function(s){return s.segment.length;}).join(',')"
            ),
            "2,1"
        );
        assert_eq!(
            ok(
                "new Intl.Segmenter('en',{granularity:'sentence'}).segment('One. Two!').toArray().length"
            ),
            "2"
        );
        assert_eq!(
            ok(
                "new Intl.Segmenter('en',{granularity:'word'}).segment('one two').containing(5).segment"
            ),
            "two"
        );
        assert_eq!(
            ok("new Intl.Segmenter('en').segment('abc').containing(3) === undefined"),
            "true"
        );
        assert_eq!(
            ok("new Intl.Segmenter('en').segment('abc').containing().segment"),
            "a"
        );
    }

    #[test]
    fn the_x_startup_pattern_constructs_without_arguments() {
        assert_eq!(
            ok("var s = new Intl.Segmenter; s.segment('abc').containing(1).segment"),
            "b"
        );
        assert_eq!(ok("typeof Intl.Segmenter"), "function");
    }

    #[test]
    fn segmenter_rejects_bad_options_and_requires_new() {
        assert_eq!(
            error_name("new Intl.Segmenter('en',{granularity:'bogus'})"),
            "RangeError"
        );
        assert_eq!(error_name("Intl.Segmenter()"), "TypeError");
    }

    #[test]
    fn number_format_covers_decimal_percent_currency_and_parts() {
        assert_eq!(
            ok("new Intl.NumberFormat('en-US').format(1234.5)"),
            "1,234.5"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US').format(-1234.5)"),
            "-1,234.5"
        );
        assert_eq!(ok("new Intl.NumberFormat('en-US').format(0)"), "0");
        assert_eq!(
            ok("new Intl.NumberFormat('en-US').format(1e21)"),
            "1,000,000,000,000,000,000,000"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{useGrouping:false}).format(1234.5)"),
            "1234.5"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{minimumFractionDigits:2,maximumFractionDigits:2}).format(1)"
            ),
            "1.00"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{style:'percent'}).format(0.25)"),
            "25%"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{style:'currency',currency:'USD'}).format(1234.5)"),
            "$1,234.50"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{style:'currency',currency:'JPY'}).format(1234.5)"),
            "¥1,235"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',currencyDisplay:'code'}).format(1)"
            ),
            "USD\u{00a0}1.00"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US').formatToParts(1234.5).map(function(p){return p.type+':'+p.value;}).join('|')"
            ),
            "integer:1|group:,|integer:234|decimal:.|fraction:5"
        );
        assert_eq!(
            ok(
                "[1000,1200,12345,123456,1234567,12345678].map(function(n){return new Intl.NumberFormat('en-US',{notation:'compact'}).format(n);}).join(',')"
            ),
            "1K,1.2K,12K,123K,1.2M,12M"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',notation:'compact',maximumFractionDigits:1}).format(1500000)"
            ),
            "$1.5M"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{notation:'compact'}).formatToParts(1200).map(function(p){return p.type+':'+p.value;}).join('|')"
            ),
            "integer:1|decimal:.|fraction:2|compact:K"
        );
        assert_eq!(
            ok("var f = new Intl.NumberFormat('en-US').format; f(1234.5)"),
            "1,234.5"
        );
        assert_eq!(ok("Intl.NumberFormat('en-US').format(2)"), "2");
    }

    #[test]
    fn number_format_exact_rounding_consistent_across_numeric_types() {
        assert_eq!(
            ok(
                "let nf=new Intl.NumberFormat('en-US',{roundingMode:'halfEven',roundingIncrement:5,minimumFractionDigits:2,maximumFractionDigits:2,useGrouping:false}); [nf.format(1.025),nf.format('-1.075'),nf.format('999999999999999999999999.975'),nf.format(100000000000000000001n)].join('|')"
            ),
            "1.00|-1.10|1000000000000000000000000.00|100000000000000000001.00"
        );
        assert_eq!(
            ok(
                "let nf=new Intl.NumberFormat('en-US',{maximumSignificantDigits:3,roundingMode:'floor',useGrouping:false}); [nf.format(999.99),nf.format('-0.009999'),nf.format('999999999999999999.9')].join('|')"
            ),
            "999|-0.01|999000000000000000"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'percent',minimumFractionDigits:1,maximumFractionDigits:1,roundingMode:'halfEven'}).format('0.1255')"
            ),
            "12.6%"
        );
        assert_eq!(
            ok(
                "let o=new Intl.NumberFormat('en-US',{minimumSignificantDigits:3}).resolvedOptions(); [o.minimumSignificantDigits,o.maximumSignificantDigits,Object.hasOwn(o,'minimumFractionDigits'),o.roundingIncrement,o.roundingMode,o.roundingPriority,o.trailingZeroDisplay].join('|')"
            ),
            "3|21|false|1|halfExpand|auto|auto"
        );
        assert_eq!(
            error_name(
                "new Intl.NumberFormat('en',{roundingIncrement:5,maximumSignificantDigits:3})"
            ),
            "TypeError"
        );
        assert_eq!(
            error_name("new Intl.NumberFormat('en',{roundingIncrement:5,maximumFractionDigits:2})"),
            "RangeError"
        );
    }

    #[test]
    fn bigint_locale_string_uses_exact_number_format_options_and_brand() {
        assert_eq!(
            ok("88776655n.toLocaleString('de-DE',{maximumSignificantDigits:4})"),
            "88.780.000"
        );
        assert_eq!(
            ok("Object(9007199254740993123456790n).toLocaleString('en-US',{useGrouping:false})"),
            "9007199254740993123456790"
        );
        assert_eq!(
            ok(
                "let n=-987654321987654321n;let opts={style:'currency',currency:'EUR'};n.toLocaleString('fr-FR',opts)===new Intl.NumberFormat('fr-FR',opts).format(n)"
            ),
            "true"
        );
        assert_eq!(
            error_name("BigInt.prototype.toLocaleString.call(false)"),
            "TypeError"
        );
        assert_eq!(error_name("123n.toLocaleString(null)"), "TypeError");
    }

    #[test]
    fn builtin_formatter_metadata_has_standard_own_key_order() {
        assert_eq!(
            ok(
                "let functions=[new Intl.NumberFormat().format,new Intl.DateTimeFormat().format,new Intl.Collator().compare,Object.getOwnPropertyDescriptor(Intl.NumberFormat.prototype,'format').get,Temporal.PlainDate.prototype.add];functions.map(f=>Reflect.ownKeys(f).join(',')).join('|')"
            ),
            "length,name|length,name|length,name|length,name|length,name"
        );
        assert_eq!(
            ok("Object.getOwnPropertyNames(Intl.NumberFormat).slice(0,2).join(',')"),
            "length,name"
        );
    }

    #[test]
    fn legacy_formatters_use_a_frozen_realm_symbol_and_preserve_brands() {
        assert_eq!(
            ok(
                "let n=Object.create(Intl.NumberFormat.prototype);let result=Intl.NumberFormat.call(n,'de-DE');let sym=Object.getOwnPropertySymbols(n)[0];let d=Object.getOwnPropertyDescriptor(n,sym);[result===n,sym.description,d.writable,d.enumerable,d.configurable,d.value instanceof Intl.NumberFormat,n.format(1234.5),n.format===n.format,n.resolvedOptions().locale].join('|')"
            ),
            "true|IntlLegacyConstructedSymbol|false|false|false|true|1.234,5|true|de-DE"
        );
        assert_eq!(
            ok(
                "let n=Intl.NumberFormat.call(Object.create(Intl.NumberFormat.prototype)); let d=Intl.DateTimeFormat.call(Object.create(Intl.DateTimeFormat.prototype),'en-US',{timeZone:'UTC'});[Object.getOwnPropertySymbols(n)[0]===Object.getOwnPropertySymbols(d)[0],d.format===d.format,n.format.name,d.format.name,n.format.length,d.format.length].join('|')"
            ),
            "true|true|||1|1"
        );
        for method in [
            "formatToParts(1)",
            "formatRange(1,2)",
            "formatRangeToParts(1,2)",
        ] {
            assert_eq!(
                error_name(&format!(
                    "let n=Intl.NumberFormat.call(Object.create(Intl.NumberFormat.prototype)); n.{method}"
                )),
                "TypeError"
            );
        }
        assert_eq!(
            error_name(
                "Intl.NumberFormat.call(Object.preventExtensions(Object.create(Intl.NumberFormat.prototype)))"
            ),
            "TypeError"
        );
        assert_eq!(
            error_name(
                "let n=Intl.NumberFormat.call(Object.create(Intl.NumberFormat.prototype)); Intl.NumberFormat.call(n)"
            ),
            "TypeError"
        );
        assert_eq!(
            ok(
                "let n=Intl.NumberFormat.call(Object.create(Intl.NumberFormat.prototype),'de-DE');let keys=[];let proxy=new Proxy(n,{get(t,k){keys.push(k.description);return t[k]}});let saved=Intl.NumberFormat.prototype.resolvedOptions;Intl.NumberFormat=function(){};[saved.call(proxy).locale,keys.join(',')].join('|')"
            ),
            "de-DE|IntlLegacyConstructedSymbol"
        );
        assert_eq!(
            error_name(
                "Intl.NumberFormat.prototype.resolvedOptions.call(new Intl.DateTimeFormat())"
            ),
            "TypeError"
        );
        assert_eq!(
            error_name(
                "Intl.DateTimeFormat.prototype.resolvedOptions.call(new Intl.NumberFormat())"
            ),
            "TypeError"
        );
    }

    #[test]
    fn bound_formatter_identity_survives_collection_and_receiver_lifetime() {
        let mut parsed = parse_document("<!doctype html><html><body></body></html>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        // Keep only the formatter objects in JS globals. The Rust values
        // below are not GC roots, so only the hidden cache can retain these
        // bound functions through collection.
        let number = runtime
            .execute(
                &mut parsed.dom,
                "var n=new Intl.NumberFormat('en-US');n.format",
            )
            .unwrap()
            .value;
        let date = runtime
            .execute(
                &mut parsed.dom,
                "var d=new Intl.DateTimeFormat('en-US',{timeZone:'UTC'});d.format",
            )
            .unwrap()
            .value;
        runtime.collect_garbage();
        assert_eq!(
            runtime.execute(&mut parsed.dom, "n.format").unwrap().value,
            number
        );
        assert_eq!(
            runtime.execute(&mut parsed.dom, "d.format").unwrap().value,
            date
        );
        runtime
            .execute(&mut parsed.dom, "var b1=n.format;var b2=d.format;")
            .unwrap();
        let outcome = runtime
            .execute(
                &mut parsed.dom,
                "[n.format===b1,d.format===b2,b1(12.5)].join('|')",
            )
            .unwrap();
        assert_eq!(outcome.value.to_js_string().to_lossy(), "true|true|12.5");
        runtime.execute(&mut parsed.dom, "n=null;d=null;").unwrap();
        runtime.collect_garbage();
        let outcome = runtime
            .execute(&mut parsed.dom, "[b1(12.5),typeof b2(0)].join('|')")
            .unwrap();
        assert_eq!(outcome.value.to_js_string().to_lossy(), "12.5|string");
    }

    #[test]
    fn number_range_exact_endpoints_and_localized_shared_affixes() {
        assert_eq!(
            ok(
                "let n=new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',maximumFractionDigits:0}); [n.formatRange(3,5),n.formatRange(2.9,3.1)].join('|')"
            ),
            "$3 – $5|~$3"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',signDisplay:'always'}).formatRange(2.9,3.1)"
            ),
            "+$2.90–3.10"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('pt-PT',{style:'currency',currency:'EUR',maximumFractionDigits:0}).formatRange(3,5)"
            ),
            "3 - 5\u{a0}€"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US').formatRange('987654321987654321','987654321987654322')"
            ),
            "987,654,321,987,654,321–987,654,321,987,654,322"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',maximumFractionDigits:0}).formatRangeToParts(3,5).map(p=>p.type+':'+p.value+':'+p.source).join('|')"
            ),
            "currency:$:startRange|integer:3:startRange|literal: – :shared|currency:$:endRange|integer:5:endRange"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'unit',unit:'meter',unitDisplay:'long'}).formatRange(1,2)"
            ),
            "1–2 meters"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('ar',{style:'unit',unit:'meter',unitDisplay:'long'}).formatRange(1,2)"
            ),
            "1–2 متر"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{useGrouping:false}).formatRange('0x20000000000001','0x20000000000002')"
            ),
            "9007199254740993–9007199254740994"
        );
        assert_eq!(
            ok(
                "let n=new Intl.NumberFormat('en-US',{useGrouping:false}); [n.formatRange(0,-0),n.formatRange(-0,0)].join('|')"
            ),
            "0–-0|-0 – 0"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'unit',unit:'meter',unitDisplay:'long',notation:'scientific'}).formatRange(1000,2000)"
            ),
            "1E3 – 2E3 meters"
        );
        assert_eq!(ok("new Intl.NumberFormat('en-US').format('1e309')"), "∞");
        assert_eq!(ok("new Intl.NumberFormat('en-US').format('-1e-500')"), "-0");
        assert_eq!(
            error_name("new Intl.NumberFormat().formatRange(undefined,1)"),
            "TypeError"
        );
        assert_eq!(
            error_name("new Intl.NumberFormat().formatRange(NaN,1)"),
            "RangeError"
        );
        assert_eq!(
            ok(
                "let a=[];try{new Intl.NumberFormat().formatRange({valueOf(){a.push('start');return NaN}},{valueOf(){a.push('end');throw 'end'}})}catch(e){a.push(e)} a.join(',')"
            ),
            "start,end,end"
        );
    }

    #[test]
    fn number_format_uses_actual_localized_patterns_and_notation() {
        assert_eq!(
            ok(
                "let p=new Intl.NumberFormat('ar',{style:'currency',currency:'USD'}).formatToParts('-1234.56'); [p[0].type,p[0].value,p[1].type,p[1].value].join('|')"
            ),
            "literal|\u{200f}\u{200e}|minusSign|-"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-IN').format(1234567.25)"),
            "12,34,567.25"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('de-DE',{style:'currency',currency:'EUR'}).format(-1234.5)"),
            "-1.234,50\u{00a0}€"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',currencySign:'accounting'}).format(-1.5)"
            ),
            "($1.50)"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('zh-TW',{notation:'compact'}).format(987654321)"),
            "9.9億"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('de-DE',{notation:'compact',compactDisplay:'long'}).format(1234567)"
            ),
            "1,2 Millionen"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('ja-JP',{notation:'engineering',maximumFractionDigits:2}).format('0.000159')"
            ),
            "159E-6"
        );
        assert_eq!(
            ok(
                "new Intl.NumberFormat('en-US',{style:'currency',currency:'USD',currencyDisplay:'name'}).format(2)"
            ),
            "2.00 US dollars"
        );
        assert_eq!(
            ok("Intl.NumberFormat.supportedLocalesOf(['en-IN','de-DE','th','xx-YY']).join(',')"),
            "en-IN,de-DE,th"
        );
    }

    #[test]
    fn number_format_validates_currency_and_formats_scientific_notation() {
        assert_eq!(
            error_name("new Intl.NumberFormat('en-US',{style:'currency'})"),
            "TypeError"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{notation:'scientific'}).format(12345)"),
            "1.235E4"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('en-US',{style:'percent',currency:'USD'}).format(0.5)"),
            "50%"
        );
    }

    #[test]
    fn date_time_format_uses_en_us_fields_and_utc() {
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',year:'numeric',month:'long',day:'numeric'}).format(new Date(Date.UTC(2026,10,2)))"
            ),
            "November 2, 2026"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC'}).format(new Date(Date.UTC(2026,10,2)))"
            ),
            "11/2/2026"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',hour:'numeric',minute:'2-digit',hour12:true}).format(new Date(Date.UTC(2026,10,2,15,5)))"
            ),
            "3:05 PM"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',hour:'numeric',minute:'2-digit',hour12:false}).format(new Date(Date.UTC(2026,10,2,15,5)))"
            ),
            "15:05"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',hour:'numeric',minute:'2-digit',hourCycle:'h11'}).format(new Date(Date.UTC(2026,10,2,0,5)))"
            ),
            "0:05 AM"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',weekday:'long',year:'numeric',month:'long',day:'numeric'}).format(new Date(Date.UTC(2026,10,2)))"
            ),
            "Monday, November 2, 2026"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',dateStyle:'short'}).format(new Date(Date.UTC(2026,10,2)))"
            ),
            "11/2/26"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('en-US',{timeZone:'UTC',hour:'2-digit',minute:'2-digit'}).formatToParts(new Date(Date.UTC(2026,10,2,15,5))).map(function(p){return p.type;}).join(',')"
            ),
            "hour,literal,minute,literal,dayPeriod"
        );
        assert_eq!(
            ok("new Intl.DateTimeFormat('en-US',{timeZone:'UTC'}).resolvedOptions().timeZone"),
            "UTC"
        );
        assert_eq!(
            ok(
                "var f = new Intl.DateTimeFormat('en-US',{timeZone:'UTC',year:'numeric'}).format; f(new Date(Date.UTC(2026,10,2)))"
            ),
            "2026"
        );
    }

    #[test]
    fn date_time_format_projects_real_calendars_and_leap_months() {
        assert_eq!(
            ok(r"
          const d=new Date(Date.UTC(2024,2,15));
          function fields(cal,opts){
            const f=new Intl.DateTimeFormat('en',{calendar:cal,timeZone:'UTC',...opts});
            return [f.resolvedOptions().calendar,
              ...f.formatToParts(d).filter(p=>p.type!=='literal').map(p=>p.type+':'+p.value)];
          }
          const b=fields('buddhist',{year:'numeric',month:'numeric',day:'numeric'});
          const h=fields('hebrew',{year:'numeric',month:'long',day:'numeric'});
          [b.includes('year:2567'),h.includes('year:5784'),h.includes('month:Adar II')].join('|')
        "),
            "true|true|true"
        );
        assert_eq!(
            ok(r"
          const f=new Intl.DateTimeFormat('zh-CN',{calendar:'chinese',timeZone:'UTC',year:'numeric',month:'long',day:'numeric'});
          const p=f.formatToParts(new Date(Date.UTC(2020,4,23)));
          [p.some(t=>t.type==='relatedYear'&&t.value==='2020'),
           p.some(t=>t.type==='month'&&t.value.includes('闰'))].join('|')
        "),
            "true|true"
        );
        assert_eq!(
            ok(
                "new Intl.DateTimeFormat('de-DE',{calendar:'iso8601',timeZone:'UTC'}).format(new Date(Date.UTC(2026,0,4)))"
            ),
            "2026-01-04"
        );
    }

    #[test]
    fn date_time_zone_primary_names_and_cldr_aliases_are_real() {
        assert_eq!(
            ok(r"
          const names=Intl.supportedValuesOf('timeZone');
          const a=new Intl.DateTimeFormat('en-US',{timeZone:'Asia/Calcutta',timeZoneName:'long',hour:'numeric'});
          const b=new Intl.DateTimeFormat('en-US',{timeZone:'Asia/Kolkata',timeZoneName:'long',hour:'numeric'});
          [names.includes('UTC'),names.includes('Etc/GMT+12'),names.includes('Australia/Sydney'),
           names.includes('Asia/Kolkata'),a.format(0)===b.format(0)].join('|')
        "),
            "true|true|true|true|true"
        );
    }

    #[test]
    fn date_locale_methods_use_real_timezone_and_distinct_default_fields() {
        assert_eq!(
            ok(r"
          const d=new Date(Date.UTC(2024,0,1,12,3,5));
          const opts={timeZone:'America/New_York',hourCycle:'h23'};
          [d.toLocaleString('en-US',opts),d.toLocaleDateString('en-US',opts),
           d.toLocaleTimeString('en-US',opts),
           d.toLocaleDateString('en-US',{timeZone:'America/New_York',hour:'2-digit',hourCycle:'h23'})].join('|')
        "),
            "1/1/2024, 07:03:05|1/1/2024|07:03:05|1/1/2024, 07"
        );
        assert_eq!(
            error_name("new Date(0).toLocaleDateString('en',{timeStyle:'short'})"),
            "TypeError"
        );
        assert_eq!(
            error_name("new Date(0).toLocaleTimeString('en',{dateStyle:'short'})"),
            "TypeError"
        );
        assert_eq!(
            ok("new Date(NaN).toLocaleString(undefined,{timeZone:'invalid'})"),
            "Invalid Date"
        );
    }

    #[test]
    fn date_time_format_rejects_unknown_time_zones_and_invalid_dates() {
        // A real IANA zone was unsupported before. Now verify its actual
        // offsets, including daylight saving, in addition to rejecting truly
        // unknown identifiers. Chrome and the bundled IANA data agree.
        assert_eq!(
            ok(r"
            const f=new Intl.DateTimeFormat('en-US',{
                timeZone:'America/New_York',hour:'2-digit',minute:'2-digit',
                hourCycle:'h23',timeZoneName:'longOffset'
            });
            [f.resolvedOptions().timeZone,...[Date.UTC(2024,0,1,12),Date.UTC(2024,6,1,12)]
              .map(d=>f.formatToParts(d).filter(x=>x.type==='hour'||x.type==='timeZoneName')
                  .map(x=>x.value).join(':'))].join('|')
            "),
            "America/New_York|07:GMT-05:00|08:GMT-04:00"
        );
        assert_eq!(
            error_name("new Intl.DateTimeFormat('en-US',{timeZone:'Mars/Olympus'})"),
            "RangeError"
        );
        assert_eq!(
            error_name("new Intl.DateTimeFormat('en-US').format(new Date(NaN))"),
            "RangeError"
        );
        assert_eq!(
            error_name("new Intl.DateTimeFormat('en-US',{dateStyle:'full',year:'numeric'})"),
            "TypeError"
        );
    }

    #[test]
    fn plural_rules_actual_cldr_rounding_notation_and_ranges() {
        assert_eq!(
            ok("let p=new Intl.PluralRules('ar');[0,1,2,3,11,100].map(x=>p.select(x)).join(',')"),
            "zero,one,two,few,many,other"
        );
        assert_eq!(
            ok("new Intl.PluralRules('ar').resolvedOptions().pluralCategories.join(',')"),
            "zero,one,two,few,many,other"
        );
        assert_eq!(
            ok(
                "new Intl.PluralRules('ru',{minimumFractionDigits:2,maximumFractionDigits:2}).select(1)"
            ),
            "other"
        );
        assert_eq!(
            ok("new Intl.PluralRules('fr',{notation:'compact'}).select(1500000)"),
            "many"
        );
        assert_eq!(
            ok("new Intl.PluralRules('fr',{notation:'scientific'}).select(.001)"),
            "many"
        );
        assert_eq!(ok("new Intl.PluralRules('ar').selectRange(0,1)"), "zero");
        // Current ECMA-402 ResolvePluralRange returns the category for
        // identical formatted strings, including endpoints rounded alike.
        assert_eq!(
            ok("new Intl.PluralRules('en',{maximumFractionDigits:0}).selectRange(.9,1.1)"),
            "one"
        );
        // Current ToIntlMathematicalValue accepts BigInts exactly. Russian
        // cardinal rules distinguish the final decimal digits beyond 2^53.
        assert_eq!(
            ok("new Intl.PluralRules('ru').select(9007199254740993123456791n)"),
            "one"
        );
        assert_eq!(
            ok("Intl.PluralRules.supportedLocalesOf(['ar-EG','sl','gv','zz-ZZ']).join(',')"),
            "ar-EG,sl,gv"
        );
        assert_eq!(
            ok(
                "let seen=[];try{new Intl.PluralRules('en').selectRange({valueOf(){seen.push('start');return NaN}},{valueOf(){seen.push('end');throw 7}})}catch(e){seen.push(e)} seen.join(',')"
            ),
            "start,end,7"
        );
        assert_eq!(error_name("Intl.PluralRules()"), "TypeError");
        assert_eq!(
            error_name("Intl.PluralRules.prototype.resolvedOptions.call(new Intl.NumberFormat())"),
            "TypeError"
        );
    }

    #[test]
    fn plural_rules_cardinal_and_ordinal_english() {
        assert_eq!(ok("new Intl.PluralRules('en').select(1)"), "one");
        assert_eq!(ok("new Intl.PluralRules('en').select(2)"), "other");
        assert_eq!(ok("new Intl.PluralRules('en').select(1.5)"), "other");
        assert_eq!(
            ok(
                "[1,2,3,4,11,21,22,23].map(function(n){return new Intl.PluralRules('en',{type:'ordinal'}).select(n);}).join(',')"
            ),
            "one,two,few,other,other,one,two,few"
        );
        assert_eq!(
            ok("new Intl.PluralRules('en').resolvedOptions().pluralCategories.join(',')"),
            "one,other"
        );
    }

    #[test]
    fn collator_uses_real_locale_tailoring_and_bound_function_identity() {
        assert_eq!(ok("new Intl.Collator('en').compare('o\\u0308','ö')"), "0");
        assert_eq!(
            ok("new Intl.Collator('en',{numeric:true}).compare('2','10')"),
            "-1"
        );
        assert_eq!(
            ok("new Intl.Collator('en',{sensitivity:'base'}).compare('A','á')"),
            "0"
        );
        assert_eq!(
            ok("new Intl.Collator('en',{ignorePunctuation:true}).compare('', '*')"),
            "0"
        );
        assert_eq!(
            ok("new Intl.Collator('de-u-co-phonebk').resolvedOptions().collation"),
            "phonebk"
        );
        assert_eq!(
            ok("new Intl.Collator('en-u-co-phonebk').resolvedOptions().collation"),
            "default"
        );
        assert_eq!(
            ok("new Intl.Collator('en-u-kn').resolvedOptions().numeric"),
            "true"
        );
        assert_eq!(
            ok("Intl.Collator.supportedLocalesOf(['pa-Hans-PK','pa-PK','pa-Hans','pa']).length"),
            "4"
        );
        assert_eq!(
            ok("var c=new Intl.Collator('de'); [c.compare===c.compare,c.compare.name].join(',')"),
            "true,"
        );
        assert_eq!(ok("'2'.localeCompare('10','en',{numeric:true})"), "-1");
        assert_eq!(
            error_name("Intl.Collator.prototype.resolvedOptions.call(new Intl.ListFormat())"),
            "TypeError"
        );
    }

    #[test]
    fn collator_canonical_and_number_locales_use_real_data() {
        assert_eq!(
            ok(
                "[new Intl.Collator('en').compare('a','b'), new Intl.Collator('en').compare('b','a'), new Intl.Collator('en').compare('a','a')].join(',')"
            ),
            "-1,1,0"
        );
        assert_eq!(
            ok("var c = new Intl.Collator('en').compare; c('a','b')"),
            "-1"
        );
        assert_eq!(
            ok("Intl.getCanonicalLocales(['EN-us','en-US','zh-hant-tw']).join(',')"),
            "en-US,zh-Hant-TW"
        );
        assert_eq!(
            ok("Intl.NumberFormat.supportedLocalesOf(['en-GB','fr','en-US','xx-YY']).join(',')"),
            "en-GB,fr,en-US"
        );
        assert_eq!(
            ok("new Intl.NumberFormat('fr').format(1234.5)"),
            "1\u{202f}234,5"
        );
        assert_eq!(
            error_name("Intl.getCanonicalLocales('not a locale')"),
            "RangeError"
        );
    }

    #[test]
    fn intl_instances_have_their_interface_tags() {
        assert_eq!(
            ok("Object.prototype.toString.call(new Intl.NumberFormat())"),
            "[object Intl.NumberFormat]"
        );
        assert_eq!(
            ok("Object.prototype.toString.call(new Intl.Segmenter().segment('a'))"),
            "[object Object]"
        );
    }
}
