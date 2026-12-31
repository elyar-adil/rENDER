//! Actual CLDR 48 number affixes, compact notation patterns, and currencies.
//! Data is loaded on demand per locale: the full table is not expanded into
//! resident hash maps merely because a new JS realm is created.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::unit_format::{self, Decimal};
use super::{CurrencyDisplay, SignDisplay};

type Parts = Vec<(String, String)>;

#[derive(Clone, Copy)]
pub(super) struct Symbols {
    pub(super) nan: &'static str,
    pub(super) infinity: &'static str,
    pub(super) exponent: &'static str,
    pub(super) percent: &'static str,
    pub(super) currency_decimal: &'static str,
    pub(super) currency_group: &'static str,
    pub(super) approximately: &'static str,
}

#[derive(Clone, Copy)]
struct Currency {
    symbol: &'static str,
    narrow: &'static str,
    name: &'static str,
}

#[derive(Default)]
pub(super) struct LocaleData {
    symbols: HashMap<&'static str, Symbols>,
    formats: HashMap<(&'static str, &'static str), &'static str>,
    compact: HashMap<(&'static str, &'static str, i32, &'static str), &'static str>,
    currency: HashMap<&'static str, Currency>,
    currency_names: HashMap<(&'static str, &'static str), &'static str>,
    currency_units: HashMap<(&'static str, &'static str), &'static str>,
    ranges: HashMap<&'static str, &'static str>,
    plural_ranges: HashMap<(&'static str, &'static str), &'static str>,
}

static SECTIONS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<LocaleData>>>> = OnceLock::new();

fn sections() -> &'static HashMap<&'static str, &'static str> {
    SECTIONS.get_or_init(|| {
        include_str!("number_data.tsv")
            .split("\nL\t")
            .skip(1)
            .filter_map(|section| section.split_once('\n'))
            .collect()
    })
}

fn parse_locale(text: &'static str) -> LocaleData {
    let mut data = LocaleData::default();
    for line in text.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields.as_slice() {
            [
                "S",
                system,
                nan,
                infinity,
                exponent,
                percent,
                currency_decimal,
                currency_group,
                approximately,
            ] => {
                data.symbols.insert(
                    system,
                    Symbols {
                        nan,
                        infinity,
                        exponent,
                        percent,
                        currency_decimal,
                        currency_group,
                        approximately,
                    },
                );
            }
            ["R", system, pattern] => {
                data.ranges.insert(system, pattern);
            }
            ["G", start, end, result] => {
                data.plural_ranges.insert((start, end), result);
            }
            ["F", system, name, pattern] => {
                data.formats.insert((system, name), pattern);
            }
            ["Q", system, width, magnitude, category, pattern] => {
                data.compact.insert(
                    (
                        system,
                        width,
                        magnitude.parse().expect("CLDR magnitude"),
                        category,
                    ),
                    pattern,
                );
            }
            ["K", code, symbol, narrow, name] => {
                data.currency.insert(
                    code,
                    Currency {
                        symbol,
                        narrow,
                        name,
                    },
                );
            }
            ["M", code, category, name] => {
                data.currency_names.insert((code, category), name);
            }
            ["U", system, category, pattern] => {
                data.currency_units.insert((system, category), pattern);
            }
            _ => panic!("invalid generated CLDR number row"),
        }
    }
    data
}

fn data_for(locale: &'static str) -> Arc<LocaleData> {
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("locale cache");
    Arc::clone(
        cache.entry(locale).or_insert_with(|| {
            Arc::new(parse_locale(sections().get(locale).copied().unwrap_or("")))
        }),
    )
}

pub(super) fn data(locale: &str) -> Arc<LocaleData> {
    data_for(unit_format::data_locale(locale).unwrap_or("en"))
}

impl LocaleData {
    pub(super) fn symbols(&self, locale: &str, numbering: &str) -> Symbols {
        if let Some(symbols) = self.symbols.get(numbering) {
            return *symbols;
        }
        let mut fallback = self
            .symbols
            .get(unit_format::default_numbering(locale))
            .or_else(|| self.symbols.get("latn"))
            .copied()
            .unwrap_or(Symbols {
                nan: "NaN",
                infinity: "∞",
                exponent: "E",
                percent: "%",
                currency_decimal: "",
                currency_group: "",
                approximately: "~",
            });
        if numbering != "latn"
            && let Some(root) = data_for("root").symbols.get(numbering)
        {
            fallback.percent = root.percent;
            fallback.exponent = root.exponent;
            if !root.approximately.is_empty() {
                fallback.approximately = root.approximately;
            }
        }
        fallback
    }

    pub(super) fn range_pattern(&self, locale: &str, numbering: &str) -> &'static str {
        self.ranges
            .get(numbering)
            .or_else(|| self.ranges.get(unit_format::default_numbering(locale)))
            .or_else(|| self.ranges.get("latn"))
            .copied()
            .unwrap_or("{0}–{1}")
    }

    /// LDML pluralRanges defaults to the end category when a pair is absent.
    pub(super) fn range_category(&self, start: &'static str, end: &'static str) -> &'static str {
        self.plural_ranges
            .get(&(start, end))
            .copied()
            .unwrap_or(end)
    }

    pub(super) fn pattern(
        &self,
        locale: &str,
        numbering: &str,
        name: &str,
    ) -> Option<&'static str> {
        self.formats
            .get(&(numbering, name))
            .or_else(|| {
                self.formats
                    .get(&(unit_format::default_numbering(locale), name))
            })
            .or_else(|| self.formats.get(&("latn", name)))
            .copied()
    }

    pub(super) fn currency_text<'a>(
        &self,
        code: &'a str,
        display: CurrencyDisplay,
        category: &str,
    ) -> &'a str {
        match display {
            CurrencyDisplay::Code => code,
            CurrencyDisplay::Symbol => self.currency.get(code).map_or(code, |c| c.symbol),
            CurrencyDisplay::NarrowSymbol => self.currency.get(code).map_or(code, |c| c.narrow),
            CurrencyDisplay::Name => self
                .currency_names
                .get(&(code, category))
                .or_else(|| self.currency_names.get(&(code, "other")))
                .copied()
                .or_else(|| self.currency.get(code).map(|c| c.name))
                .unwrap_or(code),
        }
    }

    pub(super) fn currency_unit_pattern(
        &self,
        locale: &str,
        numbering: &str,
        category: &str,
    ) -> &'static str {
        for system in [numbering, unit_format::default_numbering(locale), "latn"] {
            if let Some(pattern) = self
                .currency_units
                .get(&(system, category))
                .or_else(|| self.currency_units.get(&(system, "other")))
            {
                return pattern;
            }
        }
        "{0} {1}"
    }

    pub(super) fn compact_pattern(
        &self,
        locale: &str,
        numbering: &str,
        width: &str,
        exponent: i32,
        category: &str,
    ) -> Option<Compact> {
        if exponent < 3 {
            return None;
        }
        // Magnitudes above the largest available CLDR pattern retain that
        // pattern's actual divisor. A literal "0" pattern explicitly
        // disables compact notation for that magnitude.
        for magnitude in (3..=exponent.min(30)).rev() {
            for system in [numbering, unit_format::default_numbering(locale), "latn"] {
                if let Some(pattern) = self
                    .compact
                    .get(&(system, width, magnitude, category))
                    .or_else(|| self.compact.get(&(system, width, magnitude, "other")))
                {
                    if *pattern == "0" {
                        return None;
                    }
                    let zeros = number_placeholder(pattern).map_or(1, |(_, number, _)| {
                        number.bytes().filter(|b| *b == b'0').count().max(1)
                    });
                    return Some(Compact {
                        raw: pattern,
                        divisor: magnitude - i32::try_from(zeros).expect("CLDR width") + 1,
                    });
                }
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
pub(super) struct Compact {
    pub(super) raw: &'static str,
    pub(super) divisor: i32,
}

/// Split an LDML subpattern into its prefix, numeric skeleton, and suffix.
/// Apostrophe-quoted characters are literal, including '#', '0', and '-'.
fn number_placeholder(raw: &str) -> Option<(&str, &str, &str)> {
    let mut quoted = false;
    for (index, ch) in raw.char_indices() {
        if ch == '\'' {
            quoted = !quoted;
        } else if !quoted && matches!(ch, '#' | '0') {
            let end = raw[index..]
                .char_indices()
                .find(|(_, c)| !matches!(c, '#' | '0' | ',' | '.'))
                .map_or(raw.len(), |(offset, _)| index + offset);
            return Some((&raw[..index], &raw[index..end], &raw[end..]));
        }
    }
    None
}

fn subpatterns(raw: &str) -> (&str, Option<&str>) {
    let mut quoted = false;
    for (i, ch) in raw.char_indices() {
        if ch == '\'' {
            quoted = !quoted;
        } else if ch == ';' && !quoted {
            return (&raw[..i], Some(&raw[i + 1..]));
        }
    }
    (raw, None)
}

pub(super) fn group_sizes(raw: &str) -> Option<(usize, usize)> {
    let (_, number, _) = number_placeholder(raw)?;
    let integer = number.split('.').next()?;
    let groups: Vec<_> = integer.split(',').collect();
    if groups.len() < 2 {
        return None;
    }
    let primary = groups.last()?.len();
    let secondary = if groups.len() > 2 {
        groups[groups.len() - 2].len()
    } else {
        primary
    };
    Some((primary, secondary))
}

pub(super) fn alpha_spacing(raw: &str, currency: &str) -> bool {
    let Some((prefix, _, suffix)) = number_placeholder(raw) else {
        return false;
    };
    (prefix.ends_with('¤') && currency.chars().last().is_some_and(char::is_alphanumeric))
        || (suffix.starts_with('¤') && currency.chars().next().is_some_and(char::is_alphanumeric))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum VisibleSign {
    None,
    Plus,
    Minus,
}

pub(super) fn sign(display: SignDisplay, negative: bool, zero: bool, nan: bool) -> VisibleSign {
    let visible = match display {
        SignDisplay::Auto => negative,
        SignDisplay::Negative => negative && !zero,
        SignDisplay::Never => false,
        SignDisplay::Always => true,
        SignDisplay::ExceptZero => !zero && !nan,
    };
    if !visible {
        VisibleSign::None
    } else if negative {
        VisibleSign::Minus
    } else {
        VisibleSign::Plus
    }
}

fn push_text(parts: &mut Parts, text: &str, compact: bool) {
    if text.is_empty() {
        return;
    }
    if !compact {
        if let Some((last, value)) = parts.last_mut()
            && last == "literal"
        {
            value.push_str(text);
        } else {
            parts.push(("literal".to_owned(), text.to_owned()));
        }
        return;
    }
    // A compact LDML affix includes the actual abbreviated/long magnitude
    // word. Surrounding spaces and bidi controls are separate literal parts.
    let middle = text.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}')
    });
    if middle.is_empty() {
        push_text(parts, text, false);
        return;
    }
    let start = text.len()
        - text
            .trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}')
            })
            .len();
    push_text(parts, &text[..start], false);
    parts.push(("compact".to_owned(), middle.to_owned()));
    push_text(parts, &text[start + middle.len()..], false);
}

#[derive(Clone, Copy)]
pub(super) struct Affix<'a> {
    pub(super) locale: &'a str,
    pub(super) numbering: &'a str,
    pub(super) currency: Option<&'a str>,
    pub(super) percent: &'a str,
    pub(super) sign: VisibleSign,
    pub(super) compact: bool,
}

fn render_affix(parts: &mut Parts, raw: &str, options: Affix<'_>) {
    let mut text = String::new();
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                text.push('\'');
            } else {
                quoted = !quoted;
            }
            continue;
        }
        if quoted || !matches!(ch, '¤' | '%' | '+' | '-') {
            text.push(ch);
            continue;
        }
        push_text(parts, &text, options.compact);
        text.clear();
        match ch {
            '¤' => parts.push((
                "currency".to_owned(),
                options.currency.unwrap_or("¤").to_owned(),
            )),
            '%' => push_percent(parts, options.percent),
            '+' | '-' => unit_format::append_sign(
                parts,
                options.locale,
                options.numbering,
                options.sign == VisibleSign::Minus,
            ),
            _ => unreachable!(),
        }
    }
    push_text(parts, &text, options.compact);
}

fn push_percent(parts: &mut Parts, symbol: &str) {
    let trimmed = symbol.trim_matches(['\u{061c}', '\u{200e}', '\u{200f}']);
    let start = symbol.len()
        - symbol
            .trim_start_matches(['\u{061c}', '\u{200e}', '\u{200f}'])
            .len();
    push_text(parts, &symbol[..start], false);
    parts.push(("percentSign".to_owned(), trimmed.to_owned()));
    push_text(parts, &symbol[start + trimmed.len()..], false);
}

pub(super) fn apply(raw: &str, mut number: Parts, options: Affix<'_>) -> Parts {
    let (positive, negative) = subpatterns(raw);
    let (pattern, prepend) = match options.sign {
        VisibleSign::None => (positive, false),
        VisibleSign::Minus => negative.map_or((positive, true), |p| (p, false)),
        VisibleSign::Plus => negative
            .filter(|p| p.contains('-') && !p.contains('('))
            .map_or((positive, true), |p| (p, false)),
    };
    let mut parts = Vec::new();
    if prepend {
        unit_format::append_sign(
            &mut parts,
            options.locale,
            options.numbering,
            options.sign == VisibleSign::Minus,
        );
    }
    if let Some((prefix, _, suffix)) = number_placeholder(pattern) {
        render_affix(&mut parts, prefix, options);
        parts.append(&mut number);
        render_affix(&mut parts, suffix, options);
    } else {
        // A grammatical compact form may omit the numeral entirely.
        render_affix(&mut parts, pattern, options);
    }
    parts
}

pub(super) fn apply_currency_name(pattern: &str, mut number: Parts, name: &str) -> Parts {
    let mut parts = Vec::new();
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        push_text(&mut parts, &rest[..i], false);
        rest = &rest[i..];
        if let Some(tail) = rest.strip_prefix("{0}") {
            parts.append(&mut number);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("{1}") {
            parts.push(("currency".to_owned(), name.to_owned()));
            rest = tail;
        } else {
            push_text(&mut parts, "{", false);
            rest = &rest[1..];
        }
    }
    push_text(&mut parts, rest, false);
    parts
}

pub(super) fn plural(locale: &str, rounded: &Decimal, compact_exponent: i32) -> &'static str {
    unit_format::plural(locale, rounded, compact_exponent)
}
