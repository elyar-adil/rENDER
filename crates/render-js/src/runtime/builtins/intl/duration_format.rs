//! ECMA-402 `DurationFormat` with exact integer/nanosecond arithmetic, CLDR
//! numeric and unit patterns, and the shared ICU4X `ListFormat` implementation.
use super::SignDisplay;
use super::list_format::{self, ListOptions, ListStyle, ListType};
use super::unit_format::{self, Decimal, Grouping, NumberPartsOptions, UnitWidth};
use crate::runtime::builtins::temporal::duration::DurationRecord;
use crate::utf16::JsString;

pub(super) const UNIT_NAMES: [&str; 10] = [
    "years",
    "months",
    "weeks",
    "days",
    "hours",
    "minutes",
    "seconds",
    "milliseconds",
    "microseconds",
    "nanoseconds",
];
const SINGULAR: [&str; 10] = [
    "year",
    "month",
    "week",
    "day",
    "hour",
    "minute",
    "second",
    "millisecond",
    "microsecond",
    "nanosecond",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BaseStyle {
    Long,
    Short,
    Narrow,
    Digital,
}

impl BaseStyle {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
            Self::Digital => "digital",
        }
    }

    pub(super) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "long" => Self::Long,
            "short" => Self::Short,
            "narrow" => Self::Narrow,
            "digital" => Self::Digital,
            _ => return None,
        })
    }

    const fn list_style(self) -> ListStyle {
        match self {
            Self::Long => ListStyle::Long,
            Self::Short | Self::Digital => ListStyle::Short,
            Self::Narrow => ListStyle::Narrow,
        }
    }

    const fn unit_style(self) -> UnitStyle {
        match self {
            Self::Long => UnitStyle::Long,
            Self::Short | Self::Digital => UnitStyle::Short,
            Self::Narrow => UnitStyle::Narrow,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnitStyle {
    Long,
    Short,
    Narrow,
    Numeric,
    TwoDigit,
    /// Subseconds share the preceding unit's decimal fraction.
    Fractional,
}

impl UnitStyle {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
            Self::Numeric | Self::Fractional => "numeric",
            Self::TwoDigit => "2-digit",
        }
    }

    pub(super) fn parse(value: &str, unit: usize) -> Option<Self> {
        Some(match value {
            "long" => Self::Long,
            "short" => Self::Short,
            "narrow" => Self::Narrow,
            "numeric" if unit >= 4 => Self::Numeric,
            "2-digit" if (4..=6).contains(&unit) => Self::TwoDigit,
            _ => return None,
        })
    }

    const fn numeric(self) -> bool {
        matches!(self, Self::Numeric | Self::TwoDigit)
    }

    const fn width(self) -> Option<UnitWidth> {
        match self {
            Self::Long => Some(UnitWidth::Long),
            Self::Short => Some(UnitWidth::Short),
            Self::Narrow => Some(UnitWidth::Narrow),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnitOption {
    pub(super) style: UnitStyle,
    pub(super) always: bool,
}

impl Default for UnitOption {
    fn default() -> Self {
        Self {
            style: UnitStyle::Short,
            always: false,
        }
    }
}

/// `GetDurationUnitOptions` defaults, including the fractional subseconds
/// transition and the context-sensitive two-digit minute/second styles.
/// The caller observes the requested style/display properties in spec order.
pub(super) fn unit_default(
    index: usize,
    requested: Option<UnitStyle>,
    base: BaseStyle,
    previous: Option<UnitStyle>,
    two_digit_hours: bool,
) -> UnitOption {
    let (mut style, mut always) = if let Some(style) = requested {
        (style, true)
    } else if base == BaseStyle::Digital {
        (
            if index >= 4 {
                UnitStyle::Numeric
            } else {
                UnitStyle::Short
            },
            (4..=6).contains(&index),
        )
    } else if previous.is_some_and(|prev| prev.numeric() || prev == UnitStyle::Fractional) {
        (UnitStyle::Numeric, index == 5 || index == 6)
    } else {
        (base.unit_style(), false)
    };
    if index >= 7 && style == UnitStyle::Numeric {
        style = UnitStyle::Fractional;
        always = false;
    }
    if index == 4 && two_digit_hours && style.numeric()
        || (index == 5 || index == 6) && previous.is_some_and(UnitStyle::numeric) && style.numeric()
    {
        style = UnitStyle::TwoDigit;
    }
    UnitOption { style, always }
}

pub(super) fn valid_option(option: UnitOption, previous: Option<UnitStyle>) -> bool {
    if option.style == UnitStyle::Fractional && option.always {
        return false;
    }
    match previous {
        Some(UnitStyle::Fractional) => option.style == UnitStyle::Fractional,
        Some(previous) if previous.numeric() => {
            option.style.numeric() || option.style == UnitStyle::Fractional
        }
        _ => true,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DurationOptions {
    pub(super) locale: String,
    pub(super) numbering: String,
    pub(super) style: BaseStyle,
    pub(super) units: [UnitOption; 10],
    pub(super) fractional_digits: Option<u8>,
}

pub(super) type DurationPart = (String, String, Option<&'static str>);
type Parts = Vec<DurationPart>;

fn tag_unit(parts: Vec<(String, String)>, index: usize) -> Parts {
    parts
        .into_iter()
        .map(|(kind, value)| (kind, value, Some(SINGULAR[index])))
        .collect()
}

/// Convert units to the exact integer coefficient and base-10 scale for
/// the current unit. No binary64 arithmetic after the validated record:
/// each field is an exact i128 and its nanosecond-scaled sum fits i128
/// by Temporal's duration validity bound.
fn fractional_value(values: &[i128; 10], index: usize) -> (i128, usize) {
    let scale = (9 - index) * 3;
    let magnitude = values[index..]
        .iter()
        .enumerate()
        .map(|(i, value)| {
            *value * 10i128.pow(u32::try_from(scale - i * 3).expect("fraction scale"))
        })
        .sum();
    (magnitude, scale)
}

impl DurationOptions {
    fn decimal_parts(
        &self,
        index: usize,
        value: (i128, usize),
        sign_visible: bool,
        negative: bool,
        has_fraction: bool,
        width: Option<UnitWidth>,
    ) -> Parts {
        let (magnitude, scale) = value;
        let digits = if has_fraction {
            self.fractional_digits
        } else {
            None
        };
        let min_fraction = digits.unwrap_or(0);
        let max_fraction = digits.unwrap_or(if has_fraction { 9 } else { 0 });
        let min_integer = if self.units[index].style == UnitStyle::TwoDigit {
            2
        } else {
            1
        };
        let number =
            Decimal::from_scaled(magnitude, scale, sign_visible && negative && magnitude == 0);
        tag_unit(
            unit_format::decimal_parts(
                &NumberPartsOptions {
                    locale: &self.locale,
                    numbering: &self.numbering,
                    grouping: if width.is_some() {
                        Grouping::Auto
                    } else {
                        Grouping::Never
                    },
                    min_integer,
                    min_fraction,
                    max_fraction,
                    trunc: true,
                    sign: if sign_visible {
                        SignDisplay::Auto
                    } else {
                        SignDisplay::Never
                    },
                    unit: width.map(|width| (SINGULAR[index], width)),
                },
                number,
            ),
            index,
        )
    }

    fn numeric_parts(
        &self,
        values: &[i128; 10],
        first: usize,
        mut sign_visible: bool,
        negative: bool,
    ) -> Parts {
        let (seconds, scale) = fractional_value(values, 6);
        let show_h = first == 4 && (values[4] != 0 || self.units[4].always);
        let show_s = seconds != 0 || self.units[6].always;
        let show_m = first <= 5 && ((show_h && show_s) || values[5] != 0 || self.units[5].always);
        let (hm, ms, _) = unit_format::digital_format(&self.locale, &self.numbering);
        let mut parts = Vec::new();
        if show_h {
            parts.extend(self.decimal_parts(
                4,
                (values[4], 0),
                sign_visible,
                negative,
                false,
                None,
            ));
            sign_visible = false;
        }
        if show_m {
            if show_h {
                parts.push(("literal".to_owned(), hm.to_owned(), None));
            }
            parts.extend(self.decimal_parts(
                5,
                (values[5], 0),
                sign_visible,
                negative,
                false,
                None,
            ));
            sign_visible = false;
        }
        if show_s {
            if show_m {
                parts.push(("literal".to_owned(), ms.to_owned(), None));
            }
            parts.extend(self.decimal_parts(
                6,
                (seconds, scale),
                sign_visible,
                negative,
                true,
                None,
            ));
        }
        parts
    }

    pub(super) fn parts(&self, record: DurationRecord) -> Option<Parts> {
        let values = record.exact();
        let negative = record.sign() < 0;
        let mut sign_visible = true;
        let mut groups: Vec<Parts> = Vec::new();
        for (index, option) in self.units.iter().enumerate() {
            if option.style.numeric() {
                let group = self.numeric_parts(&values, index, sign_visible, negative);
                if !group.is_empty() {
                    groups.push(group);
                }
                break;
            }
            let width = option.style.width()?;
            let fractional = index < 9 && self.units[index + 1].style == UnitStyle::Fractional;
            let (value, scale) = if fractional {
                fractional_value(&values, index)
            } else {
                (values[index], 0)
            };
            if value != 0 || option.always {
                groups.push(self.decimal_parts(
                    index,
                    (value, scale),
                    sign_visible,
                    negative,
                    fractional,
                    Some(width),
                ));
                sign_visible = false;
            }
            if fractional {
                break;
            }
        }
        let strings = groups
            .iter()
            .map(|parts| {
                JsString::from(
                    parts
                        .iter()
                        .map(|(_, value, _)| value.as_str())
                        .collect::<String>(),
                )
            })
            .collect();
        let list = list_format::format_parts(
            &ListOptions {
                locale: self.locale.clone(),
                kind: ListType::Unit,
                style: self.style.list_style(),
            },
            strings,
        )?;
        let mut groups = groups.into_iter();
        let mut result = Vec::new();
        for (kind, value) in list {
            if kind == "element" {
                result.extend(groups.next()?);
            } else {
                result.push(("literal".to_owned(), value.to_lossy(), None));
            }
        }
        Some(result)
    }
}
