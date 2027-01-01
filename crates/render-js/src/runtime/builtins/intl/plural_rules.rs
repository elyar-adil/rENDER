//! Unicode CLDR plural rules, ranges and compact exponent data. Round the
//! original mathematical value with the shared decimal digit-option engine;
//! never convert exact finite strings or `BigInt` values back through binary64.
use super::{
    IntlMathematicalValue, NumberNotation, PluralRulesOptions, UnitDecimal, locale::LocaleTag,
    number_rounding, unit_format,
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

const CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];
type Rule = (&'static str, &'static str);

#[derive(Default)]
struct Data {
    rules: [HashMap<&'static str, Vec<Rule>>; 2],
    ranges: HashMap<(&'static str, &'static str, &'static str), &'static str>,
    range_locales: HashSet<&'static str>,
    compact: HashMap<(&'static str, bool, i32), i32>,
}

fn data() -> &'static Data {
    static DATA: OnceLock<Data> = OnceLock::new();
    DATA.get_or_init(|| {
        let mut result = Data::default();
        for line in include_str!("plural_data.tsv").lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let fields: Vec<_> = line.split('\t').collect();
            match fields.as_slice() {
                ["P", locale, kind, category, rule] => {
                    result.rules[usize::from(*kind == "ordinal")]
                        .entry(locale)
                        .or_default()
                        .push((category, rule));
                }
                ["P", locale, kind, category] => {
                    result.rules[usize::from(*kind == "ordinal")]
                        .entry(locale)
                        .or_default()
                        .push((category, ""));
                }
                ["R", locale, start, end, category] => {
                    result.range_locales.insert(locale);
                    result.ranges.insert((locale, start, end), category);
                }
                ["C", locale, width, magnitude, divisor] => {
                    result.compact.insert(
                        (
                            locale,
                            *width == "long",
                            magnitude.parse().expect("CLDR compact magnitude"),
                        ),
                        divisor.parse().expect("CLDR compact divisor"),
                    );
                }
                _ => panic!("invalid generated plural data row"),
            }
        }
        result
    })
}

fn locale_chain(locale: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(locale), |base| {
        base.rsplit_once('-').map(|(parent, _)| parent)
    })
}

/// Match the actual rule data by lookup, stripping extensions and truncating
/// unsupported regional/script variants. Never advertise an unknown language
/// just because the default language has data.
pub(super) fn match_locale(requested: &str) -> Option<String> {
    let tag = LocaleTag::parse(requested)?;
    locale_chain(&tag.base_name())
        .find(|base| data().rules.iter().any(|rules| rules.contains_key(base)))
        .map(str::to_owned)
}

fn rule_set(locale: &str, ordinal: bool) -> Option<&'static [Rule]> {
    locale_chain(locale).find_map(|base| {
        data().rules[usize::from(ordinal)]
            .get(base)
            .map(Vec::as_slice)
    })
}

pub(super) fn categories(locale: &str, ordinal: bool) -> Vec<&'static str> {
    let rules = rule_set(locale, ordinal);
    CATEGORIES
        .into_iter()
        .filter(|category| {
            *category == "other"
                || rules.is_some_and(|rules| rules.iter().any(|(name, _)| name == category))
        })
        .collect()
}

pub(super) fn category(
    locale: &str,
    ordinal: bool,
    decimal: &UnitDecimal,
    exponent: i32,
) -> &'static str {
    rule_set(locale, ordinal)
        .and_then(|rules| {
            let matches =
                |(_, rule): &&Rule| unit_format::matches_plural_condition(decimal, rule, exponent);
            // Exponent-sensitive rules describe the display notation as well
            // as the mathematical value. When exponent extension makes an
            // otherwise disjoint rule overlap with a plain-number rule, the
            // notation-specific rule takes precedence (including negative
            // scientific exponents). The stock CLDR categories remain intact.
            let exponent_match = (exponent != 0)
                .then(|| {
                    rules.iter().find(|entry| {
                        entry
                            .1
                            .split_whitespace()
                            .any(|word| matches!(word, "c" | "e"))
                            && matches(entry)
                    })
                })
                .flatten();
            exponent_match
                .or_else(|| rules.iter().find(matches))
                .map(|(category, _)| *category)
        })
        .unwrap_or("other")
}

fn compact_divisor(locale: &str, long: bool, magnitude: i32) -> i32 {
    for language in locale_chain(locale).chain(std::iter::once("und")) {
        // CLDR's root data is the actual inherited fallback for languages
        // without a local compact pattern. Preserve explicit zero divisors
        // (no compact notation) and the final available divisor for very
        // large numbers.
        for m in (3..=magnitude.min(30)).rev() {
            if let Some(value) = data().compact.get(&(language, long, m)) {
                return *value;
            }
        }
    }
    0
}

fn notation_round(options: &PluralRulesOptions, number: &UnitDecimal) -> (UnitDecimal, i32) {
    let magnitude = number_rounding::decimal_exponent(number);
    match options.notation {
        NumberNotation::Standard => (options.digits.round(number), 0),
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
                    return (number_rounding::shift(&rounded, exponent), exponent);
                }
            }
        }
        NumberNotation::Compact => {
            let mut magnitude = magnitude;
            let mut divisor = compact_divisor(&options.locale, options.long_compact, magnitude);
            loop {
                let scaled = number_rounding::shift(number, -divisor);
                let rounded = options.digits.round(&scaled);
                let rounded_magnitude = if rounded.zero() {
                    0
                } else {
                    number_rounding::decimal_exponent(&rounded) + divisor
                };
                if rounded_magnitude > magnitude {
                    magnitude = rounded_magnitude;
                    let next = compact_divisor(&options.locale, options.long_compact, magnitude);
                    if divisor != next {
                        divisor = next;
                        continue;
                    }
                }
                return (number_rounding::shift(&rounded, divisor), divisor);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum Formatted {
    Finite(String, String),
    Infinity(bool),
    Nan,
}

fn finite_decimal(number: &IntlMathematicalValue) -> Option<Cow<'_, UnitDecimal>> {
    match number {
        IntlMathematicalValue::Exact(value) => Some(Cow::Borrowed(value)),
        IntlMathematicalValue::Number(value) => UnitDecimal::from_number(*value).map(Cow::Owned),
    }
}

fn resolve(
    options: &PluralRulesOptions,
    number: &IntlMathematicalValue,
) -> (&'static str, Formatted) {
    let Some(decimal) = finite_decimal(number) else {
        let IntlMathematicalValue::Number(value) = number else {
            unreachable!("exact decimal is finite");
        };
        return (
            "other",
            if value.is_nan() {
                Formatted::Nan
            } else {
                Formatted::Infinity(value.is_sign_negative())
            },
        );
    };
    // ResolvePlural's formatted string is FormatNumericToString, with no
    // locale affixes. Notation-dependent category selection uses the exact
    // rounded displayed value and its exponent as LDML plural operands.
    let formatted = options.digits.round(&decimal);
    let selected = if options.notation == NumberNotation::Standard {
        category(&options.locale, options.ordinal, &formatted, 0)
    } else {
        let (rounded, exponent) = notation_round(options, &decimal);
        category(&options.locale, options.ordinal, &rounded, exponent)
    };
    (
        selected,
        Formatted::Finite(formatted.integer, formatted.fraction),
    )
}

pub(super) fn select(options: &PluralRulesOptions, number: &IntlMathematicalValue) -> &'static str {
    let Some(decimal) = finite_decimal(number) else {
        return "other";
    };
    // The common single-value path does not need the formatted comparison
    // key used for range identity, so only round and evaluate it once.
    let (rounded, exponent) = notation_round(options, &decimal);
    category(&options.locale, options.ordinal, &rounded, exponent)
}

pub(super) fn select_range(
    options: &PluralRulesOptions,
    start: &IntlMathematicalValue,
    end: &IntlMathematicalValue,
) -> &'static str {
    let (start_category, start_string) = resolve(options, start);
    let (end_category, end_string) = resolve(options, end);
    // ECMA-402 ResolvePluralRange returns the start's category when both
    // formatted strings coincide (distinct inputs may round identically).
    if start_string == end_string {
        return start_category;
    }
    locale_chain(&options.locale)
        .find(|base| data().range_locales.contains(base))
        .and_then(|base| data().ranges.get(&(base, start_category, end_category)))
        .copied()
        // The implementation-dependent range mapping may return "other"
        // when CLDR has no mapping for this pair or locale.
        .unwrap_or("other")
}
