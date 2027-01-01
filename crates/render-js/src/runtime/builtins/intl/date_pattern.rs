//! Date/time pattern selection from actual CLDR skeletons, not a hardcoded
//! locale field order. The best-fit strategy prefers exact field sets and
//! widths, then extends real patterns with the locale's append-item patterns.
use super::date_locale_data::LocaleData;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Era,
    Year,
    Month,
    Day,
    Weekday,
    DayPeriod,
    Hour,
    Minute,
    Second,
    Fraction,
    Zone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub(super) symbol: char,
    pub(super) width: u8,
}

impl Field {
    pub(super) const fn kind(self) -> Option<Kind> {
        Some(match self.symbol {
            'G' => Kind::Era,
            'y' | 'u' | 'r' | 'U' => Kind::Year,
            'M' | 'L' => Kind::Month,
            'd' => Kind::Day,
            'E' | 'e' | 'c' => Kind::Weekday,
            'B' | 'b' => Kind::DayPeriod,
            'h' | 'H' | 'K' | 'k' => Kind::Hour,
            'm' => Kind::Minute,
            's' => Kind::Second,
            'S' => Kind::Fraction,
            'z' | 'v' | 'O' | 'V' => Kind::Zone,
            // Standard AM/PM is implied by a 12-hour pattern.
            'a' => return None,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Token {
    Field(Field),
    Literal(String),
}

fn push_literal(tokens: &mut Vec<Token>, value: &str) {
    if value.is_empty() {
        return;
    }
    if let Some(Token::Literal(last)) = tokens.last_mut() {
        last.push_str(value);
    } else {
        tokens.push(Token::Literal(value.to_owned()));
    }
}

pub(super) fn parse(pattern: &str) -> Vec<Token> {
    let mut result = Vec::new();
    let mut chars = pattern.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                push_literal(&mut result, "'");
            } else {
                quoted = !quoted;
            }
        } else if !quoted && ch.is_ascii_alphabetic() {
            let mut width = 1_u8;
            while chars.peek() == Some(&ch) {
                chars.next();
                width = width.saturating_add(1);
            }
            result.push(Token::Field(Field { symbol: ch, width }));
        } else {
            let mut text = [0; 4];
            push_literal(&mut result, ch.encode_utf8(&mut text));
        }
    }
    result
}

fn is_date(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Era | Kind::Year | Kind::Month | Kind::Day | Kind::Weekday
    )
}

fn field_for(fields: &[Field], kind: Kind) -> Option<Field> {
    fields
        .iter()
        .find(|field| field.kind() == Some(kind))
        .copied()
}

pub(super) fn fields(tokens: &[Token]) -> Vec<Field> {
    tokens
        .iter()
        .filter_map(|token| match token {
            Token::Field(field) if field.kind().is_some() => Some(*field),
            _ => None,
        })
        .collect()
}

pub(super) fn hour_family(symbol: char) -> bool {
    matches!(symbol, 'h' | 'K')
}

fn distance(wanted: Field, actual: Field) -> i32 {
    let width = (i32::from(wanted.width) - i32::from(actual.width)).abs();
    match wanted.kind() {
        Some(Kind::Hour) if hour_family(wanted.symbol) != hour_family(actual.symbol) => 80 + width,
        Some(Kind::Month) if (wanted.width <= 2) != (actual.width <= 2) => 20 + width,
        Some(Kind::Zone) if wanted.symbol != actual.symbol => 8 + width,
        _ => width,
    }
}

fn skeleton_fields(skeleton: &str) -> Option<Vec<Field>> {
    if skeleton.contains('-') {
        return None;
    }
    let tokens = parse(skeleton);
    if tokens.iter().any(|token| match token {
        Token::Field(field) => field.kind().is_none() && field.symbol != 'a',
        Token::Literal(_) => true,
    }) {
        return None;
    }
    Some(fields(&tokens))
}

fn best_pattern<'a>(data: &'a LocaleData, wanted: &[Field]) -> Option<(&'a str, Vec<Field>)> {
    data.available
        .iter()
        .filter_map(|(skeleton, pattern)| {
            let fields = skeleton_fields(skeleton)?;
            if fields.is_empty()
                || fields.iter().any(|field| {
                    field
                        .kind()
                        .is_none_or(|kind| field_for(wanted, kind).is_none())
                })
            {
                return None;
            }
            let score = wanted
                .iter()
                .map(|desired| {
                    field_for(&fields, desired.kind().expect("requested field kind"))
                        .map_or(120, |actual| distance(*desired, actual))
                })
                .sum::<i32>();
            Some((score, pattern.as_str(), fields))
        })
        .min_by_key(|(score, _, _)| *score)
        .map(|(_, pattern, fields)| (pattern, fields))
}

fn trim_implicit_period(tokens: &mut Vec<Token>) {
    let Some(i) = tokens
        .iter()
        .position(|token| matches!(token, Token::Field(Field { symbol: 'a', .. })))
    else {
        return;
    };
    tokens.remove(i);
    if i > 0 {
        if let Some(Token::Literal(value)) = tokens.get_mut(i - 1) {
            value.truncate(value.trim_end_matches(char::is_whitespace).len());
        }
    } else if let Some(Token::Literal(value)) = tokens.first_mut() {
        *value = value.trim_start_matches(char::is_whitespace).to_owned();
    }
    tokens.retain(|token| !matches!(token, Token::Literal(value) if value.is_empty()));
}

pub(super) fn adapt(mut tokens: Vec<Token>, skeleton: &[Field], wanted: &[Field]) -> Vec<Token> {
    let desired_hour = field_for(wanted, Kind::Hour);
    let desired_period = field_for(wanted, Kind::DayPeriod);
    for token in &mut tokens {
        let Token::Field(field) = token else {
            continue;
        };
        if matches!(field.symbol, 'a' | 'B' | 'b') {
            if let Some(period) = desired_period {
                *field = period;
            } else if desired_hour.is_some() {
                field.symbol = 'a';
            }
            continue;
        }
        let Some(kind) = field.kind() else {
            continue;
        };
        let Some(desired) = field_for(wanted, kind) else {
            continue;
        };
        let source = field_for(skeleton, kind).unwrap_or(*field);
        match kind {
            Kind::Zone | Kind::Fraction | Kind::DayPeriod => *field = desired,
            Kind::Hour => {
                field.symbol = desired.symbol;
                // As with other pattern fields, a matching CLDR skeleton can
                // intentionally specify a different display width. In 24-hour
                // patterns Hm commonly selects HH:mm even for numeric hours.
                if desired.width != source.width {
                    field.width = desired.width;
                }
            }
            // CLDR may intentionally use different fields in the actual
            // pattern for a skeleton. Keep its width when the requested
            // skeleton already matches; adjust only genuine width changes.
            Kind::Month if (field.width <= 2) != (source.width <= 2) => {}
            _ if desired.width != source.width => field.width = desired.width,
            _ => {}
        }
    }
    if desired_hour.is_some_and(|hour| !hour_family(hour.symbol)) && desired_period.is_none() {
        trim_implicit_period(&mut tokens);
    }
    tokens
}

fn append_key(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::Era => ("Era", "era"),
        Kind::Year => ("Year", "year"),
        Kind::Month => ("Month", "month"),
        Kind::Day => ("Day", "day"),
        Kind::Weekday => ("Day-Of-Week", "weekday"),
        Kind::DayPeriod => ("Hour", "dayperiod"),
        Kind::Hour => ("Hour", "hour"),
        Kind::Minute => ("Minute", "minute"),
        Kind::Second | Kind::Fraction => ("Second", "second"),
        Kind::Zone => ("Timezone", "zone"),
    }
}

fn substitute(
    template: &str,
    mut zero: Vec<Token>,
    mut one: Vec<Token>,
    label: &str,
) -> Vec<Token> {
    let mut result = Vec::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        // Join/append templates may contain quoted literal words, not date
        // field symbols. Strip the LDML apostrophe delimiters only.
        push_literal(
            &mut result,
            &rest[..i]
                .replace("''", "\u{ffff}")
                .replace('\'', "")
                .replace('\u{ffff}', "'"),
        );
        rest = &rest[i..];
        if let Some(tail) = rest.strip_prefix("{0}") {
            result.append(&mut zero);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("{1}") {
            result.append(&mut one);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("{2}") {
            push_literal(&mut result, label);
            rest = tail;
        } else {
            push_literal(&mut result, "{");
            rest = &rest[1..];
        }
    }
    push_literal(
        &mut result,
        &rest
            .replace("''", "\u{ffff}")
            .replace('\'', "")
            .replace('\u{ffff}', "'"),
    );
    result
}

fn component(data: &LocaleData, wanted: &[Field], decimal: &str) -> Vec<Token> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut tokens = if let Some((pattern, skeleton)) = best_pattern(data, wanted) {
        adapt(parse(pattern), &skeleton, wanted)
    } else {
        vec![Token::Field(wanted[0])]
    };
    for desired in wanted {
        let kind = desired.kind().expect("requested field kind");
        if field_for(&fields(&tokens), kind).is_some() {
            continue;
        }
        if kind == Kind::Fraction
            && let Some(index) = tokens.iter().rposition(
                |token| matches!(token,Token::Field(field) if field.kind()==Some(Kind::Second)),
            )
        {
            tokens.insert(index + 1, Token::Literal(decimal.to_owned()));
            tokens.insert(index + 2, Token::Field(*desired));
            continue;
        }
        let (append, label) = append_key(kind);
        let template = data.append_pattern(append).unwrap_or("{0} {1}");
        tokens = substitute(
            template,
            tokens,
            vec![Token::Field(*desired)],
            data.field_label(label).unwrap_or(label),
        );
    }
    tokens
}

fn date_width(wanted: &[Field]) -> &'static str {
    let month = field_for(wanted, Kind::Month).map_or(0, |field| field.width);
    if month >= 4 && field_for(wanted, Kind::Weekday).is_some() {
        "full"
    } else if month >= 4 {
        "long"
    } else if month == 3 {
        "medium"
    } else {
        "short"
    }
}

/// ISO calendar presentation follows ISO year-month-day order; localized
/// names and digits are still sourced from the same genuine locale data.
fn iso_date_component(wanted: &[Field]) -> Vec<Token> {
    let year = field_for(wanted, Kind::Year);
    let month = field_for(wanted, Kind::Month);
    let day = field_for(wanted, Kind::Day);
    let era = field_for(wanted, Kind::Era);
    let weekday = field_for(wanted, Kind::Weekday);
    let count = [year, month, day].into_iter().flatten().count();
    let numeric = month.is_none_or(|month| month.width <= 2);
    let mut result = Vec::new();
    if let Some(era) = era {
        result.push(Token::Field(era));
        if count > 0 || weekday.is_some() {
            push_literal(&mut result, " ");
        }
    }
    for mut field in [year, month, day].into_iter().flatten() {
        if let Some(last) = result.last()
            && matches!(last, Token::Field(old) if old.kind() != Some(Kind::Era))
        {
            push_literal(&mut result, if numeric { "-" } else { " " });
        }
        if numeric && count > 1 && matches!(field.kind(), Some(Kind::Month | Kind::Day)) {
            field.width = 2;
        }
        result.push(Token::Field(field));
    }
    if let Some(weekday) = weekday {
        if count > 0 {
            push_literal(&mut result, ", ");
        }
        result.push(Token::Field(weekday));
    }
    result
}

pub(super) fn date_style(data: &LocaleData, calendar: &str, style: &str) -> Vec<Token> {
    if calendar != "iso8601" {
        return data.style("date", style).map_or_else(Vec::new, parse);
    }
    let mut fields = vec![
        Field {
            symbol: 'y',
            width: 1,
        },
        Field {
            symbol: 'M',
            width: match style {
                "short" => 2,
                "medium" => 3,
                _ => 4,
            },
        },
        Field {
            symbol: 'd',
            width: 1,
        },
    ];
    if style == "full" {
        fields.push(Field {
            symbol: 'E',
            width: 4,
        });
    }
    iso_date_component(&fields)
}

pub(super) fn components_for_calendar(
    data: &LocaleData,
    calendar: &str,
    wanted: &[Field],
    decimal: &str,
) -> Vec<Token> {
    if matches!(calendar, "chinese" | "dangi") {
        let mut tokens = components(data, wanted, decimal);
        // CLDR skeletons for lunar calendars may use cyclic-year U alone.
        // ECMA-402 numeric year needs the related Gregorian year; for a
        // textual month include the real locale's year-only combination.
        if let Some(year) = field_for(wanted, Kind::Year)
            && tokens
                .iter()
                .any(|token| matches!(token, Token::Field(f) if f.symbol == 'U'))
            && !tokens
                .iter()
                .any(|token| matches!(token, Token::Field(f) if matches!(f.symbol, 'y' | 'r')))
        {
            let textual_month = field_for(wanted, Kind::Month).is_some_and(|month| month.width > 2);
            let replacement = if textual_month {
                let year_tokens = component(data, &[year], decimal);
                let first = year_tokens.iter().position(
                    |token| matches!(token, Token::Field(f) if f.kind() == Some(Kind::Year)),
                );
                let last = year_tokens.iter().rposition(
                    |token| matches!(token, Token::Field(f) if f.kind() == Some(Kind::Year)),
                );
                match (first, last) {
                    (Some(first), Some(last)) if year_tokens[first..=last].iter().any(|token| matches!(token, Token::Field(f) if matches!(f.symbol, 'r' | 'y'))) =>
                        year_tokens[first..=last].to_vec(),
                    _ => vec![Token::Field(Field { symbol: 'r', width: year.width })],
                }
            } else {
                vec![Token::Field(Field {
                    symbol: 'r',
                    width: year.width,
                })]
            };
            tokens = tokens
                .into_iter()
                .flat_map(|token| {
                    if matches!(token, Token::Field(f) if f.symbol == 'U') {
                        replacement.clone()
                    } else {
                        vec![token]
                    }
                })
                .collect();
        }
        return tokens;
    }
    if calendar != "iso8601" {
        return components(data, wanted, decimal);
    }
    let (date_fields, time_fields): (Vec<_>, Vec<_>) = wanted
        .iter()
        .copied()
        .partition(|field| field.kind().is_some_and(is_date));
    let date_tokens = iso_date_component(&date_fields);
    let time_tokens = component(data, &time_fields, decimal);
    if date_tokens.is_empty() {
        return time_tokens;
    }
    if time_tokens.is_empty() {
        return date_tokens;
    }
    join(data, date_tokens, time_tokens, date_width(&date_fields))
}

pub(super) fn components(data: &LocaleData, wanted: &[Field], decimal: &str) -> Vec<Token> {
    let (date_fields, time_fields): (Vec<_>, Vec<_>) = wanted
        .iter()
        .copied()
        .partition(|field| field.kind().is_some_and(is_date));
    let date_tokens = component(data, &date_fields, decimal);
    let time_tokens = component(data, &time_fields, decimal);
    if date_tokens.is_empty() {
        return time_tokens;
    }
    if time_tokens.is_empty() {
        return date_tokens;
    }
    join(data, date_tokens, time_tokens, date_width(&date_fields))
}

pub(super) fn join(
    data: &LocaleData,
    date_tokens: Vec<Token>,
    time_tokens: Vec<Token>,
    width: &str,
) -> Vec<Token> {
    let pattern = data
        .style("atTime", width)
        .or_else(|| data.style("join", width))
        .unwrap_or("{1} {0}");
    // LDML dateTimeFormat: {0} is time, {1} is date.
    substitute(pattern, time_tokens, date_tokens, "")
}

/// Actual CLDR interval pattern for exactly the selected component set.
/// Different available skeletons with the same fields can vary in width; use
/// the closest and adapt only real width differences. Never drop a field.
pub(super) fn interval_pattern(
    data: &LocaleData,
    wanted: &[Field],
    difference: &str,
) -> Option<Vec<Token>> {
    data.interval_keys
        .iter()
        .filter_map(|key| {
            let skeleton = skeleton_fields(key)?;
            if skeleton.len() != wanted.len()
                || skeleton.iter().any(|f| {
                    f.kind()
                        .is_none_or(|kind| field_for(wanted, kind).is_none())
                })
            {
                return None;
            }
            if skeleton.iter().any(|f| {
                f.kind() == Some(Kind::Hour)
                    && field_for(wanted, Kind::Hour)
                        .is_some_and(|hour| hour_family(hour.symbol) != hour_family(f.symbol))
            }) {
                return None;
            }
            let pattern = data.interval(key, difference)?;
            let score = wanted
                .iter()
                .map(|desired| {
                    distance(
                        *desired,
                        field_for(&skeleton, desired.kind().expect("requested field"))
                            .expect("same field set"),
                    )
                })
                .sum::<i32>();
            Some((score, pattern, skeleton))
        })
        .min_by_key(|(score, _, _)| *score)
        .map(|(_, pattern, skeleton)| adapt(parse(pattern), &skeleton, wanted))
}
