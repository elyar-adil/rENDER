//! CLDR-backed unit and decimal parts shared by `NumberFormat` and `DurationFormat`.
//! Data is generated from pinned CLDR JSON 48.0.0 and CLDR release-48; see
//! `unit_data.LICENSE` and `tools/generate-intl-unit-data.py`.
use std::collections::HashMap;
use std::sync::OnceLock;

use super::{LocaleTag, SignDisplay};

pub(super) const SIMPLE_UNITS: &[&str] = &[
    "acre",
    "bit",
    "byte",
    "celsius",
    "centimeter",
    "day",
    "degree",
    "fahrenheit",
    "fluid-ounce",
    "foot",
    "gallon",
    "gigabit",
    "gigabyte",
    "gram",
    "hectare",
    "hour",
    "inch",
    "kilobit",
    "kilobyte",
    "kilogram",
    "kilometer",
    "liter",
    "megabit",
    "megabyte",
    "meter",
    "microsecond",
    "mile",
    "mile-scandinavian",
    "milliliter",
    "millimeter",
    "millisecond",
    "minute",
    "month",
    "nanosecond",
    "ounce",
    "percent",
    "petabyte",
    "pound",
    "second",
    "stone",
    "terabit",
    "terabyte",
    "week",
    "yard",
    "year",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnitWidth {
    Long,
    Short,
    Narrow,
}

impl UnitWidth {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
        }
    }

    pub(super) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "long" => Self::Long,
            "short" => Self::Short,
            "narrow" => Self::Narrow,
            _ => return None,
        })
    }
}

pub(super) fn valid_unit(unit: &str) -> bool {
    if let Some((numerator, denominator)) = unit.split_once("-per-") {
        SIMPLE_UNITS.binary_search(&numerator).is_ok()
            && SIMPLE_UNITS.binary_search(&denominator).is_ok()
    } else {
        SIMPLE_UNITS.binary_search(&unit).is_ok()
    }
}

type Key = (&'static str, &'static str, &'static str);
type PatternKey = (&'static str, &'static str, &'static str, &'static str);
type Parts = Vec<(String, String)>;

#[derive(Clone, Copy)]
struct LocaleInfo {
    numbering: &'static str,
    min_grouping: usize,
    hour_minute: &'static str,
    minute_second: &'static str,
    two_digit_hours: bool,
}

#[derive(Clone, Copy)]
struct Symbols {
    decimal: &'static str,
    group: &'static str,
    minus: &'static str,
    plus: &'static str,
    time: &'static str,
    primary: usize,
    secondary: usize,
}

#[derive(Default)]
struct Data {
    locales: HashMap<&'static str, LocaleInfo>,
    symbols: HashMap<(&'static str, &'static str), Symbols>,
    patterns: HashMap<PatternKey, &'static str>,
    per: HashMap<Key, &'static str>,
    names: HashMap<Key, &'static str>,
    compound: HashMap<(&'static str, &'static str), &'static str>,
    plurals: HashMap<&'static str, Vec<(&'static str, &'static str)>>,
}

static DATA: OnceLock<Data> = OnceLock::new();

fn data() -> &'static Data {
    DATA.get_or_init(|| {
        let mut data = Data::default();
        for row in include_str!("unit_data.tsv").lines() {
            if row.starts_with('#') {
                continue;
            }
            let fields: Vec<_> = row.split('\t').collect();
            match fields.as_slice() {
                ["D" | "K", ..] => {}
                ["L", locale, numbering, min, hm, ms, two] => {
                    data.locales.insert(
                        locale,
                        LocaleInfo {
                            numbering,
                            min_grouping: min.parse().expect("CLDR grouping"),
                            hour_minute: hm,
                            minute_second: ms,
                            two_digit_hours: *two == "1",
                        },
                    );
                }
                [
                    "S",
                    locale,
                    nus,
                    decimal,
                    group,
                    minus,
                    plus,
                    time,
                    primary,
                    secondary,
                ] => {
                    data.symbols.insert(
                        (locale, nus),
                        Symbols {
                            decimal,
                            group,
                            minus,
                            plus,
                            time,
                            primary: primary.parse().expect("CLDR primary grouping"),
                            secondary: secondary.parse().expect("CLDR secondary grouping"),
                        },
                    );
                }
                ["P", locale, category, rule] => {
                    data.plurals
                        .entry(locale)
                        .or_default()
                        .push((category, rule));
                }
                ["C", locale, width, pattern] => {
                    data.compound.insert((locale, width), pattern);
                }
                ["U", locale, width, unit, category, pattern] => {
                    data.patterns
                        .insert((locale, width, unit, category), pattern);
                }
                ["R", locale, width, unit, pattern] => {
                    data.per.insert((locale, width, unit), pattern);
                }
                ["N", locale, width, unit, name] => {
                    data.names.insert((locale, width, unit), name);
                }
                _ => panic!("invalid generated CLDR data row"),
            }
        }
        data
    })
}

/// Real unit/number data for the given language/script/region. Locale
/// extensions are separately resolved by the caller. Do not claim an unknown
/// language merely because the default language has data.
pub(super) fn match_locale(requested: &str, lookup: bool) -> Option<String> {
    let tag = LocaleTag::parse(requested)?;
    let base = tag.base_name();
    let matched = data_locale(&base)?;
    // A default regional/script alias genuinely describes the same maximized
    // locale. Such aliases inherit the exact same data, even for lookup.
    let mut wanted = tag.clone();
    let mut fallback = LocaleTag::parse(matched)?;
    wanted.maximize();
    fallback.maximize();
    if wanted.language == fallback.language
        && wanted.script == fallback.script
        && wanted.region == fallback.region
        && wanted.variants == fallback.variants
    {
        return Some(base);
    }
    // Strict lookup truncates the requested tag. Best fit may select real
    // data for an inferred script (e.g. Traditional Chinese in Hong Kong),
    // but must not advertise that non-ancestor as a lookup result.
    if lookup {
        return std::iter::successors(Some(base.as_str()), |name| {
            name.rsplit_once('-').map(|(prefix, _)| prefix)
        })
        .find_map(|name| exact_data_locale(name).map(str::to_owned));
    }
    Some(matched.to_owned())
}

fn exact_data_locale(base: &str) -> Option<&'static str> {
    data().locales.get_key_value(base).map(|(key, _)| *key)
}

pub(super) fn data_locale(locale: &str) -> Option<&'static str> {
    let tag = LocaleTag::parse(locale)?;
    let base = tag.base_name();
    // Honor exact data and every explicit script/region ancestor first.
    if let Some(actual) = std::iter::successors(Some(base.as_str()), |name| {
        name.rsplit_once('-').map(|(prefix, _)| prefix)
    })
    .take_while(|name| *name != tag.language)
    .find_map(exact_data_locale)
    {
        return Some(actual);
    }
    // Infer a script only when none was explicitly requested. A mismatching
    // script such as zh-Latn-TW falls back to zh, never to zh-Hant due to TW.
    if tag.script.is_none() {
        let mut likely = tag.clone();
        likely.maximize();
        if let Some(script) = likely.script
            && let Some(actual) = exact_data_locale(&format!("{}-{script}", tag.language))
        {
            return Some(actual);
        }
    }
    exact_data_locale(&tag.language)
}

fn locale_info(locale: &str) -> LocaleInfo {
    data().locales[data_locale(locale).unwrap_or("en")]
}

// Common decimal NumberFormat and DateTimeFormat calls need only the tiny
// digit table. Do not initialize all unit/plural/locale patterns for them.
static DIGITS: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
static CURRENCIES: OnceLock<HashMap<&'static str, (u8, &'static str)>> = OnceLock::new();

fn digit_data() -> &'static HashMap<&'static str, &'static str> {
    DIGITS.get_or_init(|| {
        include_str!("unit_data.tsv")
            .lines()
            .filter_map(|row| {
                let (name, digits) = row.strip_prefix("D\t")?.split_once('\t')?;
                Some((name, digits))
            })
            .collect()
    })
}

pub(super) fn numbering_digits(numbering: &str) -> Option<&'static str> {
    digit_data().get(numbering).copied()
}

pub(super) fn numbering_systems() -> Vec<&'static str> {
    let mut values: Vec<_> = digit_data().keys().copied().collect();
    values.sort_unstable();
    values
}

fn currency_data() -> &'static HashMap<&'static str, (u8, &'static str)> {
    CURRENCIES.get_or_init(|| {
        include_str!("unit_data.tsv")
            .lines()
            .filter_map(|row| {
                let (code, rest) = row.strip_prefix("K\t")?.split_once('\t')?;
                let (digits, symbol) = rest.split_once('\t')?;
                Some((code, (digits.parse().ok()?, symbol)))
            })
            .collect()
    })
}

pub(super) fn currency_codes() -> Vec<&'static str> {
    let mut values: Vec<_> = currency_data().keys().copied().collect();
    values.sort_unstable();
    values
}

pub(super) fn currency_digits(code: &str) -> u8 {
    currency_data().get(code).map_or(2, |(digits, _)| *digits)
}

/// The default is the actual CLDR data locale's default positional system,
/// falling back to Latin only if an algorithmic system has no numeric digits.
pub(super) fn default_numbering(locale: &str) -> &'static str {
    let numbering = locale_info(locale).numbering;
    if numbering_digits(numbering).is_some() {
        numbering
    } else {
        "latn"
    }
}

pub(super) fn digital_format(locale: &str, numbering: &str) -> (&'static str, &'static str, bool) {
    let info = locale_info(locale);
    let sep = symbols(locale, numbering).time;
    if sep.is_empty() {
        (info.hour_minute, info.minute_second, info.two_digit_hours)
    } else {
        (sep, sep, info.two_digit_hours)
    }
}

pub(super) fn decimal_symbol(locale: &str, numbering: &str) -> &'static str {
    symbols(locale, numbering).decimal
}

fn symbols(locale: &str, numbering: &str) -> Symbols {
    let loc = data_locale(locale).unwrap_or("en");
    if let Some(value) = data().symbols.get(&(loc, numbering)) {
        return *value;
    }
    let mut value = data()
        .symbols
        .get(&(loc, "latn"))
        .copied()
        .or_else(|| {
            data()
                .symbols
                .get(&(loc, default_numbering(locale)))
                .copied()
        })
        .unwrap_or(data().symbols[&("en", "latn")]);
    if let Some(root) = data().symbols.get(&("root", numbering))
        && numbering != "latn"
    {
        value.decimal = root.decimal;
        value.group = root.group;
        value.minus = root.minus;
        value.plus = root.plus;
        value.time = root.time;
    }
    value
}

#[derive(Clone, Debug)]
pub(super) struct Decimal {
    pub(super) integer: String,
    pub(super) fraction: String,
    pub(super) negative: bool,
}

impl Decimal {
    pub(super) fn from_scaled(value: i128, scale: usize, negative_zero: bool) -> Self {
        let factor = 10u128.pow(u32::try_from(scale).expect("bounded decimal scale"));
        let magnitude = value.unsigned_abs();
        Self {
            integer: (magnitude / factor).to_string(),
            fraction: if scale > 0 {
                format!("{:0scale$}", magnitude % factor)
            } else {
                String::new()
            },
            negative: value < 0 || negative_zero,
        }
    }

    /// Parse an exact base-10 mathematical value, including decimal strings
    /// passed to Intl.NumberFormat. Never materialize unbounded exponents.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.trim_matches(crate::runtime::builtins::string::is_js_whitespace);
        let (negative, text) = if let Some(rest) = text.strip_prefix('-') {
            (true, rest)
        } else {
            (false, text.strip_prefix('+').unwrap_or(text))
        };
        let (coefficient, exponent) =
            if let Some((mantissa, exponent)) = text.split_once(['e', 'E']) {
                (mantissa, exponent.parse::<i32>().ok()?)
            } else {
                (text, 0)
            };
        let (int, frac) = coefficient.split_once('.').unwrap_or((coefficient, ""));
        if int.is_empty() && frac.is_empty()
            || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
            // Bound memory use by the engine's explicit BigInt-size budget.
            // Exponents that cannot plausibly describe a finite Number are
            // classified before parsing by ToIntlMathematicalValue.
            || int.len().saturating_add(frac.len()) > crate::bigint::MAX_BITS as usize
            || exponent.unsigned_abs() as usize > int.len().saturating_add(frac.len()).saturating_add(1024)
        {
            return None;
        }
        let digits = format!("{int}{frac}");
        let point = i32::try_from(int.len()).ok()?.checked_add(exponent)?;
        let (integer, fraction) = if point <= 0 {
            (
                "0".to_owned(),
                format!("{}{digits}", "0".repeat(usize::try_from(-point).ok()?)),
            )
        } else if usize::try_from(point).ok()? >= digits.len() {
            (
                format!(
                    "{digits}{}",
                    "0".repeat(usize::try_from(point).ok()? - digits.len())
                ),
                String::new(),
            )
        } else {
            let (integer, fraction) = digits.split_at(usize::try_from(point).ok()?);
            (integer.to_owned(), fraction.to_owned())
        };
        let integer = integer.trim_start_matches('0');
        Some(Self {
            integer: if integer.is_empty() {
                "0".to_owned()
            } else {
                integer.to_owned()
            },
            fraction,
            negative,
        })
    }

    /// An existing `BigInt` already satisfies the engine's exact integer
    /// size bound. Its decimal representation needs no binary64 conversion.
    pub(super) fn from_bigint_text(text: String) -> Self {
        let (negative, integer) = if let Some(rest) = text.strip_prefix('-') {
            (true, rest.to_owned())
        } else {
            (false, text)
        };
        Self {
            integer,
            fraction: String::new(),
            negative,
        }
    }

    pub(super) fn from_number(value: f64) -> Option<Self> {
        value
            .is_finite()
            .then(|| value.to_string())
            .and_then(|text| Self::parse(&text))
    }

    pub(super) fn zero(&self) -> bool {
        self.integer.bytes().all(|x| x == b'0') && self.fraction.bytes().all(|x| x == b'0')
    }

    fn round(mut self, min: usize, max: usize, trunc: bool) -> Self {
        if self.fraction.len() > max {
            let increment = !trunc && self.fraction.as_bytes()[max] >= b'5';
            self.fraction.truncate(max);
            if increment {
                let len = self.fraction.len();
                let mut digits = format!("{}{}", self.integer, self.fraction).into_bytes();
                let mut carry = true;
                for digit in digits.iter_mut().rev() {
                    if *digit == b'9' {
                        *digit = b'0';
                    } else {
                        *digit += 1;
                        carry = false;
                        break;
                    }
                }
                if carry {
                    digits.insert(0, b'1');
                }
                let point = digits.len() - len;
                self.integer = String::from_utf8(digits[..point].to_vec()).expect("ASCII decimal");
                self.fraction = String::from_utf8(digits[point..].to_vec()).expect("ASCII decimal");
            }
        }
        while self.fraction.len() > min && self.fraction.ends_with('0') {
            self.fraction.pop();
        }
        self.fraction.extend(std::iter::repeat_n(
            '0',
            min.saturating_sub(self.fraction.len()),
        ));
        self
    }

    fn operand(&self, operand: &str, modulo: Option<u64>, compact_exponent: i32) -> Option<u64> {
        // Exact decimal operands. For CLDR '=' / 'in', a fractional n is
        // not a member of an integer range. Modulo is computed directly
        // over digit strings, including values beyond binary64 precision.
        let trimmed = self.fraction.trim_end_matches('0');
        let text = match operand {
            "n" if trimmed.is_empty() => &self.integer,
            "n" => return None,
            "i" => &self.integer,
            "v" => return Some(self.fraction.len() as u64),
            "w" => return Some(trimmed.len() as u64),
            "f" => &self.fraction,
            "t" => trimmed,
            "c" | "e" => {
                return Some(
                    u64::try_from(compact_exponent.max(0)).expect("nonnegative compact exponent"),
                );
            }
            _ => return None,
        };
        if let Some(m) = modulo {
            if m == 0 {
                return None;
            }
            Some(
                text.bytes()
                    .fold(0u64, |a, d| (a * 10 + u64::from(d - b'0')) % m),
            )
        } else {
            Some(text.bytes().fold(0u64, |a, d| {
                a.saturating_mul(10).saturating_add(u64::from(d - b'0'))
            }))
        }
    }
}

fn relation(decimal: &Decimal, test: &str, compact_exponent: i32) -> bool {
    let (left, right, not) = if let Some((a, b)) = test.split_once(" != ") {
        (a, b, true)
    } else if let Some((a, b)) = test.split_once(" = ") {
        (a, b, false)
    } else {
        return false;
    };
    let (operand, modulo) = left.split_once(" % ").map_or((left, None), |(op, modulo)| {
        (op, modulo.parse::<u64>().ok())
    });
    // Scientific notation may have a negative exponent. CLDR rule operands
    // in this release compare c/e against nonnegative integers, so a negative
    // value cannot equal any listed operand range.
    if matches!(operand, "c" | "e") && compact_exponent < 0 && modulo.is_none() {
        return not;
    }
    let matched = decimal
        .operand(operand, modulo, compact_exponent)
        .is_some_and(|value| {
            right.split(',').any(|range| {
                let range = range.trim();
                if let Some((min, max)) = range.split_once("..") {
                    min.parse::<u64>().is_ok_and(|min| value >= min)
                        && max.parse::<u64>().is_ok_and(|max| value <= max)
                } else {
                    range.parse::<u64>().is_ok_and(|n| n == value)
                }
            })
        });
    matched != not
}

/// Evaluate the CLDR boolean rule grammar over exact decimal operands.
pub(super) fn matches_plural_condition(decimal: &Decimal, rule: &str, exponent: i32) -> bool {
    rule.is_empty()
        || rule.split(" or ").any(|group| {
            group
                .split(" and ")
                .all(|test| relation(decimal, test, exponent))
        })
}

pub(super) fn plural(locale: &str, decimal: &Decimal, compact_exponent: i32) -> &'static str {
    let locale = data_locale(locale).unwrap_or("en");
    data()
        .plurals
        .get(locale)
        .and_then(|rules| {
            rules
                .iter()
                .find(|(_, rule)| matches_plural_condition(decimal, rule, compact_exponent))
                .map(|(category, _)| *category)
        })
        .unwrap_or("other")
}

fn pattern(locale: &str, width: UnitWidth, unit: &str, category: &str) -> Option<String> {
    let key = (locale, width.name(), unit, category);
    let data = data();
    if let Some(value) = data
        .patterns
        .get(&key)
        .or_else(|| data.patterns.get(&(locale, width.name(), unit, "other")))
    {
        return Some((*value).to_owned());
    }
    let (numerator, denominator) = unit.split_once("-per-")?;
    let first = pattern(locale, width, numerator, category)?;
    if let Some(per) = data.per.get(&(locale, width.name(), denominator)) {
        return Some(per.replace("{0}", &first));
    }
    let second = pattern(locale, width, denominator, "one")?
        .replace("{0}", "")
        .trim()
        .to_owned();
    let second = if second.is_empty() {
        *data.names.get(&(locale, width.name(), denominator))?
    } else {
        &second
    };
    Some(
        data.compound
            .get(&(locale, width.name()))?
            .replace("{0}", &first)
            .replace("{1}", second),
    )
}

/// Unit pattern affixes use literal whitespace and annotated unit names.
/// CLDR patterns may place the unit first, or omit a number entirely for
/// grammatical singular/dual forms.
fn push_affix(parts: &mut Parts, text: &str) {
    if text.is_empty() {
        return;
    }
    let middle = text.trim_matches(char::is_whitespace);
    if middle.is_empty() {
        parts.push(("literal".to_owned(), text.to_owned()));
        return;
    }
    let leading = text.len() - text.trim_start_matches(char::is_whitespace).len();
    let trailing = leading + middle.len();
    if leading > 0 {
        parts.push(("literal".to_owned(), text[..leading].to_owned()));
    }
    parts.push(("unit".to_owned(), middle.to_owned()));
    if trailing < text.len() {
        parts.push(("literal".to_owned(), text[trailing..].to_owned()));
    }
}

/// ECMA-402 grouping policy. Automatic grouping uses the locale pattern's
/// documented minimum; explicit always/min2 select their own threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grouping {
    Never,
    Auto,
    Always,
    Min2,
}

impl Grouping {
    pub(super) fn name(self) -> Option<&'static str> {
        match self {
            Self::Never => None,
            Self::Auto => Some("auto"),
            Self::Always => Some("always"),
            Self::Min2 => Some("min2"),
        }
    }

    fn minimum(self, locale: &str) -> usize {
        match self {
            Self::Never => usize::MAX,
            Self::Auto => locale_info(locale).min_grouping,
            Self::Always => 1,
            Self::Min2 => 2,
        }
    }
}

pub(super) struct NumberPartsOptions<'a> {
    pub(super) locale: &'a str,
    pub(super) numbering: &'a str,
    pub(super) grouping: Grouping,
    pub(super) min_integer: u8,
    pub(super) min_fraction: u8,
    pub(super) max_fraction: u8,
    pub(super) trunc: bool,
    pub(super) sign: SignDisplay,
    pub(super) unit: Option<(&'a str, UnitWidth)>,
}

pub(super) fn push_number(parts: &mut Parts, kind: &str, text: &str, numbering: &str) {
    let digits = numbering_digits(numbering).unwrap_or("0123456789");
    let digits: Vec<char> = digits.chars().collect();
    parts.push((
        kind.to_owned(),
        text.bytes()
            .map(|d| digits[usize::from(d - b'0')])
            .collect(),
    ));
}

fn push_sign(parts: &mut Parts, key: &str, text: &str) {
    let sign = text.trim_matches(['\u{061c}', '\u{200e}', '\u{200f}']);
    let leading = text.len()
        - text
            .trim_start_matches(['\u{061c}', '\u{200e}', '\u{200f}'])
            .len();
    if leading > 0 {
        // The affix and the localized sign may both contribute directional
        // marks. Consecutive literal text belongs to one formatted part.
        if let Some((kind, value)) = parts.last_mut()
            && kind == "literal"
        {
            value.push_str(&text[..leading]);
        } else {
            parts.push(("literal".to_owned(), text[..leading].to_owned()));
        }
    }
    parts.push((key.to_owned(), sign.to_owned()));
    let end = leading + sign.len();
    if end < text.len() {
        parts.push(("literal".to_owned(), text[end..].to_owned()));
    }
}

pub(super) fn append_sign(parts: &mut Parts, locale: &str, numbering: &str, negative: bool) {
    let symbols = symbols(locale, numbering);
    if negative {
        push_sign(parts, "minusSign", symbols.minus);
    } else {
        push_sign(parts, "plusSign", symbols.plus);
    }
}

pub(super) fn decimal_parts(options: &NumberPartsOptions<'_>, value: Decimal) -> Parts {
    let number = value.round(
        usize::from(options.min_fraction),
        usize::from(options.max_fraction),
        options.trunc,
    );
    rounded_decimal_parts(options, &number, None)
}

/// Format a number whose exact rounding has already been selected by
/// `FormatNumericToString`. `DurationFormat` still uses its fixed-scale wrapper.
pub(super) fn rounded_decimal_parts(
    options: &NumberPartsOptions<'_>,
    number: &Decimal,
    grouping_override: Option<(usize, usize)>,
) -> Parts {
    let mut symbols = symbols(options.locale, options.numbering);
    if let Some((primary, secondary)) = grouping_override {
        symbols.primary = primary;
        symbols.secondary = secondary;
    }
    let zero = number.zero();
    let show_sign = match options.sign {
        SignDisplay::Auto => number.negative,
        SignDisplay::Negative => number.negative && !zero,
        SignDisplay::Never => false,
        SignDisplay::Always => true,
        SignDisplay::ExceptZero => !zero,
    };
    let mut parts = Vec::new();
    if show_sign {
        if number.negative {
            push_sign(&mut parts, "minusSign", symbols.minus);
        } else {
            push_sign(&mut parts, "plusSign", symbols.plus);
        }
    }
    let integer = format!(
        "{}{}",
        "0".repeat(usize::from(options.min_integer).saturating_sub(number.integer.len())),
        number.integer
    );
    if options.grouping != Grouping::Never
        && integer.len() >= symbols.primary + options.grouping.minimum(options.locale)
    {
        let prefix = integer.len() - symbols.primary;
        let first = if prefix.is_multiple_of(symbols.secondary) {
            symbols.secondary
        } else {
            prefix % symbols.secondary
        };
        push_number(&mut parts, "integer", &integer[..first], options.numbering);
        for group in integer.as_bytes()[first..prefix].chunks(symbols.secondary) {
            parts.push(("group".to_owned(), symbols.group.to_owned()));
            push_number(
                &mut parts,
                "integer",
                std::str::from_utf8(group).expect("ASCII integer"),
                options.numbering,
            );
        }
        parts.push(("group".to_owned(), symbols.group.to_owned()));
        push_number(&mut parts, "integer", &integer[prefix..], options.numbering);
    } else {
        push_number(&mut parts, "integer", &integer, options.numbering);
    }
    if !number.fraction.is_empty() {
        parts.push(("decimal".to_owned(), symbols.decimal.to_owned()));
        push_number(&mut parts, "fraction", &number.fraction, options.numbering);
    }
    if let Some((unit, width)) = options.unit {
        decorate_unit(
            options.locale,
            unit,
            width,
            plural(options.locale, number, 0),
            parts,
        )
    } else {
        parts
    }
}

pub(super) fn decorate_unit(
    locale: &str,
    unit: &str,
    width: UnitWidth,
    category: &str,
    parts: Parts,
) -> Parts {
    let locale = data_locale(locale).unwrap_or("en");
    let pattern =
        pattern(locale, width, unit, category).expect("sanctioned units have CLDR patterns");
    let mut result = Vec::new();
    if let Some((before, after)) = pattern.split_once("{0}") {
        push_affix(&mut result, before);
        result.extend(parts);
        push_affix(&mut result, after);
    } else {
        // A grammatical singular/dual unit pattern with no {0} does not
        // include numeric parts or a numeric sign.
        push_affix(&mut result, &pattern);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cldr_unit_data_covers_all_simple_and_compound_units() {
        assert!(SIMPLE_UNITS.windows(2).all(|pair| pair[0] < pair[1]));
        for locale in data().locales.keys().copied() {
            for width in [UnitWidth::Long, UnitWidth::Short, UnitWidth::Narrow] {
                for numerator in SIMPLE_UNITS {
                    assert!(valid_unit(numerator));
                    assert!(pattern(locale, width, numerator, "other").is_some());
                    for denominator in SIMPLE_UNITS {
                        let unit = format!("{numerator}-per-{denominator}");
                        assert!(valid_unit(&unit));
                        assert!(
                            pattern(locale, width, &unit, "other").is_some(),
                            "{locale} {unit}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            pattern("en", UnitWidth::Long, "kilometer-per-hour", "other").as_deref(),
            Some("{0} kilometers per hour")
        );
        assert_eq!(
            pattern("de", UnitWidth::Short, "kilometer-per-hour", "one").as_deref(),
            Some("{0} km/h")
        );
    }

    #[test]
    fn exact_decimal_rounding_and_grouping_do_not_pass_through_binary64() {
        let options = NumberPartsOptions {
            locale: "en",
            numbering: "latn",
            grouping: Grouping::Never,
            min_integer: 1,
            min_fraction: 0,
            max_fraction: 9,
            trunc: true,
            sign: SignDisplay::Auto,
            unit: None,
        };
        let parts = decimal_parts(&options, Decimal::parse("9007199254740991.975424").unwrap());
        assert_eq!(
            parts.iter().map(|(_, v)| v.as_str()).collect::<String>(),
            "9007199254740991.975424"
        );
        let parts = decimal_parts(&options, Decimal::parse("10000000.000000001").unwrap());
        assert_eq!(
            parts.iter().map(|(_, v)| v.as_str()).collect::<String>(),
            "10000000.000000001"
        );
        let negative_zero = Decimal::parse("-0.0000000009").unwrap();
        assert_eq!(
            decimal_parts(&options, negative_zero)
                .iter()
                .map(|(_, v)| v.as_str())
                .collect::<String>(),
            "-0"
        );
    }
}
