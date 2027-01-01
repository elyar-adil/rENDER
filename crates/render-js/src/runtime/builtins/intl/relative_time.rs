//! Unicode CLDR 48 relative-time patterns with exact local decimal and plural
//! formatting. Deduplicated static records are accessed on demand; creating
//! an unrelated Intl formatter does not parse or allocate the whole table.
use super::{NumberDigits, UnitDecimal, locale::LocaleTag, plural_rules, unit_format};

#[derive(Clone, Copy)]
struct NumberSymbols {
    decimal: &'static str,
    group: &'static str,
    primary: usize,
    secondary: usize,
}
struct NumericProfile {
    default: &'static str,
    minimum_grouping: usize,
    symbols: &'static [(&'static str, NumberSymbols)],
}
mod data {
    include!("relative_time_data.rs");
}

const STRINGS: &[u8] = include_bytes!("relative_time_strings.bin");
const OFFSETS: &[u8] = include_bytes!("relative_time_offsets.bin");
const PATTERNS: &[u8] = include_bytes!("relative_time_patterns.bin");
const PATTERN_SLOTS: usize = 17;
const RECORD_BYTES: usize = 8 * 3 * PATTERN_SLOTS * 2;

fn offset(index: usize) -> usize {
    u32::from_le_bytes(
        OFFSETS[index * 4..index * 4 + 4]
            .try_into()
            .expect("CLDR offset"),
    ) as usize
}

fn string(index: usize) -> &'static str {
    std::str::from_utf8(&STRINGS[offset(index)..offset(index + 1)]).expect("CLDR UTF-8")
}

/// Index of one actual CLDR record, not an arbitrary requested locale string.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RelativeLocale(usize);

impl RelativeLocale {
    fn find(base: &str) -> Option<Self> {
        data::LOCALES
            .binary_search_by_key(&base, |row| row.0)
            .ok()
            .map(Self)
    }

    pub(super) fn default_locale() -> Self {
        Self::find("en").expect("CLDR English data")
    }

    pub(super) fn from_request(request: &str) -> Option<(Self, String)> {
        let requested = LocaleTag::parse(request)?;
        let base = requested.base_name();
        if let Some(locale) = Self::find(&base) {
            return Some((locale, base));
        }
        // CLDR records for maximized-equivalent aliases need not duplicate
        // data (e.g. zh-TW inherits zh-Hant, en-US inherits en).
        let mut wanted = requested.clone();
        wanted.maximize();
        let maximized = wanted.base_name();
        let language = &wanted.language;
        let script = wanted.script.as_ref().map(|s| format!("{language}-{s}"));
        let region = wanted.region.as_ref().map(|r| format!("{language}-{r}"));
        for candidate in [
            Some(maximized.as_str()),
            script.as_deref(),
            region.as_deref(),
            Some(language.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(locale) = Self::find(candidate) {
                let mut actual = LocaleTag::parse(candidate)?;
                actual.maximize();
                if actual.base_name() == maximized && actual.language == requested.language {
                    return Some((locale, base));
                }
            }
        }
        // For a non-equivalent regional/script variant, report the actual
        // ancestor used, not fabricated data for the unmatched identity.
        std::iter::successors(Some(base.as_str()), |name| {
            name.rsplit_once('-').map(|(parent, _)| parent)
        })
        .find_map(|name| Self::find(name).map(|locale| (locale, name.to_owned())))
    }

    fn name(self) -> &'static str {
        data::LOCALES[self.0].0
    }

    fn numbers(self) -> &'static NumericProfile {
        &data::NUMBERS[data::LOCALES[self.0].2]
    }

    pub(super) fn default_numbering(self) -> &'static str {
        self.numbers().default
    }

    fn pattern(
        self,
        style: RelativeStyle,
        unit: RelativeUnit,
        slot: usize,
    ) -> Option<&'static str> {
        let record = data::LOCALES[self.0].1;
        let index = record * RECORD_BYTES
            + ((unit as usize * 3 + style as usize) * PATTERN_SLOTS + slot) * 2;
        let id = usize::from(u16::from_le_bytes(
            PATTERNS[index..index + 2]
                .try_into()
                .expect("CLDR pattern id"),
        ));
        (id != 0).then(|| string(id))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelativeStyle {
    Long,
    Short,
    Narrow,
}

impl RelativeStyle {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RelativeUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl RelativeUnit {
    pub(super) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "second" | "seconds" => Self::Second,
            "minute" | "minutes" => Self::Minute,
            "hour" | "hours" => Self::Hour,
            "day" | "days" => Self::Day,
            "week" | "weeks" => Self::Week,
            "month" | "months" => Self::Month,
            "quarter" | "quarters" => Self::Quarter,
            "year" | "years" => Self::Year,
            _ => return None,
        })
    }
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Second => "second",
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Quarter => "quarter",
            Self::Year => "year",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RelativeOptions {
    pub(super) locale: RelativeLocale,
    pub(super) resolved_locale: String,
    pub(super) style: RelativeStyle,
    pub(super) auto: bool,
    pub(super) numbering: String,
}

/// Decimal numbering systems with a genuine positional digit mapping.
/// Algorithmic systems are not advertised as supported.
pub(super) fn numbering_digits(numbering: &str) -> Option<&'static str> {
    super::unit_format::numbering_digits(numbering)
}

/// The Unicode locale extension's numbering system keyword, if present.
pub(super) fn requested_numbering(locale: &str) -> Option<&str> {
    let mut parts = locale.split('-').peekable();
    while let Some(part) = parts.next() {
        if part == "x" {
            return None;
        }
        if part == "u" {
            while let Some(key) = parts.next() {
                if key.len() == 1 {
                    return None;
                }
                if key == "nu" {
                    let value = parts.next()?;
                    return (value.len() >= 3 && parts.peek().is_none_or(|next| next.len() <= 2))
                        .then_some(value);
                }
            }
        }
    }
    None
}

fn auto_word(options: &RelativeOptions, value: f64, unit: RelativeUnit) -> Option<&'static str> {
    if (-2.0..=2.0).contains(&value) && value.fract() == 0.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let slot = (value + 2.0) as usize;
        options.locale.pattern(options.style, unit, slot)
    } else {
        None
    }
}

fn category_slot(category: &str) -> usize {
    match category {
        "zero" => 0,
        "one" => 1,
        "two" => 2,
        "few" => 3,
        "many" => 4,
        _ => 5,
    }
}

impl NumericProfile {
    fn symbols(&self, numbering: &str) -> NumberSymbols {
        if let Some((_, symbols)) = self.symbols.iter().find(|row| row.0 == numbering) {
            return *symbols;
        }
        let mut actual = self
            .symbols
            .iter()
            .find(|row| row.0 == "latn")
            .expect("CLDR Latin symbols")
            .1;
        // Positional systems without dedicated symbols inherit the locale's
        // Latin separators, except the dedicated CLDR root tables.
        if let Some((_, root)) = data::ROOT_SYMBOLS.iter().find(|row| row.0 == numbering) {
            actual.decimal = root.decimal;
            actual.group = root.group;
        }
        actual
    }
}

fn decimal_parts(options: &RelativeOptions, number: &UnitDecimal) -> Vec<(String, String)> {
    let profile = options.locale.numbers();
    let symbols = profile.symbols(&options.numbering);
    let mut parts = Vec::new();
    let integer = number.integer.as_str();
    if integer.len() >= symbols.primary + profile.minimum_grouping {
        let prefix = integer.len() - symbols.primary;
        let first = if prefix.is_multiple_of(symbols.secondary) {
            symbols.secondary
        } else {
            prefix % symbols.secondary
        };
        unit_format::push_number(&mut parts, "integer", &integer[..first], &options.numbering);
        for group in integer.as_bytes()[first..prefix].chunks(symbols.secondary) {
            parts.push(("group".to_owned(), symbols.group.to_owned()));
            unit_format::push_number(
                &mut parts,
                "integer",
                std::str::from_utf8(group).expect("ASCII integer"),
                &options.numbering,
            );
        }
        parts.push(("group".to_owned(), symbols.group.to_owned()));
        unit_format::push_number(
            &mut parts,
            "integer",
            &integer[prefix..],
            &options.numbering,
        );
    } else {
        unit_format::push_number(&mut parts, "integer", integer, &options.numbering);
    }
    if !number.fraction.is_empty() {
        parts.push(("decimal".to_owned(), symbols.decimal.to_owned()));
        unit_format::push_number(&mut parts, "fraction", &number.fraction, &options.numbering);
    }
    parts
}

pub(super) fn parts(
    options: &RelativeOptions,
    value: f64,
    unit: RelativeUnit,
) -> Vec<(String, String)> {
    if options.auto
        && let Some(word) = auto_word(options, value, unit)
    {
        return vec![("literal".to_owned(), word.to_owned())];
    }
    // RelativeTimeFormat's internal NumberFormat has 0–3 fraction digits.
    // Select the plural category from that exact rounded decimal, preserving
    // the original sign separately (including negative zero).
    let decimal = UnitDecimal::from_number(value.abs()).expect("validated finite relative time");
    let rounded = NumberDigits::fraction_only(0, 3).round(&decimal);
    let category = plural_rules::category(options.locale.name(), false, &rounded, 0);
    let slot = 5 + if value.is_sign_negative() { 0 } else { 6 } + category_slot(category);
    let pattern = options
        .locale
        .pattern(options.style, unit, slot)
        .expect("complete CLDR pattern");
    let mut result = Vec::new();
    if let Some((before, after)) = pattern.split_once("{0}") {
        if !before.is_empty() {
            result.push(("literal".to_owned(), before.to_owned()));
        }
        result.extend(decimal_parts(options, &rounded));
        if !after.is_empty() {
            result.push(("literal".to_owned(), after.to_owned()));
        }
    } else {
        // Some plural forms encode the grammatical singular/dual entirely
        // in words, so there are no number parts to manufacture.
        result.push(("literal".to_owned(), pattern.to_owned()));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cldr_relative_data_is_complete_and_indexed() {
        assert!(data::LOCALES.windows(2).all(|rows| rows[0].0 < rows[1].0));
        assert!(PATTERNS.len().is_multiple_of(RECORD_BYTES));
        assert!(OFFSETS.len().is_multiple_of(4));
        let strings = OFFSETS.len() / 4 - 1;
        assert_eq!(offset(strings), STRINGS.len());
        for i in 0..strings {
            assert!(offset(i) <= offset(i + 1));
            let _ = string(i);
        }
        for (locale, pattern, profile) in data::LOCALES {
            assert!(*pattern < PATTERNS.len() / RECORD_BYTES);
            assert!(*profile < data::NUMBERS.len());
            let selected = RelativeLocale::find(locale).expect("CLDR locale");
            for unit in [
                RelativeUnit::Second,
                RelativeUnit::Minute,
                RelativeUnit::Hour,
                RelativeUnit::Day,
                RelativeUnit::Week,
                RelativeUnit::Month,
                RelativeUnit::Quarter,
                RelativeUnit::Year,
            ] {
                for style in [
                    RelativeStyle::Long,
                    RelativeStyle::Short,
                    RelativeStyle::Narrow,
                ] {
                    for slot in 5..17 {
                        assert!(selected.pattern(style, unit, slot).is_some());
                    }
                }
            }
        }
    }
}
