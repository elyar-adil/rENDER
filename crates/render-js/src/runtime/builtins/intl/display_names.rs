//! ECMA-402 `DisplayNames` with actual CLDR locale and code-name data.
//! Only locales represented by the compact table (or their real CLDR
//! inheritance) are resolved. Missing names obey the specified fallback.
use std::cmp::Ordering;
use std::sync::OnceLock;

use super::locale::{LocaleTag, valid_region, valid_script, valid_type};
use super::title_case;

const DATA: &str = include_str!("display_names_data.tsv");
static SECTIONS: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();

fn data_locale(locale: &str) -> Option<&'static str> {
    Some(match locale {
        "en" | "en-US" => "en",
        "en-GB" => "en-GB",
        "zh" | "zh-Hans" | "zh-CN" | "zh-Hans-CN" => "zh",
        "zh-Hant" | "zh-TW" | "zh-Hant-TW" => "zh-Hant",
        "fr" | "fr-FR" => "fr",
        "de" | "de-DE" => "de",
        "es" | "es-ES" => "es",
        "ja" | "ja-JP" => "ja",
        "ko" | "ko-KR" => "ko",
        "ar" | "ar-001" => "ar",
        "ru" | "ru-RU" => "ru",
        _ => return None,
    })
}

pub(super) fn match_locale(raw: &str) -> Option<String> {
    let tag = LocaleTag::parse(raw)?;
    let mut candidate = tag.base_name();
    // Use genuine available locale data, not a claimed requested locale whose
    // display names would in fact come from the default language.
    loop {
        if data_locale(&candidate).is_some() {
            return Some(candidate);
        }
        let (parent, _) = candidate.rsplit_once('-')?;
        candidate.truncate(parent.len());
    }
}

fn section(locale: &str) -> Option<&'static str> {
    let key = data_locale(locale)?;
    SECTIONS
        .get_or_init(|| {
            DATA.split("\n@")
                .skip(1)
                .filter_map(|block| block.split_once('\n'))
                .collect()
        })
        .iter()
        .find_map(|(name, rows)| (*name == key).then_some(*rows))
}

/// Binary search the immutable sorted UTF-8 rows without allocating an index
/// for thousands of names or interpreting Unicode characters as bytes.
fn lookup(locale: &str, key: &str) -> Option<&'static str> {
    let rows = section(locale)?;
    let bytes = rows.as_bytes();
    let mut low = 0;
    let mut high = bytes.len();
    while low < high {
        let mid = low + (high - low) / 2;
        let start = bytes[low..mid]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(low, |n| low + n + 1);
        let end = bytes[start..high]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(high, |n| start + n);
        let (name, value) = rows[start..end].split_once('\t')?;
        match name.cmp(key) {
            Ordering::Equal => return Some(value),
            Ordering::Less => low = end.saturating_add(1),
            Ordering::Greater => high = start,
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayOptions {
    pub(super) locale: String,
    pub(super) style: DisplayStyle,
    pub(super) kind: DisplayKind,
    pub(super) fallback_code: bool,
    pub(super) dialect: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplayStyle {
    Long,
    Short,
    Narrow,
}
impl DisplayStyle {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
            Self::Narrow => "narrow",
        }
    }
    pub(super) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "long" => Self::Long,
            "short" => Self::Short,
            "narrow" => Self::Narrow,
            _ => return None,
        })
    }
    fn choices(self) -> &'static [&'static str] {
        match self {
            Self::Long => &["long"],
            Self::Short => &["short", "long"],
            Self::Narrow => &["narrow", "short", "long"],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DisplayKind {
    Language,
    Region,
    Script,
    Currency,
    Calendar,
    DateTimeField,
}
impl DisplayKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Language => "language",
            Self::Region => "region",
            Self::Script => "script",
            Self::Currency => "currency",
            Self::Calendar => "calendar",
            Self::DateTimeField => "dateTimeField",
        }
    }
    pub(super) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "language" => Self::Language,
            "region" => Self::Region,
            "script" => Self::Script,
            "currency" => Self::Currency,
            "calendar" => Self::Calendar,
            "dateTimeField" => Self::DateTimeField,
            _ => return None,
        })
    }
    fn key(self) -> &'static str {
        match self {
            Self::Language => "l",
            Self::Region => "r",
            Self::Script => "s",
            Self::Currency => "u",
            Self::Calendar => "c",
            Self::DateTimeField => "d",
        }
    }
}

fn valid_field(s: &str) -> bool {
    matches!(
        s,
        "era"
            | "year"
            | "quarter"
            | "month"
            | "weekOfYear"
            | "weekday"
            | "day"
            | "dayPeriod"
            | "hour"
            | "minute"
            | "second"
            | "timeZoneName"
    )
}

fn canonical_code(kind: DisplayKind, raw: &str) -> Option<String> {
    match kind {
        DisplayKind::Language => {
            let mut tag = LocaleTag::parse(raw)?;
            if tag.base_name() != tag.to_string() {
                return None;
            }
            tag.canonicalize_base();
            Some(tag.base_name())
        }
        DisplayKind::Region if valid_region(raw) => Some(raw.to_ascii_uppercase()),
        DisplayKind::Script if valid_script(raw) => Some(title_case(raw)),
        DisplayKind::Currency if raw.len() == 3 && raw.bytes().all(|b| b.is_ascii_alphabetic()) => {
            Some(raw.to_ascii_uppercase())
        }
        DisplayKind::Calendar if valid_type(raw) => Some(raw.to_ascii_lowercase()),
        DisplayKind::DateTimeField if valid_field(raw) => Some(raw.to_owned()),
        _ => None,
    }
}

fn name(options: &DisplayOptions, kind: &str, code: &str) -> Option<&'static str> {
    options
        .style
        .choices()
        .iter()
        .find_map(|style| lookup(&options.locale, &format!("{kind}:{code}:{style}")))
}

fn part_name(options: &DisplayOptions, kind: &str, code: &str) -> Option<String> {
    name(options, kind, code).map(str::to_owned).or_else(|| {
        options.fallback_code.then(|| {
            if kind == "v" {
                code.to_ascii_uppercase()
            } else {
                code.to_owned()
            }
        })
    })
}

fn pattern(locale: &str, key: &str, left: &str, right: &str) -> Option<String> {
    let template = lookup(locale, &format!("p:{key}:long"))?;
    Some(template.replace("{0}", left).replace("{1}", right))
}

/// UTS35 locale display names: dialect names use a known compound language
/// identifier when present. Standard names compose the base language and
/// explicit qualifiers using that locale's actual display patterns.
fn language_name(options: &DisplayOptions, code: &str) -> Option<String> {
    let mut tag = LocaleTag::parse(code)?;
    let variants = std::mem::take(&mut tag.variants);
    let mut qualifiers = Vec::new();
    let dialect_name = options
        .dialect
        .then(|| name(options, "l", &tag.base_name()))
        .flatten();
    let base = if let Some(dialect) = dialect_name {
        dialect.to_owned()
    } else {
        if let Some(script) = &tag.script {
            qualifiers.push(part_name(options, "s", script)?);
        }
        if let Some(region) = &tag.region {
            qualifiers.push(part_name(options, "r", region)?);
        }
        part_name(options, "l", &tag.language)?
    };
    for variant in variants {
        qualifiers.push(part_name(options, "v", &variant)?);
    }
    let mut qualifiers = qualifiers.into_iter();
    let Some(mut suffix) = qualifiers.next() else {
        return Some(base);
    };
    for qualifier in qualifiers {
        suffix = pattern(&options.locale, "localeSeparator", &suffix, &qualifier)?;
    }
    pattern(&options.locale, "localePattern", &base, &suffix)
}

pub(super) fn display_name(options: &DisplayOptions, raw: &str) -> Result<Option<String>, ()> {
    let code = canonical_code(options.kind, raw).ok_or(())?;
    let result = if options.kind == DisplayKind::Language {
        language_name(options, &code)
    } else {
        name(options, options.kind.key(), &code).map(str::to_owned)
    };
    Ok(result.or_else(|| options.fallback_code.then_some(code)))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn opts(locale: &str, kind: DisplayKind) -> DisplayOptions {
        DisplayOptions {
            locale: locale.into(),
            style: DisplayStyle::Long,
            kind,
            fallback_code: true,
            dialect: true,
        }
    }
    #[test]
    fn all_generated_utf8_rows_are_searchable() {
        for block in DATA.split("\n@").skip(1) {
            let (locale, rows) = block.split_once('\n').expect("locale section");
            let mut previous = "";
            for row in rows.lines() {
                let (key, value) = row.split_once('\t').expect("name row");
                assert!(previous < key, "sorted unique keys for {locale}");
                assert_eq!(lookup(locale, key), Some(value), "{locale}: {key}");
                previous = key;
            }
        }
    }

    #[test]
    fn actual_cldr_names_and_fallback() {
        let mut opt = opts("en-US", DisplayKind::Language);
        assert_eq!(
            display_name(&opt, "en-GB"),
            Ok(Some("British English".into()))
        );
        opt.dialect = false;
        assert_eq!(
            display_name(&opt, "en-GB"),
            Ok(Some("English (United Kingdom)".into()))
        );
        opt.fallback_code = false;
        assert_eq!(display_name(&opt, "qfz"), Ok(None));
        assert_eq!(display_name(&opt, "en-u-ca-gregory"), Err(()));
        assert_eq!(
            display_name(&opts("zh-CN", DisplayKind::Region), "US"),
            Ok(Some("美国".into()))
        );
        assert_eq!(
            display_name(&opts("en", DisplayKind::Calendar), "GREGORY"),
            Ok(Some("Gregorian Calendar".into()))
        );
        assert_eq!(
            display_name(&opts("en", DisplayKind::Currency), "usd"),
            Ok(Some("US Dollar".into()))
        );
        assert_eq!(
            display_name(&opts("en", DisplayKind::DateTimeField), "weekOfYear"),
            Ok(Some("week".into()))
        );
        assert_eq!(match_locale("zzzzz"), None);
        assert_eq!(match_locale("en-GB-u-nu-latn"), Some("en-GB".into()));
    }
}
