//! Real timezone conversion and Unicode CLDR Gregorian date/time formatting.
//! Non-Gregorian calendars are not exposed until their arithmetic and pattern
//! data are both implemented; ISO dates share the Gregorian display calendar.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
use super::{
    date_locale_data::{self, LocaleData},
    date_pattern::{self, Field, Kind, Token},
    unit_format,
};
use crate::runtime::{JsRuntime, builtins::temporal::time_zone::DateTimeZone};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DateTimeFormatOptions {
    pub(super) locale: String,
    pub(super) calendar: &'static str,
    pub(super) numbering: String,
    pub(super) zone: DateTimeZone,
    pub(super) pattern: Arc<[Token]>,
    pub(super) data: Arc<LocaleData>,
    pub(super) date_style: Option<String>,
    pub(super) time_style: Option<String>,
    /// Explicit fields before defaulting to legacy year/month/day.
    pub(super) requested_fields: Arc<[Field]>,
    pub(super) hour_symbol: char,
}

/// Temporal's wall values do not have a time zone. Keep exact nanoseconds for
/// those values (including the portion outside legacy `TimeClip`), while the
/// constructor for ordinary legacy inputs carries out `TimeClip`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Input {
    pub(super) epoch_nanos: i128,
    pub(super) is_plain: bool,
}

impl Input {
    pub(super) fn legacy(milliseconds: f64) -> Option<Self> {
        if !milliseconds.is_finite() || milliseconds.abs() > 8_640_000_000_000_000.0 {
            return None;
        }
        Some(Self {
            epoch_nanos: milliseconds.trunc() as i128 * 1_000_000,
            is_plain: false,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TemporalFormatKind {
    Instant,
    Date,
    DateTime,
    Time,
    YearMonth,
    MonthDay,
}

impl TemporalFormatKind {
    fn allows(self, kind: Kind) -> bool {
        use Kind::{Day, Era, Month, Weekday, Year, Zone};
        let date = matches!(kind, Era | Year | Month | Day | Weekday);
        let time = !date && kind != Zone;
        match self {
            Self::Instant => true,
            Self::Date => date,
            Self::Time => time,
            Self::DateTime => kind != Zone,
            Self::YearMonth => matches!(kind, Era | Year | Month),
            Self::MonthDay => matches!(kind, Month | Day),
        }
    }

    fn default_fields(self, hour: char) -> Vec<Field> {
        let symbols = match self {
            Self::Instant | Self::DateTime => vec!['y', 'M', 'd', hour, 'm', 's'],
            Self::Date => vec!['y', 'M', 'd'],
            Self::Time => vec![hour, 'm', 's'],
            Self::YearMonth => vec!['y', 'M'],
            Self::MonthDay => vec!['M', 'd'],
        };
        symbols
            .into_iter()
            .map(|symbol| Field { symbol, width: 1 })
            .collect()
    }
}

/// ECMA-402 `GetDateTimeFormat`: adjust the real locale pattern to the Temporal
/// data model without deleting punctuation by heuristic or changing the
/// formatter's publicly observable resolved options.
pub(super) fn temporal_options(
    options: &DateTimeFormatOptions,
    kind: TemporalFormatKind,
) -> Option<DateTimeFormatOptions> {
    let data = &options.data;
    let decimal = date_locale_data::decimal_symbol(&options.locale, &options.numbering);
    let pattern = if options.date_style.is_some() || options.time_style.is_some() {
        let filtered = |tokens: Vec<Token>| {
            let before = date_pattern::fields(&tokens);
            let mut fields: Vec<_> = before
                .iter()
                .copied()
                .filter(|field| field.kind().is_some_and(|k| kind.allows(k)))
                .collect();
            if let Some(field) = fields.iter_mut().find(|f| f.kind() == Some(Kind::Hour)) {
                field.symbol = options.hour_symbol;
            }
            if fields.is_empty() {
                Vec::new()
            } else if fields == before {
                tokens
            } else {
                // CLDR skeletons generate the correct punctuation and spacing
                // for the remaining field set (e.g. MonthDay without a year).
                date_pattern::components(data, &fields, decimal)
            }
        };
        let date_tokens = options
            .date_style
            .as_deref()
            .and_then(|s| data.style("date", s))
            .map_or_else(Vec::new, |s| filtered(date_pattern::parse(s)));
        let time_tokens = options
            .time_style
            .as_deref()
            .and_then(|s| data.style("time", s))
            .map_or_else(Vec::new, |s| filtered(date_pattern::parse(s)));
        if date_tokens.is_empty() {
            time_tokens
        } else if time_tokens.is_empty() {
            date_tokens
        } else {
            date_pattern::join(
                data,
                date_tokens,
                time_tokens,
                options.date_style.as_deref().unwrap_or("short"),
            )
        }
    } else {
        let mut fields: Vec<_> = options
            .requested_fields
            .iter()
            .copied()
            .filter(|f| f.kind().is_some_and(|k| kind.allows(k)))
            .collect();
        let substantive = |f: &Field| !matches!(f.kind(), Some(Kind::Zone | Kind::Era));
        if !fields.iter().any(substantive) {
            if options.requested_fields.iter().any(substantive) {
                // A real but incompatible explicit field (e.g. hour for Date)
                // does not become an unrelated default format.
                return None;
            }
            for field in kind.default_fields(options.hour_symbol) {
                if !fields.iter().any(|f| f.kind() == field.kind()) {
                    fields.push(field);
                }
            }
        }
        date_pattern::components(data, &fields, decimal)
    };
    if pattern.is_empty() {
        return None;
    }
    Some(DateTimeFormatOptions {
        pattern: pattern.into(),
        ..options.clone()
    })
}

pub(super) fn hour_symbol(cycle: &str) -> Option<char> {
    Some(match cycle {
        "h11" => 'K',
        "h12" => 'h',
        "h23" => 'H',
        "h24" => 'k',
        _ => return None,
    })
}
pub(super) fn hour_cycle(symbol: char) -> &'static str {
    match symbol {
        'K' => "h11",
        'h' => "h12",
        'k' => "h24",
        _ => "h23",
    }
}

pub(super) fn field_style(field: Field) -> Option<(&'static str, &'static str)> {
    let kind = field.kind()?;
    let numeric = if field.width == 2 {
        "2-digit"
    } else {
        "numeric"
    };
    let textual = match field.width {
        4 => "long",
        5 => "narrow",
        _ => "short",
    };
    Some(match kind {
        Kind::Era => ("era", textual),
        Kind::Year => ("year", numeric),
        Kind::Month => ("month", if field.width <= 2 { numeric } else { textual }),
        Kind::Day => ("day", numeric),
        Kind::Weekday => ("weekday", textual),
        Kind::DayPeriod => ("dayPeriod", textual),
        Kind::Hour => ("hour", numeric),
        Kind::Minute => ("minute", numeric),
        Kind::Second => ("second", numeric),
        Kind::Fraction => return None,
        Kind::Zone => (
            "timeZoneName",
            match (field.symbol, field.width >= 4) {
                ('O', false) => "shortOffset",
                ('O', true) => "longOffset",
                ('v', false) => "shortGeneric",
                ('v', true) => "longGeneric",
                (_, false) => "short",
                (_, true) => "long",
            },
        ),
    })
}

fn width_name(width: u8) -> &'static str {
    match width {
        4 => "wide",
        5 => "narrow",
        _ => "abbreviated",
    }
}
fn number(value: i32, width: u8) -> String {
    if width == 2 {
        format!("{value:02}")
    } else {
        value.to_string()
    }
}
fn localized_digits(text: &str, numbering: &str) -> String {
    let digits: Vec<char> = unit_format::numbering_digits(numbering)
        .expect("resolved positional digits")
        .chars()
        .collect();
    text.chars()
        .map(|c| c.to_digit(10).map_or(c, |v| digits[v as usize]))
        .collect()
}

fn localized_offset(data: &LocaleData, offset: i32, long: bool, numbering: &str) -> String {
    if offset == 0 {
        return data
            .zone_pattern("gmtZeroFormat")
            .unwrap_or("GMT")
            .to_owned();
    }
    let abs = offset.unsigned_abs();
    let h = abs / 3600;
    let m = abs / 60 % 60;
    let s = abs % 60;
    let sign = if offset < 0 { '-' } else { '+' };
    let pattern = data.zone_pattern("hourFormat").unwrap_or("+HH:mm;-HH:mm");
    let template = pattern
        .split(';')
        .nth(usize::from(offset < 0))
        .unwrap_or("");
    let offset = if long {
        let value = template
            .replace("HH", &format!("{h:02}"))
            .replace("mm", &format!("{m:02}"));
        if s == 0 {
            value
        } else {
            format!("{value}:{s:02}")
        }
    } else if m == 0 && s == 0 {
        let prefix = template.split('H').next().unwrap_or("");
        if prefix.is_empty() {
            format!("{sign}{h}")
        } else {
            format!("{prefix}{h}")
        }
    } else {
        let value = template
            .replace("HH", &h.to_string())
            .replace("mm", &format!("{m:02}"));
        if s == 0 {
            value
        } else {
            format!("{value}:{s:02}")
        }
    };
    data.zone_pattern("gmtFormat")
        .unwrap_or("GMT{0}")
        .replace("{0}", &localized_digits(&offset, numbering))
}

fn zone_name(
    data: &LocaleData,
    options: &DateTimeFormatOptions,
    field: Field,
    time: i64,
    offset: i32,
    dst: bool,
    primary: Option<&str>,
) -> String {
    let long = field.width >= 4;
    if field.symbol == 'O' || primary.is_none() {
        return localized_offset(data, offset, long, &options.numbering);
    }
    let zone = primary.unwrap_or("UTC");
    let unit = if long { "long" } else { "short" };
    let kind = if field.symbol == 'v' {
        "generic"
    } else if dst {
        "daylight"
    } else {
        "standard"
    };
    let requested = options.zone.name().unwrap_or_default();
    if let Some(name) = data
        .zone_name(&requested, unit, kind)
        .or_else(|| data.zone_name(zone, unit, kind))
        .or_else(|| {
            date_locale_data::metazone(&requested, time)
                .or_else(|| date_locale_data::metazone(zone, time))
                .and_then(|meta| data.meta_name(meta, unit, kind))
        })
    {
        return name.to_owned();
    }
    if matches!(zone, "Etc/UTC" | "Etc/GMT" | "UTC" | "GMT")
        && field.symbol != 'v'
        && let Some(name) = data
            .zone_name("Etc/UTC", unit, kind)
            .or_else(|| data.meta_name("GMT", unit, kind))
    {
        return name.to_owned();
    }
    localized_offset(data, offset, long, &options.numbering)
}

pub(super) fn parts(
    options: &DateTimeFormatOptions,
    input: Input,
) -> Option<Vec<(String, String)>> {
    parts_for_pattern(options, input, &options.pattern)
}
fn parts_for_pattern(
    options: &DateTimeFormatOptions,
    input: Input,
    pattern: &[Token],
) -> Option<Vec<(String, String)>> {
    let time = i64::try_from(input.epoch_nanos.div_euclid(1_000_000)).ok()?;
    let (offset, dst, primary) = if input.is_plain {
        (0, false, None)
    } else {
        options.zone.offset_info(time)?
    };
    let local = time.checked_add(i64::from(offset) * 1000)?;
    let (year, month, day, hour, minute, second, millis, weekday) =
        JsRuntime::date_components(local as f64);
    let data = &options.data;
    let daykey = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"][weekday as usize];
    let era_year = if year <= 0 { 1 - year } else { year };
    let mut result: Vec<(String, String)> = Vec::with_capacity(pattern.len());
    for token in pattern {
        let Token::Field(field) = token else {
            if let Token::Literal(text) = token {
                result.push(("literal".into(), text.clone()));
            }
            continue;
        };
        let (kind, value, numeric) = match field.symbol {
            'G' => (
                "era",
                data.era(
                    match field.width {
                        4 => "eraNames",
                        5 => "eraNarrow",
                        _ => "eraAbbr",
                    },
                    if year <= 0 { "0" } else { "1" },
                )?
                .to_owned(),
                false,
            ),
            'y' | 'u' | 'r' => (
                "year",
                number(
                    if field.width == 2 {
                        era_year.rem_euclid(100)
                    } else {
                        era_year
                    },
                    field.width,
                ),
                true,
            ),
            'M' | 'L' if field.width <= 2 => ("month", number(month + 1, field.width), true),
            'M' | 'L' => (
                "month",
                data.name(
                    "months",
                    if field.symbol == 'L' {
                        "stand-alone"
                    } else {
                        "format"
                    },
                    width_name(field.width),
                    &(month + 1).to_string(),
                )?
                .to_owned(),
                false,
            ),
            'd' => ("day", number(day, field.width), true),
            'E' | 'e' | 'c' => (
                "weekday",
                data.name(
                    "days",
                    if field.symbol == 'c' {
                        "stand-alone"
                    } else {
                        "format"
                    },
                    width_name(field.width),
                    daykey,
                )?
                .to_owned(),
                false,
            ),
            'h' | 'H' | 'K' | 'k' => (
                "hour",
                number(
                    match field.symbol {
                        'h' => {
                            if hour % 12 == 0 {
                                12
                            } else {
                                hour % 12
                            }
                        }
                        'K' => hour % 12,
                        'k' => {
                            if hour == 0 {
                                24
                            } else {
                                hour
                            }
                        }
                        _ => hour,
                    },
                    field.width,
                ),
                true,
            ),
            'm' => ("minute", number(minute, field.width), true),
            's' => ("second", number(second, field.width), true),
            'S' => (
                "fractionalSecond",
                format!("{millis:03}")[..usize::from(field.width.min(3))].to_owned(),
                true,
            ),
            'a' | 'b' | 'B' => {
                let key = if hour < 12 { "am" } else { "pm" };
                let flex = if field.symbol == 'B' {
                    data.flexible_period((hour * 60 + minute) as u16)
                        .unwrap_or(key)
                } else if field.symbol == 'b' && minute == 0 && second == 0 && millis == 0 {
                    match hour {
                        0 => "midnight",
                        12 => "noon",
                        _ => key,
                    }
                } else {
                    key
                };
                (
                    "dayPeriod",
                    data.name("dayPeriods", "format", width_name(field.width), flex)
                        .or_else(|| {
                            data.name("dayPeriods", "format", width_name(field.width), key)
                        })?
                        .to_owned(),
                    false,
                )
            }
            'z' | 'O' | 'v' | 'V' => (
                "timeZoneName",
                zone_name(data, options, *field, time, offset, dst, primary.as_deref()),
                false,
            ),
            _ => return None,
        };
        result.push((
            kind.into(),
            if numeric {
                localized_digits(&value, &options.numbering)
            } else {
                value
            },
        ));
    }
    Some(result)
}

/// Format an actual CLDR interval; both endpoints are computed by the same
/// formatter, and a shared field is only emitted when its values agree.
pub(super) fn range(
    options: &DateTimeFormatOptions,
    start: Input,
    end: Input,
) -> Option<Vec<super::number_range::RangePart>> {
    use super::number_range::push_parts;
    let first = parts(options, start)?;
    let second = parts(options, end)?;
    if first == second {
        let mut result = Vec::new();
        push_parts(&mut result, &first, "shared");
        return Some(result);
    }
    let mut wanted = date_pattern::fields(&options.pattern);
    // CLDR skeletons identify one field of each kind. Rendered style tokens
    // may include an AM/PM marker, which is implicit in the hour family.
    let mut unique = Vec::new();
    wanted.retain(|field| {
        let kind = field.kind();
        if unique.contains(&kind) {
            false
        } else {
            unique.push(kind);
            true
        }
    });
    let hour = wanted
        .iter()
        .find(|field| field.kind() == Some(Kind::Hour))
        .map_or('H', |field| field.symbol);
    let hour_key = if date_pattern::hour_family(hour) {
        "h"
    } else {
        "H"
    };
    let changes = [
        ("era", "G"),
        ("year", "y"),
        ("month", "M"),
        ("day", "d"),
        ("weekday", "d"),
        ("dayPeriod", "a"),
        ("hour", hour_key),
        ("minute", "m"),
        ("second", "s"),
        ("fractionalSecond", "S"),
        ("timeZoneName", "z"),
    ];
    let difference = changes
        .iter()
        .find(|(kind, _)| {
            first
                .iter()
                .find(|(field, _)| field == kind)
                .map(|(_, value)| value)
                != second
                    .iter()
                    .find(|(field, _)| field == kind)
                    .map(|(_, value)| value)
        })
        .map(|(_, key)| *key);
    if let Some(pattern) =
        difference.and_then(|kind| date_pattern::interval_pattern(&options.data, &wanted, kind))
    {
        let a = parts_for_pattern(options, start, &pattern)?;
        let b = parts_for_pattern(options, end, &pattern)?;
        if a.len() == pattern.len() && b.len() == pattern.len() {
            let mut seen = std::collections::HashSet::new();
            let mut repeated = std::collections::HashSet::new();
            for (kind, _) in &a {
                if kind != "literal" && !seen.insert(kind.as_str()) {
                    repeated.insert(kind.as_str());
                }
            }
            // A pattern that omits a differing field cannot represent this
            // interval. Fall back to both complete endpoint strings instead.
            let safe = a.iter().zip(&b).all(|((kind, av), (_, bv))| {
                kind == "literal" || repeated.contains(kind.as_str()) || av == bv
            }) && first
                .iter()
                .filter(|(kind, _)| kind != "literal")
                .all(|(kind, _)| a.iter().any(|(field, _)| field == kind));
            if safe && !repeated.is_empty() {
                seen.clear();
                let mut sources = vec!["shared"; a.len()];
                for (i, (kind, _)) in a.iter().enumerate() {
                    if repeated.contains(kind.as_str()) {
                        sources[i] = if seen.insert(kind.as_str()) {
                            "startRange"
                        } else {
                            "endRange"
                        };
                    }
                }
                for i in 0..a.len() {
                    if a[i].0 == "literal" {
                        let left = (0..i)
                            .rev()
                            .find(|j| a[*j].0 != "literal")
                            .map(|j| sources[j]);
                        let right = (i + 1..a.len())
                            .find(|j| a[*j].0 != "literal")
                            .map(|j| sources[j]);
                        if let (Some(left), Some(right)) = (left, right)
                            && left == right
                        {
                            sources[i] = left;
                        }
                    }
                }
                let mut result = Vec::new();
                for (i, (kind, value)) in a.into_iter().enumerate() {
                    let source = sources[i];
                    result.push((
                        kind,
                        if source == "endRange" {
                            b[i].1.clone()
                        } else {
                            value
                        },
                        source,
                    ));
                }
                return Some(result);
            }
        }
    }
    let mut result = Vec::new();
    let template = options
        .data
        .interval("intervalFormatFallback", "fallback")
        .unwrap_or("{0} – {1}");
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        if i > 0 {
            result.push(("literal".into(), rest[..i].to_owned(), "shared"));
        }
        rest = &rest[i..];
        if let Some(tail) = rest.strip_prefix("{0}") {
            push_parts(&mut result, &first, "startRange");
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("{1}") {
            push_parts(&mut result, &second, "endRange");
            rest = tail;
        } else {
            result.push(("literal".into(), "{".into(), "shared"));
            rest = &rest[1..];
        }
    }
    if !rest.is_empty() {
        result.push(("literal".into(), rest.to_owned(), "shared"));
    }
    Some(result)
}
